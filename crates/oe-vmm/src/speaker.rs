//! Where the sound of Android goes, whichever sound card it has.

use std::fmt::Display;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use crate::record::{Kept, Record};
use crate::virtio::Bell;

/// How samples come: how many a second for each channel, and how many channels. Each is two bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u8,
}

impl Kept for Format {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.rate, &mut self.channels]);
    }
}

impl Format {
    pub fn frame(self) -> usize {
        2 * usize::from(self.channels)
    }

    fn bytes_per_second(self) -> u128 {
        u128::from(self.rate) * self.frame() as u128
    }

    /// How long this many bytes take to play.
    pub fn time(self, bytes: usize) -> Duration {
        Duration::from_nanos((bytes as u128 * 1_000_000_000 / self.bytes_per_second().max(1)) as u64)
    }

    /// How many bytes play in this long.
    pub fn bytes(self, time: Duration) -> usize {
        (time.as_nanos() * self.bytes_per_second() / 1_000_000_000) as usize
    }
}

/// Where the sound goes.
pub trait Speaker: Send {
    /// Gives it the bell of the device, to ring whenever it has played some and wants more.
    fn attach(&mut self, bell: Arc<dyn Bell>);
    fn open(&mut self, format: Format) -> io::Result<()>;
    /// Takes samples, to play after those it already has.
    fn play(&mut self, samples: &[u8]);
    /// How many bytes it has not played yet. `None` when it has stopped working.
    fn waiting(&self) -> Option<usize>;
    /// Stops at once. What has not been played is dropped.
    fn close(&mut self);
}

/// How much sound a speaker should have at hand. With less than 40 ms, Windows puts gaps into the sound and tells
/// nobody: it just plays slower.
pub const AHEAD: Duration = Duration::from_millis(60);

/// How often a clock rings.
pub const TICK: Duration = Duration::from_millis(10);

/// Rings a bell again and again, until it is dropped.
pub struct Ticker {
    _stop: Sender<()>,
}

impl Ticker {
    pub fn new(bell: Option<&Arc<dyn Bell>>) -> io::Result<Self> {
        let bell = bell.ok_or(io::ErrorKind::NotConnected)?.clone();
        let (stop, stopped) = channel();
        std::thread::Builder::new().name("sound clock".to_string()).spawn(move || {
            while stopped.recv_timeout(TICK) == Err(RecvTimeoutError::Timeout) {
                bell.ring();
            }
        })?;
        Ok(Self { _stop: stop })
    }
}

/// A speaker that makes no sound, and takes as long for it as a real one.
struct Silent {
    bell: Option<Arc<dyn Bell>>,
    open: Option<(Format, Ticker)>,
    /// When it will have played all it has.
    until: Instant,
}

impl Speaker for Silent {
    fn attach(&mut self, bell: Arc<dyn Bell>) {
        self.bell = Some(bell);
    }

    fn open(&mut self, format: Format) -> io::Result<()> {
        self.open = Some((format, Ticker::new(self.bell.as_ref())?));
        self.until = Instant::now();
        Ok(())
    }

    fn play(&mut self, samples: &[u8]) {
        if let Some((format, _)) = &self.open {
            self.until = self.until.max(Instant::now()) + format.time(samples.len());
        }
    }

    fn waiting(&self) -> Option<usize> {
        let (format, _) = self.open.as_ref()?;
        Some(format.bytes(self.until.saturating_duration_since(Instant::now())))
    }

    fn close(&mut self) {
        self.open = None;
    }
}

/// The PC's speaker, and the silent one for as long as that is missing or does not work.
pub struct Voice {
    speaker: Option<Box<dyn Speaker>>,
    silent: Silent,
    /// Whether what plays now goes to `silent`.
    muted: bool,
    /// Whether the user has been told that there is no sound.
    told: bool,
    format: Format,
}

impl Voice {
    pub fn new(speaker: Option<Box<dyn Speaker>>) -> Self {
        let silent = Silent { bell: None, open: None, until: Instant::now() };
        Self { speaker, silent, muted: false, told: false, format: Format::default() }
    }

    pub fn attach(&mut self, bell: Arc<dyn Bell>) {
        if let Some(speaker) = &mut self.speaker {
            speaker.attach(bell.clone());
        }
        self.silent.attach(bell);
    }

    fn output(&mut self) -> &mut dyn Speaker {
        match &mut self.speaker {
            Some(speaker) if !self.muted => speaker.as_mut(),
            _ => &mut self.silent,
        }
    }

    /// From now until it is opened again, what plays goes to `silent`.
    fn mute(&mut self, why: &dyn Display) -> io::Result<()> {
        self.muted = true;
        if !self.told {
            self.told = true;
            eprintln!("open-vmm: Android's sound is now silent: {why}");
        }
        self.silent.open(self.format)
    }

    pub fn open(&mut self, format: Format) -> io::Result<()> {
        (self.format, self.muted) = (format, self.speaker.is_none());
        match self.output().open(format) {
            Err(error) if !self.muted => self.mute(&error),
            result => result,
        }
    }

    pub fn play(&mut self, samples: &[u8]) {
        self.output().play(samples);
    }

    /// How many bytes have not been played yet. A speaker that has stopped working gives way to the silent one,
    /// because time has to pass all the same.
    pub fn waiting(&mut self) -> io::Result<usize> {
        if let Some(waiting) = self.output().waiting() {
            return Ok(waiting);
        }
        self.output().close();
        self.mute(&"the sound device stopped working")?;
        Ok(0)
    }

    pub fn close(&mut self) {
        self.output().close();
    }
}

#[cfg(test)]
pub mod test {
    use std::sync::Mutex;

    use super::*;

    /// What the test sees of the speaker, and decides for it.
    #[derive(Default)]
    pub struct Heard {
        pub open: Option<Format>,
        pub samples: Vec<u8>,
        pub waiting: usize,
        pub broken: bool,
        pub refuses: bool,
    }

    #[derive(Clone, Default)]
    pub struct FakeSpeaker(pub Arc<Mutex<Heard>>);

    impl Speaker for FakeSpeaker {
        fn attach(&mut self, _: Arc<dyn Bell>) {}

        fn open(&mut self, format: Format) -> io::Result<()> {
            let mut heard = self.0.lock().unwrap();
            if heard.refuses {
                return Err(io::ErrorKind::NotFound.into());
            }
            heard.open = Some(format);
            Ok(())
        }

        fn play(&mut self, samples: &[u8]) {
            let mut heard = self.0.lock().unwrap();
            heard.samples.extend_from_slice(samples);
            heard.waiting += samples.len();
        }

        fn waiting(&self) -> Option<usize> {
            let heard = self.0.lock().unwrap();
            (!heard.broken).then_some(heard.waiting)
        }

        fn close(&mut self) {
            let mut heard = self.0.lock().unwrap();
            (heard.open, heard.waiting) = (None, 0);
        }
    }
}
