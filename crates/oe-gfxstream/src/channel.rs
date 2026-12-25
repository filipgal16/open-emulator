//! Channels for drawing commands, in memory of ours.
//!
//! Every channel has a thread of the library's. When it finds no more commands, it calls us and rests in our
//! function until there is a reason to go on.

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::api::opengl;
use crate::cpp::{Function, Target, TargetTable};
use crate::renderer::Consumer;
use crate::saving::{Stream, flush_textures};
use crate::{Error, Library};

/// How much memory a channel has: three pages of rings, which say what is where, and a buffer.
pub const CHANNEL_SIZE: u64 = RINGS + BUFFER;
const RINGS: u64 = 3 * PAGE;
const BUFFER: u64 = 1 << 20;
const PAGE: u64 = 4096;

/// How much the guest puts into the buffer before it says so.
const STEP: u32 = 4096;

/// What the library wants to know about a new channel, its `AsgConsumerCreateInfo`.
#[repr(C)]
pub struct Info {
    version: u32,
    rings: *mut u8,
    buffer: *mut u8,
    buffer_size: u32,
    step: u32,
    /// What its thread calls when there are no more commands.
    rest: Function,
    find: Function,
    /// A number, a name and a kind, which a channel may do without.
    without: [u64; 7],
}

const _: () = assert!(offset_of!(Info, rest) == 0x20 && offset_of!(Info, without) == 0xA0 && size_of::<Info>() == 0xD8);

/// What the thread can be told.
mod answer {
    pub const LOOK_AGAIN: i32 = 0;
    pub const END: i32 = 1;
    /// Do what else there is, and then wait to be saved.
    pub const PARK: i32 = 3;
    /// Go on after that, also if it was saved and loaded.
    pub const RESUME: i32 = 4;
}

/// Where a channel's thread rests.
#[repr(C)]
struct Couch {
    target: Target,
    memory: *const u8,
    orders: Mutex<Orders>,
    changed: Condvar,
}

/// What the thread is to be told. They stay until it is, so that none is lost while it is still busy.
#[derive(Default)]
struct Orders {
    look: bool,
    /// To stay until it is saved.
    pause: bool,
    /// It stays, and everything it has drawn is there for others to see.
    pauses: bool,
    park: bool,
    resume: bool,
    end: bool,
}

impl Couch {
    fn orders(&self) -> MutexGuard<'_, Orders> {
        self.orders.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn order(&self, order: impl FnOnce(&mut Orders)) {
        order(&mut self.orders());
        self.changed.notify_all();
    }

    /// Returns when there is something to tell the thread.
    fn rest(&self) -> i32 {
        let mut orders = self.orders();
        loop {
            if orders.end {
                return answer::END;
            }
            if std::mem::take(&mut orders.park) {
                return answer::PARK;
            }
            if orders.pause && !orders.pauses {
                drop(orders);
                // Otherwise the driver might keep the last commands until this thread draws again.
                opengl::finish();
                orders = self.orders();
                orders.pauses = orders.pause;
                self.changed.notify_all();
                continue;
            }
            if !orders.pause {
                if std::mem::take(&mut orders.resume) {
                    return answer::RESUME;
                }
                if std::mem::take(&mut orders.look) || self.has_commands() {
                    return answer::LOOK_AGAIN;
                }
            }
            orders = self.changed.wait(orders).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The two rings through which commands come. Each has its two ends in the first bytes of its page: how much was
    /// written, and how much was read.
    fn rings(&self) -> [[&AtomicU32; 2]; 2] {
        // SAFETY: both lie in the channel's memory, on whole words, and everybody only reaches them by the word.
        [0, PAGE as usize].map(|ring| [8, 64].map(|end| unsafe { &*self.memory.add(ring + end).cast() }))
    }

    /// Whether the guest has sent something. The guest first sends, and then looks whether the thread rests. The
    /// thread has first said that it rests, and then looks here. So one of the two always notices.
    fn has_commands(&self) -> bool {
        fence(Ordering::SeqCst);
        self.rings().iter().any(|[written, read]| written.load(Ordering::Acquire) != read.load(Ordering::Acquire))
    }

    /// What the guest says that it has sent: how much it has written to each ring, and how much of a large piece is
    /// still to come through the second one, which the thread would wait for.
    fn sent(&self) -> [&AtomicU32; 3] {
        /// In the settings of the channel, which lie behind the first ring.
        const TO_COME: usize = 2200;
        let [[small, _], [large, _]] = self.rings();
        // SAFETY: as in `rings`.
        [small, large, unsafe { &*self.memory.add(TO_COME).cast() }]
    }

    /// Does something while it looks as if the guest had sent nothing that is not done. The guest has to stand still.
    fn without_commands<T>(&self, act: impl FnOnce() -> T) -> T {
        let [[_, small], [_, large]] = self.rings();
        let nothing = [small.load(Ordering::Acquire), large.load(Ordering::Acquire), 0];
        let sent: [u32; 3] = std::array::from_fn(|i| self.sent()[i].swap(nothing[i], Ordering::AcqRel));
        let result = act();
        self.say_sent(sent);
        result
    }

    fn say_sent(&self, sent: [u32; 3]) {
        self.sent().iter().zip(sent).for_each(|(place, sent)| place.store(sent, Ordering::Release));
    }
}

unsafe extern "C" fn rest(couch: *mut Target) -> i32 {
    flush_textures();
    // SAFETY: this is only ever the function of a couch, which begins with its target, and which stays until the
    // thread has ended.
    unsafe { &*couch.cast::<Couch>() }.rest()
}

/// Only for a way of sending that Android never uses.
unsafe extern "C" fn find(_: *mut Target, _: *const u64) -> *mut c_void {
    std::ptr::null_mut()
}

static REST: TargetTable<unsafe extern "C" fn(*mut Target) -> i32> = TargetTable::new(rest);
static FIND: TargetTable<unsafe extern "C" fn(*mut Target, *const u64) -> *mut c_void> = TargetTable::new(find);

/// A channel for drawing commands. Dropping it closes it.
pub struct Channel {
    library: Arc<Library>,
    consumer: Consumer,
    is_parked: AtomicBool,
    /// What the guest had sent by the time it was saved.
    sent: Option<[u32; 3]>,
    couch: Box<Couch>,
    // The library may look at these for as long as there is the channel.
    _info: Box<Info>,
    _find: Box<Target>,
}

// SAFETY: the library may be called from any thread, and what it shares with us is behind a lock.
unsafe impl Send for Channel {}
// SAFETY: as above.
unsafe impl Sync for Channel {}

impl Channel {
    /// See [`Library::open_channel`].
    pub(crate) unsafe fn open(library: Arc<Library>, memory: *mut u8, saved: Option<&[u8]>) -> Result<Self, Error> {
        // A thread that was loaded still knows that it paused.
        let orders = Orders { resume: saved.is_some(), ..Orders::default() };
        let couch = Couch { target: REST.target(), memory, orders: Mutex::new(orders), changed: Condvar::new() };
        let (mut couch, mut find) = (Box::new(couch), Box::new(FIND.target()));
        let sent = saved.is_some().then(|| couch.sent().map(|sent| sent.load(Ordering::Acquire)));
        let info = Box::new(Info {
            version: 1,
            rings: memory,
            buffer: memory.wrapping_add(RINGS as usize),
            buffer_size: BUFFER as u32,
            step: STEP,
            rest: Function::of((&raw mut *couch).cast()),
            find: Function::of(&raw mut *find),
            without: [0; 7],
        });
        let (this, table) = (library.renderer.this, library.renderer.table);
        // SAFETY: the information is complete and stays where it is, as do the memory and the two functions.
        let consumer = unsafe {
            match saved {
                Some(mut saved) => {
                    let consumer = (table.open_channel)(this, &*info, &mut Stream::from(&mut saved));
                    if !consumer.is_null() {
                        (table.hold_channel)(this, consumer);
                    }
                    consumer
                }
                None => (table.open_channel)(this, &*info, std::ptr::null_mut()),
            }
        };
        if consumer.is_null() {
            return Err(Error::Refused("open a channel", 0));
        }
        Ok(Self { library, consumer, is_parked: AtomicBool::new(false), sent, couch, _info: info, _find: find })
    }

    /// Has a channel go on that was loaded, after [`Library::resume`] and before the guest does.
    pub fn resume(&self) {
        // The library has put back the rings as they were while it saved the thread. See `save`.
        if let Some(sent) = self.sent {
            self.couch.say_sent(sent);
            self.wake();
        }
    }

    /// Wakes the library's thread, because there are new commands.
    pub fn wake(&self) {
        self.couch.order(|orders| orders.look = true);
    }

    /// Tells the thread to pause as soon as it has done everything the guest has sent. The guest has to go on
    /// running meanwhile: it may be in the middle of something.
    pub fn pause(&self) {
        self.couch.order(|orders| orders.pause = true);
    }

    /// Takes that back.
    pub fn go_on(&self) {
        self.couch.order(|orders| (orders.pause, orders.pauses) = (false, false));
    }

    /// Whether the thread has paused, or does so before `end`.
    pub fn has_paused(&self, end: Instant) -> bool {
        let patience = end.saturating_duration_since(Instant::now());
        let waits = |orders: &mut Orders| !orders.pauses;
        let (orders, _) =
            self.couch.changed.wait_timeout_while(self.couch.orders(), patience, waits).unwrap_or_else(PoisonError::into_inner);
        orders.pauses
    }

    /// Writes down what the thread knows. The channel has to have paused, and the guest has to stand still. Its
    /// memory is for the owner to keep. After this, a channel can only be closed.
    pub fn save(&self) -> Vec<u8> {
        let mut saved = Vec::new();
        // Before the thread is saved, it does what else the guest has sent, and nobody would notice if some of that
        // never got to the graphics card. So it only finds that when it goes on.
        self.couch.without_commands(|| {
            let renderer = self.library.renderer;
            // SAFETY: the channel is open, and the stream lives through the call.
            unsafe {
                (renderer.table.pause_channel)(renderer.this, self.consumer);
                self.couch.order(|orders| orders.park = true);
                (renderer.table.save_channel)(renderer.this, self.consumer, &mut Stream::to(&mut saved));
            }
        });
        self.is_parked.store(true, Ordering::Relaxed);
        saved
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let renderer = self.library.renderer;
        // SAFETY: the channel is open and never used again. A thread that has parked would never hear that it is to
        // end.
        unsafe {
            if self.is_parked.load(Ordering::Relaxed) {
                (renderer.table.resume_channel)(renderer.this, self.consumer);
            }
            self.couch.order(|orders| orders.end = true);
            (renderer.table.close_channel)(renderer.this, self.consumer);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A couch with the first pages of a channel's memory.
    fn couch() -> (Arc<Couch>, &'static [AtomicU32]) {
        let words: &'static [AtomicU32] = Box::leak((0..2 * PAGE / 4).map(|_| AtomicU32::new(0)).collect());
        let memory = words.as_ptr().cast();
        (Arc::new(Couch { target: REST.target(), memory, orders: Mutex::default(), changed: Condvar::new() }), words)
    }

    // SAFETY: for the tests' threads. The memory is only reached as atomic words.
    unsafe impl Send for Couch {}
    // SAFETY: as above.
    unsafe impl Sync for Couch {}

    #[test]
    fn no_order_is_lost_while_the_thread_is_busy() {
        let (couch, words) = couch();
        couch.order(|orders| orders.look = true);
        couch.order(|orders| orders.look = true);
        couch.order(|orders| orders.resume = true);
        assert_eq!([couch.rest(), couch.rest()], [answer::RESUME, answer::LOOK_AGAIN]);
        // Written and not read yet, in either ring: the guest was a moment too early to see that the thread rests.
        for ring in [0, PAGE as usize / 4] {
            words[ring + 2].store(8, Ordering::Relaxed);
            assert_eq!(couch.rest(), answer::LOOK_AGAIN);
            words[ring + 16].store(8, Ordering::Relaxed);
        }
        couch.order(|orders| orders.end = true);
        assert_eq!([couch.rest(), couch.rest()], [answer::END; 2]);
    }

    #[test]
    fn a_paused_thread_stays_until_it_parks() {
        let (couch, words) = couch();
        let there = couch.clone();
        couch.order(|orders| orders.pause = true);
        let thread = std::thread::spawn(move || there.rest());
        let pauses = couch.changed.wait_while(couch.orders(), |orders| !orders.pauses).unwrap();
        assert!(!pauses.park);
        drop(pauses);

        // The guest runs on for a little while.
        couch.order(|orders| orders.look = true);
        let sent = [8, 24, 4096];
        couch.say_sent(sent);
        words[PAGE as usize / 4 + 16].store(16, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(20));
        assert!(!thread.is_finished());
        let what_is_sent = || couch.sent().map(|sent| sent.load(Ordering::Relaxed));
        couch.without_commands(|| {
            assert_eq!(what_is_sent(), [0, 16, 0]);
            assert!(!couch.has_commands());
            couch.order(|orders| orders.park = true);
            assert_eq!(thread.join().unwrap(), answer::PARK);
        });
        assert_eq!(what_is_sent(), sent);
    }

    #[test]
    fn a_paused_thread_can_go_on_all_the_same() {
        let (couch, _) = couch();
        for _ in 0..2 {
            let there = couch.clone();
            couch.order(|orders| orders.pause = true);
            let thread = std::thread::spawn(move || there.rest());
            drop(couch.changed.wait_while(couch.orders(), |orders| !orders.pauses).unwrap());
            couch.order(|orders| orders.look = true);
            couch.order(|orders| (orders.pause, orders.pauses) = (false, false));
            assert_eq!(thread.join().unwrap(), answer::LOOK_AGAIN);
        }
    }

    #[test]
    fn the_thread_rests_until_there_is_something() {
        let (couch, _) = couch();
        let there = couch.clone();
        let thread = std::thread::spawn(move || there.rest());
        std::thread::sleep(Duration::from_millis(20));
        assert!(!thread.is_finished());
        couch.order(|orders| orders.look = true);
        assert_eq!(thread.join().unwrap(), answer::LOOK_AGAIN);
    }
}
