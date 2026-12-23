//! Tells Android when the graphics card is done with something: Google's "sync" device.
//!
//! Android's kernel has timelines, and programs wait for one to move on. After a program has drawn something
//! it asks us, through a register, to watch for the end of that. The renderer does the watching and then moves
//! the timeline. The guest gets an interrupt, and fetches the news one by one by reading a register.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::bus::{Device, lock};
use crate::goldfish::Renderer;
use crate::memory::GuestMemory;

pub const SIZE: u64 = 0x2000;

// The registers.
const NEXT: u64 = 0x00;
const ASK: u64 = 0x04;
const TO_GUEST: u64 = 0x08;
const FROM_GUEST: u64 = 0x10;

/// "Watch for a fence", the only thing the guest asks.
const WATCH: u64 = 5;
/// "Move a timeline", the only thing it is told, and "nothing more".
const ADVANCE: u32 = 3;
const NOTHING: u32 = 0;

/// The guest's driver has room for this many before it has to look at them.
const AT_ONCE: usize = 64;

/// How many timelines can have news at once, far more than Android has waiting.
const MOVED_MOST: usize = 4096;

/// The timelines that have moved and which the guest does not know of yet, each once, with all its steps.
pub struct Timelines {
    line: Box<dyn Fn(bool) + Send + Sync>,
    moved: Mutex<VecDeque<(u64, u32)>>,
}

impl Timelines {
    /// `line` is the device's interrupt.
    pub fn new(line: Box<dyn Fn(bool) + Send + Sync>) -> Self {
        Self { line, moved: Mutex::default() }
    }

    pub fn advance(&self, timeline: u64, steps: u32) {
        let mut moved = lock(&self.moved);
        if let Some((_, waiting)) = moved.iter_mut().find(|(known, _)| *known == timeline) {
            *waiting = waiting.saturating_add(steps);
        } else if moved.len() < MOVED_MOST {
            // Only a guest that makes timelines up fills the list. It is the one that misses the news.
            moved.push_back((timeline, steps));
        }
        (self.line)(true);
    }
}

pub struct Fences {
    memory: GuestMemory,
    renderer: Arc<dyn Renderer>,
    timelines: Arc<Timelines>,
    /// Where the guest reads the news, and where it writes what it wants.
    to_guest: u64,
    from_guest: u64,
    /// How much news it has fetched since its last interrupt.
    fetched: usize,
}

impl Fences {
    pub fn new(memory: GuestMemory, renderer: Arc<dyn Renderer>, timelines: Arc<Timelines>) -> Self {
        Self { memory, renderer, timelines, to_guest: 0, from_guest: 0, fetched: 0 }
    }

    /// Puts the next piece of news where the guest reads it.
    fn next(&mut self) {
        let mut moved = lock(&self.timelines.moved);
        let next = if self.fetched < AT_ONCE { moved.pop_front() } else { None };
        self.fetched = if next.is_some() { self.fetched + 1 } else { 0 };
        if moved.is_empty() {
            (self.timelines.line)(false);
        }
        let ((timeline, steps), kind) = next.map_or(((0, 0), NOTHING), |next| (next, ADVANCE));
        let news = [&timeline.to_le_bytes()[..], &[0; 8], &kind.to_le_bytes(), &steps.to_le_bytes()].concat();
        // It fails when the guest has named no memory of its own. Then it learns nothing.
        let _ = self.memory.write(self.to_guest, &news);
    }

    fn ask(&self) {
        let Ok(message) = self.memory.read_array::<32>(self.from_guest) else { return };
        let number = |at: usize| u64::from_le_bytes(message[at..at + 8].try_into().expect("eight bytes"));
        if number(0) == WATCH {
            self.renderer.watch(number(8), number(16), number(24));
        } else {
            trace!("message {} to the fences", number(0));
        }
    }
}

impl Device for Fences {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            NEXT => {
                self.next();
                0
            }
            TO_GUEST => self.to_guest as u32,
            0x0C => (self.to_guest >> 32) as u32,
            FROM_GUEST => self.from_guest as u32,
            0x14 => (self.from_guest >> 32) as u32,
            _ => 0,
        };
        data.fill(0);
        let size = data.len().min(4);
        data[..size].copy_from_slice(&value.to_le_bytes()[..size]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let Ok(value) = data.try_into().map(u32::from_le_bytes) else { return };
        let half = |address: &mut u64, high: bool| {
            let shift = if high { 32 } else { 0 };
            *address = *address & !(0xFFFF_FFFF << shift) | u64::from(value) << shift;
        };
        match offset {
            ASK => self.ask(),
            TO_GUEST | 0x0C => half(&mut self.to_guest, offset != TO_GUEST),
            FROM_GUEST | 0x14 => half(&mut self.from_guest, offset != FROM_GUEST),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::goldfish::test::Notes;

    #[test]
    fn a_fence_from_asking_to_the_news() {
        let (memory, notes, up) = (GuestMemory::new(1 << 16), Arc::new(Notes::default()), Arc::new(AtomicBool::new(false)));
        let line = up.clone();
        let timelines = Arc::new(Timelines::new(Box::new(move |on| line.store(on, Ordering::Relaxed))));
        let mut device = Fences::new(memory.clone(), notes.clone(), timelines.clone());
        for (offset, value) in [(0x08, 0x1000u32), (0x0C, 0), (0x10, 0x2000), (0x14, 0)] {
            device.write(offset, &value.to_le_bytes());
            let mut back = [0; 4];
            device.read(offset, &mut back);
            assert_eq!(u32::from_le_bytes(back), value);
        }
        memory.write(0x2000, &[WATCH, 11, 12, 13].map(u64::to_le_bytes).concat()).unwrap();
        device.write(ASK, &[0; 4]);
        assert_eq!(notes.take(), ["watch 11 12 13"]);

        let mut fetch = || {
            device.read(NEXT, &mut [0; 4]);
            let news = memory.read_array::<24>(0x1000).unwrap();
            (news[0], news[16], news[20])
        };
        assert_eq!(fetch(), (0, NOTHING as u8, 0));
        assert!(!up.load(Ordering::Relaxed));
        timelines.advance(13, 1);
        assert!(up.load(Ordering::Relaxed));
        assert_eq!(fetch(), (13, ADVANCE as u8, 1));
        assert!(!up.load(Ordering::Relaxed));
        assert_eq!(fetch(), (0, NOTHING as u8, 0));
        // More than the guest has room for: the rest comes with the next interrupt.
        (0..AT_ONCE as u64 + 3).for_each(|timeline| timelines.advance(timeline, 1));
        assert_eq!((0..100).take_while(|_| fetch().1 != NOTHING as u8).count(), AT_ONCE);
        assert!(up.load(Ordering::Relaxed));
        assert_eq!((0..100).take_while(|_| fetch().1 != NOTHING as u8).count(), 3);
        assert!(!up.load(Ordering::Relaxed));
    }

    #[test]
    fn news_that_nobody_fetches_adds_up_and_has_an_end() {
        let timelines = Timelines::new(Box::new(|_| {}));
        timelines.advance(7, 1);
        timelines.advance(8, 1);
        timelines.advance(7, 2);
        assert_eq!(*lock(&timelines.moved), [(7, 3), (8, 1)]);
        timelines.advance(8, u32::MAX);
        assert_eq!(lock(&timelines.moved)[1], (8, u32::MAX));
        (0..2 * MOVED_MOST as u64).for_each(|timeline| timelines.advance(timeline, 1));
        assert_eq!(lock(&timelines.moved).len(), MOVED_MOST);
    }
}
