//! Playing sound on whatever the PC plays on, through the old `waveOut` functions of Windows, which move to
//! a new default device by themselves.
//!
//! A [`Player`] has a thread of its own that hands Windows a few short buffers, one after the other, and
//! sleeps until one of them is done. Dropping the player stops the sound at once.

use std::collections::VecDeque;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::Media::Audio::{
    CALLBACK_EVENT, HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE, waveOutClose,
    waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite,
};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};

/// The buffers Windows gets, and how long each plays: a hundredth of a second.
const BUFFERS: usize = 4;
const PER_SECOND: u32 = 100;

/// If this many waits in a row end with no buffer done, the device is gone. Only time really waited counts:
/// Windows leaves the time the PC sleeps out of a wait, but not out of its clocks.
const PATIENCE: Duration = Duration::from_millis(250);
const WAITS: u32 = 2;

/// What the player and its thread both see.
struct Shared {
    /// Wakes the thread: there is something new, a buffer is done, or it has to end.
    event: OwnedHandle,
    /// Samples Windows has not been given yet.
    ring: Mutex<VecDeque<u8>>,
    /// How many bytes Windows has and has not finished.
    given: AtomicUsize,
    broken: AtomicBool,
    closing: AtomicBool,
}

impl Shared {
    fn ring(&self) -> MutexGuard<'_, VecDeque<u8>> {
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wake(&self) {
        // SAFETY: the event is open as long as `self` is.
        unsafe { SetEvent(self.event.as_raw_handle()) };
    }
}

/// Plays 16-bit samples.
pub struct Player {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// Opens the default device. `played` is called from another thread each time some of the sound has
    /// been played, and once if the device stops working.
    pub fn open(rate: u32, channels: u8, played: impl Fn() + Send + 'static) -> io::Result<Self> {
        // SAFETY: no name and no security settings; the handle is checked before it is owned.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is new, and nothing else closes it.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let shared = Arc::new(Shared {
            event,
            ring: Mutex::default(),
            given: AtomicUsize::new(0),
            broken: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        });
        let (opened, result) = channel();
        let theirs = shared.clone();
        let thread = std::thread::Builder::new()
            .name("sound".to_string())
            .spawn(move || run(&theirs, rate, channels, &opened, &played))?;
        let player = Self { shared, thread: Some(thread) };
        result.recv().map_err(|_| io::Error::other("the sound thread ended"))??;
        Ok(player)
    }

    /// Adds samples after those already there.
    pub fn play(&self, samples: &[u8]) {
        self.shared.ring().extend(samples);
        self.shared.wake();
    }

    /// How many bytes are still to be played, or `None` once the device has stopped working.
    pub fn waiting(&self) -> Option<usize> {
        // Under the lock, so that nothing is counted twice or not at all on its way to Windows.
        let ring = self.shared.ring();
        (!self.shared.broken.load(Ordering::Acquire)).then(|| ring.len() + self.shared.given.load(Ordering::Acquire))
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::Release);
        self.shared.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One of the buffers, and the header through which Windows knows it.
struct Buffer {
    header: WAVEHDR,
    samples: Box<[u8]>,
    /// Windows has it.
    busy: bool,
}

/// The player's thread: opens the device, feeds it until the player is dropped, and closes it.
fn run(shared: &Shared, rate: u32, channels: u8, opened: &Sender<io::Result<()>>, played: &dyn Fn()) {
    let block = 2 * u16::from(channels);
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels.into(),
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate.saturating_mul(block.into()),
        nBlockAlign: block,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let mut device: HWAVEOUT = std::ptr::null_mut();
    let event = shared.event.as_raw_handle() as usize;
    // SAFETY: the format and the place for the handle live through the call; the event outlives the device.
    let problem = unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &format, event, 0, CALLBACK_EVENT) };
    if problem != 0 {
        let _ = opened.send(Err(io::Error::other(format!("cannot play sound (waveOut error {problem})"))));
        return;
    }
    let size = (rate / PER_SECOND).max(1) as usize * usize::from(block);
    // Windows keeps the addresses of headers and samples, so neither moves until the device is closed.
    let mut buffers: Box<[Buffer]> = (0..BUFFERS)
        .map(|_| Buffer { header: WAVEHDR::default(), samples: vec![0; size].into(), busy: false })
        .collect();
    let mut problem = 0;
    for buffer in &mut buffers {
        buffer.header.lpData = buffer.samples.as_mut_ptr();
        buffer.header.dwBufferLength = size as u32;
        // SAFETY: the header and its samples stay where they are until they are unprepared below.
        problem |= unsafe { waveOutPrepareHeader(device, &mut buffer.header, size_of::<WAVEHDR>() as u32) };
    }
    if problem == 0 {
        let _ = opened.send(Ok(()));
        feed(shared, device, &mut buffers, usize::from(block), played);
    } else {
        let _ = opened.send(Err(io::Error::other(format!("cannot play sound (waveOut error {problem})"))));
    }
    // SAFETY: the device is open; after the reset it holds no buffer, so they can be taken back and freed.
    unsafe {
        waveOutReset(device);
        for buffer in &mut buffers {
            waveOutUnprepareHeader(device, &mut buffer.header, size_of::<WAVEHDR>() as u32);
        }
        waveOutClose(device);
    }
}

fn feed(shared: &Shared, device: HWAVEOUT, buffers: &mut [Buffer], block: usize, played: &dyn Fn()) {
    // Waits that ran out since a buffer was last done.
    let mut silent_waits = 0;
    // Buffers go round in order, so the oldest one Windows has is `busy` places behind the next.
    let (mut next, mut busy) = (0, 0);
    loop {
        let wait = if busy == 0 { INFINITE } else { PATIENCE.as_millis() as u32 };
        // SAFETY: the event is open.
        let woken = unsafe { WaitForSingleObject(shared.event.as_raw_handle(), wait) };
        if shared.closing.load(Ordering::Acquire) {
            return;
        }
        let mut finished = false;
        while busy > 0 {
            let oldest = &mut buffers[(next + BUFFERS - busy) % BUFFERS];
            // SAFETY: the field is inside the header. Windows sets the flag from its own thread, before the
            // event that ends the wait above.
            if unsafe { (&raw const oldest.header.dwFlags).read_unaligned() } & WHDR_DONE == 0 {
                break;
            }
            oldest.busy = false;
            shared.given.fetch_sub(oldest.header.dwBufferLength as usize, Ordering::AcqRel);
            (busy, finished) = (busy - 1, true);
        }
        if finished {
            silent_waits = 0;
            played();
        } else if woken == WAIT_TIMEOUT {
            silent_waits += 1;
        }
        let mut failed = busy > 0 && silent_waits >= WAITS;
        while !failed && !buffers[next].busy {
            let buffer = &mut buffers[next];
            let mut ring = shared.ring();
            // A full buffer, or what there is when Windows would otherwise run dry.
            let mut size = ring.len().min(buffer.samples.len());
            size -= size % block;
            if size == 0 || (size < buffer.samples.len() && busy > 0) {
                break;
            }
            for (to, from) in buffer.samples.iter_mut().zip(ring.drain(..size)) {
                *to = from;
            }
            shared.given.fetch_add(size, Ordering::AcqRel);
            drop(ring);
            if busy == 0 {
                silent_waits = 0;
            }
            buffer.header.dwBufferLength = size as u32;
            buffer.busy = true;
            // SAFETY: the header is prepared and not in Windows' hands.
            failed = unsafe { waveOutWrite(device, &mut buffer.header, size_of::<WAVEHDR>() as u32) } != 0;
            (next, busy) = ((next + 1) % BUFFERS, busy + 1);
        }
        if failed {
            shared.broken.store(true, Ordering::Release);
            played();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    #[ignore = "opens the PC's sound device; it plays only silence"]
    fn silence_is_played_and_the_player_says_when() {
        let (done, played) = channel();
        let player = Player::open(48_000, 2, move || {
            let _ = done.send(());
        })
        .unwrap();
        let started = Instant::now();
        // A fifth of a second, and a bit that fills no buffer.
        player.play(&vec![0; 48_000 / 5 * 4 + 400]);
        while player.waiting().unwrap() > 0 {
            played.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        assert!(started.elapsed() >= Duration::from_millis(150));
    }
}
