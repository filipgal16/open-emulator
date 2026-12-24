//! Sound (section 5.14 of the standard): one stream that plays and one that records, both in 16-bit samples.
//!
//! Android hands us buffers of samples and waits to get them back, and that is what sets its pace. A buffer
//! to play goes back when the [`Speaker`] has played it, or is about to. Without a speaker, a silent one that
//! goes by the clock takes its place. The microphone only ever hears silence, at the same pace.

use std::collections::VecDeque;
use std::fmt::Display;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use crate::virtio::queue::{Chain, Queue};
use crate::virtio::{Bell, Device, Kind, Settings};

/// How samples come: how many a second for each channel, and how many channels. Each is two bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u8,
}

impl Format {
    fn frame(self) -> usize {
        2 * usize::from(self.channels)
    }

    fn bytes_per_second(self) -> u128 {
        u128::from(self.rate) * self.frame() as u128
    }

    /// How long this many bytes take to play.
    fn time(self, bytes: usize) -> Duration {
        Duration::from_nanos((bytes as u128 * 1_000_000_000 / self.bytes_per_second().max(1)) as u64)
    }

    /// How many bytes play in this long.
    fn bytes(self, time: Duration) -> usize {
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

/// How much sound we give the speaker ahead of time, and how much of a buffer may still be unplayed when it
/// goes back to the guest. With less than 40 ms at hand, Windows puts gaps into the sound and tells nobody:
/// it just plays slower.
const AHEAD: Duration = Duration::from_millis(60);
const ALMOST: Duration = Duration::from_millis(10);

/// How often a clock rings.
const TICK: Duration = Duration::from_millis(10);

/// Rings a bell again and again, until it is dropped.
struct Ticker {
    _stop: Sender<()>,
}

impl Ticker {
    fn new(bell: Option<&Arc<dyn Bell>>) -> io::Result<Self> {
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

// The queues. The second one is for events, of which we have none.
const CONTROL: usize = 0;
const PLAYBACK: usize = 2;
const CAPTURE: usize = 3;
const QUEUE_SIZE: u16 = 64;

// The streams, by their numbers. The queue of each is `PLAYBACK` plus its number.
const OUTPUT: usize = 0;
const INPUT: usize = 1;

/// The requests on the control queue.
mod request {
    pub const JACK_INFO: u32 = 1;
    pub const JACK_REMAP: u32 = 2;
    pub const PCM_INFO: u32 = 0x0100;
    pub const SET_PARAMETERS: u32 = 0x0101;
    pub const PREPARE: u32 = 0x0102;
    pub const RELEASE: u32 = 0x0103;
    pub const START: u32 = 0x0104;
    pub const STOP: u32 = 0x0105;
    pub const CHANNEL_MAP_INFO: u32 = 0x0200;
}

// The answers.
const OK: u32 = 0x8000;
const BAD_MESSAGE: u32 = 0x8001;
const NOT_SUPPORTED: u32 = 0x8002;
const IO_ERROR: u32 = 0x8003;

/// The end of every buffer: an answer, and how many bytes are still to be played.
const STATUS: usize = 8;

/// Signed 16-bit samples, by their number in the standard.
const S16: u8 = 5;
/// The rates we take. In the standard the first of these has the number 1, and the others follow.
const RATES: [u32; 7] = [8000, 11025, 16000, 22050, 32000, 44100, 48000];

/// The largest period and buffer a stream may have. Linux asks for some tens of milliseconds.
const PERIOD_MOST: usize = 1 << 18;
const BUFFER_MOST: usize = 1 << 20;

/// Where a stream is in its life (section 5.14.6.6.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    New,
    Set,
    Prepared,
    Running,
    Stopped,
    Released,
}

#[derive(Default)]
struct Stream {
    state: State,
    format: Format,
    period: usize,
    buffer: usize,
    /// The guest's buffers we have not used yet.
    queued: VecDeque<Chain>,
}

pub struct Sound {
    bell: Option<Arc<dyn Bell>>,
    speaker: Option<Box<dyn Speaker>>,
    silent: Silent,
    /// Whether what plays now goes to `silent`.
    muted: bool,
    streams: [Stream; 2],
    /// The buffers the speaker has, each with the count of bytes it had been given at the buffer's end.
    playing: VecDeque<(Chain, u64)>,
    given: u64,
    /// The last samples the speaker was given, as far as it may not have played them: what it drops when the
    /// stream stops, and gets again when it goes on.
    unheard: VecDeque<u8>,
    /// Whether the user has been told that there is no sound.
    told: bool,
    /// While recording: the clock, and up to when the guest has had its silence.
    microphone: Option<(Ticker, Instant)>,
}

impl Sound {
    pub fn new(speaker: Option<Box<dyn Speaker>>) -> Self {
        Self {
            bell: None,
            speaker,
            silent: Silent { bell: None, open: None, until: Instant::now() },
            muted: false,
            streams: Default::default(),
            playing: VecDeque::new(),
            given: 0,
            unheard: VecDeque::new(),
            told: false,
            microphone: None,
        }
    }

    fn output(&mut self) -> &mut dyn Speaker {
        match &mut self.speaker {
            Some(speaker) if !self.muted => speaker.as_mut(),
            _ => &mut self.silent,
        }
    }

    /// From now until the stream starts again, what plays goes to `silent`.
    fn mute(&mut self, why: &dyn Display) {
        self.muted = true;
        if !self.told {
            self.told = true;
            eprintln!("open-vmm: Android's sound is now silent: {why}");
        }
    }

    /// Keeps only as much of `unheard` as is still to be played, in whole frames.
    fn forget_heard(&mut self, waiting: usize) {
        let keep = waiting.next_multiple_of(self.streams[OUTPUT].format.frame());
        self.unheard.drain(..self.unheard.len().saturating_sub(keep));
    }

    /// Takes the buffers the guest has sent. One that is not right goes back at once.
    fn take(&mut self, queues: &mut [Queue]) {
        for (number, stream) in self.streams.iter_mut().enumerate() {
            let queue = &mut queues[PLAYBACK + number];
            // A guest that offers more than a queue holds has to wait.
            let most = usize::from(QUEUE_SIZE) - if number == OUTPUT { self.playing.len() } else { 0 };
            while stream.queued.len() < most
                && let Some(mut chain) = queue.pop()
            {
                let mut id = [0; 4];
                let named = chain.read(&mut id) == Ok(4) && u32::from_le_bytes(id) as usize == number;
                let size = match number {
                    OUTPUT => Some(chain.readable()),
                    _ => chain.writable().checked_sub(STATUS),
                };
                let ready = matches!(stream.state, State::Prepared | State::Running | State::Stopped);
                // Half a frame to play would shift every sample after it.
                let whole = |size: usize| number == INPUT || size.is_multiple_of(stream.format.frame());
                if named && ready && size.is_some_and(|size| size <= stream.period && whole(size)) {
                    stream.queued.push_back(chain);
                } else {
                    answer(queue, chain, BAD_MESSAGE, 0);
                }
            }
        }
    }

    /// Does what a request on the control queue says. `room` is how much the answer may take.
    fn control(&mut self, message: &[u8], room: usize, queues: &mut [Queue]) -> Result<Vec<u8>, u32> {
        let word = |at: usize| {
            let bytes = message.get(at..at + 4).ok_or(BAD_MESSAGE)?;
            Ok::<_, u32>(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
        };
        let code = word(0)?;
        match code {
            request::JACK_INFO | request::CHANNEL_MAP_INFO => info(&[], word(4)?, word(8)?, word(12)?, room),
            // There are no jacks to change.
            request::JACK_REMAP => Err(BAD_MESSAGE),
            request::PCM_INFO => {
                let streams = [stream_info(OUTPUT as u8), stream_info(INPUT as u8)];
                info(&streams, word(4)?, word(8)?, word(12)?, room)
            }
            request::SET_PARAMETERS | request::PREPARE | request::RELEASE | request::START | request::STOP => {
                let number = word(4)? as usize;
                if number >= self.streams.len() {
                    return Err(BAD_MESSAGE);
                }
                match code {
                    request::SET_PARAMETERS => self.set_parameters(number, message)?,
                    request::PREPARE => {
                        self.step(number, &[State::Set, State::Prepared, State::Released], State::Prepared)?;
                    }
                    request::START => self.start_stream(number)?,
                    request::STOP => {
                        self.step(number, &[State::Running], State::Stopped)?;
                        self.halt(number);
                    }
                    _ => {
                        self.step(number, &[State::Prepared, State::Stopped], State::Released)?;
                        // Every buffer has to be back before the answer to this is.
                        self.take(queues);
                        self.give_back(number, queues);
                    }
                }
                Ok(Vec::new())
            }
            _ => {
                trace!("sound request {code:#x}");
                Err(NOT_SUPPORTED)
            }
        }
    }

    /// Moves a stream on, if it is in one of the states this may be done from.
    fn step(&mut self, number: usize, from: &[State], to: State) -> Result<(), u32> {
        let state = &mut self.streams[number].state;
        if !from.contains(state) {
            return Err(BAD_MESSAGE);
        }
        *state = to;
        Ok(())
    }

    fn set_parameters(&mut self, number: usize, message: &[u8]) -> Result<(), u32> {
        let message: &[u8; 24] = message.try_into().map_err(|_| BAD_MESSAGE)?;
        let word = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().expect("four bytes"));
        let (buffer, period, features) = (word(8) as usize, word(12) as usize, word(16));
        let (channels, format, rate) = (message[20], message[21], message[22]);
        let rate = usize::from(rate).checked_sub(1).and_then(|index| RATES.get(index));
        let Some(&rate) = rate else { return Err(NOT_SUPPORTED) };
        if features != 0 || format != S16 || !(1..=2).contains(&channels) {
            return Err(NOT_SUPPORTED);
        }
        let format = Format { rate, channels };
        let fits = period > 0 && period.is_multiple_of(format.frame()) && period <= PERIOD_MOST;
        if !fits || buffer < period || !buffer.is_multiple_of(period) || buffer > BUFFER_MOST {
            return Err(BAD_MESSAGE);
        }
        self.step(number, &[State::New, State::Set, State::Prepared, State::Released], State::Set)?;
        let stream = &mut self.streams[number];
        (stream.format, stream.period, stream.buffer) = (format, period, buffer);
        Ok(())
    }

    fn start_stream(&mut self, number: usize) -> Result<(), u32> {
        let before = self.streams[number].state;
        self.step(number, &[State::Prepared, State::Stopped], State::Running)?;
        let format = self.streams[number].format;
        let started = if number == OUTPUT {
            self.muted = self.speaker.is_none();
            if let Some(Err(error)) = self.speaker.as_mut().map(|speaker| speaker.open(format)) {
                self.mute(&error);
            }
            let opened = if self.muted { self.silent.open(format) } else { Ok(()) };
            opened.map(|()| {
                // What a stop cut off.
                let cut = Vec::from(self.unheard.clone());
                self.output().play(&cut);
            })
        } else {
            Ticker::new(self.bell.as_ref()).map(|ticker| self.microphone = Some((ticker, Instant::now())))
        };
        started.map_err(|_| {
            self.streams[number].state = before;
            IO_ERROR
        })
    }

    /// Ends whatever runs for a stream.
    fn halt(&mut self, number: usize) {
        if number == OUTPUT {
            let waiting = self.output().waiting().unwrap_or(0);
            self.forget_heard(waiting);
            self.output().close();
        } else {
            self.microphone = None;
        }
    }

    /// Hands every buffer of a stream back, played or not.
    fn give_back(&mut self, number: usize, queues: &mut [Queue]) {
        let queue = &mut queues[PLAYBACK + number];
        if number == OUTPUT {
            self.unheard.clear();
            for (chain, _) in self.playing.drain(..) {
                answer(queue, chain, OK, 0);
            }
        }
        for chain in self.streams[number].queued.drain(..) {
            answer(queue, chain, OK, 0);
        }
    }

    /// Gives the speaker more, and the guest the buffers that have been played.
    fn play(&mut self, queue: &mut Queue) {
        if self.streams[OUTPUT].state != State::Running {
            return;
        }
        let format = self.streams[OUTPUT].format;
        let mut waiting = match self.output().waiting() {
            Some(waiting) => waiting,
            None => {
                // The speaker has stopped working. Time has to pass all the same.
                self.output().close();
                self.mute(&"the sound device stopped working");
                if self.silent.open(format).is_err() {
                    return;
                }
                0
            }
        };
        while waiting < format.bytes(AHEAD)
            && let Some(mut chain) = self.streams[OUTPUT].queued.pop_front()
        {
            // No longer than a period, or it would not have been taken.
            let mut samples = vec![0; chain.readable()];
            let size = chain.read(&mut samples).unwrap_or(0);
            self.output().play(&samples[..size]);
            self.unheard.extend(&samples[..size]);
            self.given += size as u64;
            waiting += size;
            self.playing.push_back((chain, self.given));
        }
        while let Some(&(_, end)) = self.playing.front()
            && waiting as u64 <= self.given - end + format.bytes(ALMOST) as u64
        {
            let (chain, _) = self.playing.pop_front().expect("checked just above");
            answer(queue, chain, OK, waiting);
        }
        self.forget_heard(waiting);
    }

    /// Fills the buffers to record into with silence, each when its time has passed.
    fn record(&mut self, queue: &mut Queue) {
        let Some((_, heard)) = &mut self.microphone else { return };
        let stream = &mut self.streams[INPUT];
        let now = Instant::now();
        // A guest that was late with its buffers does not get all the time it missed at once.
        if let Some(earliest) = now.checked_sub(stream.format.time(stream.buffer)) {
            *heard = (*heard).max(earliest);
        }
        while let Some(chain) = stream.queued.front() {
            let size = chain.writable() - STATUS;
            let due = *heard + stream.format.time(size);
            if due > now {
                break;
            }
            *heard = due;
            let mut chain = stream.queued.pop_front().expect("checked just above");
            let _ = chain.write(&vec![0; size]);
            answer(queue, chain, OK, 0);
        }
    }
}

/// Hands a buffer back with its status at the end.
fn answer(queue: &mut Queue, mut chain: Chain, status: u32, latency: usize) {
    chain.skip(chain.writable().saturating_sub(STATUS));
    let _ = chain.write(&[status, latency as u32].map(u32::to_le_bytes).concat());
    queue.push(chain);
}

/// Answers a question about `count` things from number `start` on, `size` bytes for each.
fn info(all: &[[u8; 32]], start: u32, count: u32, size: u32, room: usize) -> Result<Vec<u8>, u32> {
    let asked = start.checked_add(count).and_then(|end| all.get(start as usize..end as usize)).ok_or(BAD_MESSAGE)?;
    let answer = asked.concat();
    if (count > 0 && size != 32) || 4 + answer.len() > room {
        return Err(BAD_MESSAGE);
    }
    Ok(answer)
}

/// What a stream can do: its direction, formats, rates and channels.
fn stream_info(direction: u8) -> [u8; 32] {
    let mut info = [0; 32];
    info[8..16].copy_from_slice(&(1u64 << S16).to_le_bytes());
    let rates: u64 = (1..=RATES.len()).map(|number| 1 << number).sum();
    info[16..24].copy_from_slice(&rates.to_le_bytes());
    info[24..27].copy_from_slice(&[direction, 1, 2]);
    info
}

impl Device for Sound {
    fn kind(&self) -> Kind {
        Kind::Sound
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> Vec<u16> {
        vec![QUEUE_SIZE; 4]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        // No jacks, two streams, no channel maps.
        Arc::new([0u32, 2, 0].map(u32::to_le_bytes).concat())
    }

    fn attach(&mut self, bell: Arc<dyn Bell>) {
        if let Some(speaker) = &mut self.speaker {
            speaker.attach(bell.clone());
        }
        self.silent.attach(bell.clone());
        self.bell = Some(bell);
    }

    fn start(&mut self, _: u64) {
        self.stop();
    }

    fn stop(&mut self) {
        for number in [OUTPUT, INPUT] {
            if self.streams[number].state == State::Running {
                self.halt(number);
            }
        }
        self.streams = Default::default();
        self.playing.clear();
        self.unheard.clear();
    }

    fn work(&mut self, queues: &mut [Queue]) {
        self.take(queues);
        while let Some(mut chain) = queues[CONTROL].pop() {
            let mut message = [0; 24];
            let length = chain.read(&mut message).unwrap_or(0);
            let reply = match self.control(&message[..length], chain.writable(), queues) {
                Ok(content) => [&OK.to_le_bytes()[..], &content].concat(),
                Err(problem) => problem.to_le_bytes().to_vec(),
            };
            let _ = chain.write(&reply);
            queues[CONTROL].push(chain);
        }
        self.play(&mut queues[PLAYBACK]);
        self.record(&mut queues[CAPTURE]);
        for number in [PLAYBACK, CAPTURE, CONTROL] {
            queues[number].signal();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::virtio::PlainBell;
    use crate::virtio::queue::tests::{Driver, queue};

    /// What the test sees of the speaker, and decides for it.
    #[derive(Default)]
    struct Heard {
        open: Option<Format>,
        samples: Vec<u8>,
        waiting: usize,
        broken: bool,
        refuses: bool,
    }

    #[derive(Clone, Default)]
    struct FakeSpeaker(Arc<Mutex<Heard>>);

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

    /// 20 ms of 48 kHz stereo.
    const PERIOD: usize = 3840;

    struct Guest {
        device: Sound,
        queues: Vec<Queue>,
        drivers: Vec<Driver>,
    }

    impl Guest {
        fn new(speaker: Option<&FakeSpeaker>) -> Self {
            let mut device = Sound::new(speaker.map(|speaker| Box::new(speaker.clone()) as Box<dyn Speaker>));
            device.attach(Arc::new(PlainBell::default()));
            let (queues, drivers) = (0..4).map(|_| queue(false)).unzip();
            Self { device, queues, drivers }
        }

        fn work(&mut self) {
            self.device.work(&mut self.queues);
        }

        /// Sends a request, and returns the answer's status and content.
        fn ask(&mut self, message: &[u8]) -> (u32, Vec<u8>) {
            self.drivers[CONTROL].offer(&[message], &[512]);
            self.work();
            let size = self.drivers[CONTROL].finished().expect("an answer") as usize;
            let answer = self.drivers[CONTROL].piece(1, size);
            (u32::from_le_bytes(answer[..4].try_into().unwrap()), answer[4..].to_vec())
        }

        fn command(&mut self, code: u32, stream: usize) -> u32 {
            self.ask(&[code, stream as u32].map(u32::to_le_bytes).concat()).0
        }

        fn set(&mut self, stream: usize) -> u32 {
            self.ask(&parameters(stream, 4 * PERIOD, PERIOD, 2, S16, 7)).0
        }

        fn run(&mut self, stream: usize) {
            assert_eq!(self.set(stream), OK);
            assert_eq!(self.command(request::PREPARE, stream), OK);
            assert_eq!(self.command(request::START, stream), OK);
        }

        fn send(&mut self, samples: &[u8]) {
            self.drivers[PLAYBACK].offer(&[&0u32.to_le_bytes(), samples], &[STATUS as u32]);
            self.work();
        }

        fn record(&mut self) {
            self.drivers[CAPTURE].offer(&[&1u32.to_le_bytes()], &[PERIOD as u32, STATUS as u32]);
            self.work();
        }

        /// The status of the next buffer that came back from playing.
        fn played(&mut self) -> Option<u32> {
            self.drivers[PLAYBACK].finished()?;
            Some(u32::from_le_bytes(self.drivers[PLAYBACK].piece(2, 4).try_into().unwrap()))
        }
    }

    fn parameters(stream: usize, buffer: usize, period: usize, channels: u8, format: u8, rate: u8) -> Vec<u8> {
        let words = [request::SET_PARAMETERS, stream as u32, buffer as u32, period as u32, 0];
        [&words.map(u32::to_le_bytes).concat()[..], &[channels, format, rate, 0]].concat()
    }

    fn query(code: u32, start: u32, count: u32, size: u32) -> Vec<u8> {
        [code, start, count, size].map(u32::to_le_bytes).concat()
    }

    #[test]
    fn a_stream_lives_its_whole_life() {
        let speaker = FakeSpeaker::default();
        let mut guest = Guest::new(Some(&speaker));
        let (status, streams) = guest.ask(&query(request::PCM_INFO, 0, 2, 32));
        assert_eq!((status, streams.len()), (OK, 64));
        assert_eq!(streams[8..16], (1u64 << 5).to_le_bytes(), "16-bit samples only");
        assert_eq!(streams[16..24], 0xFEu64.to_le_bytes(), "8 to 48 kHz");
        assert_eq!((&streams[24..27], &streams[56..59]), (&[0, 1, 2][..], &[1, 1, 2][..]));

        assert_eq!(guest.set(OUTPUT), OK);
        assert_eq!(guest.command(request::PREPARE, OUTPUT), OK);
        // Linux fills the queue before it starts the stream; nothing plays yet.
        guest.send(&[7; PERIOD]);
        assert_eq!(speaker.0.lock().unwrap().open, None);
        assert_eq!(guest.command(request::START, OUTPUT), OK);
        assert_eq!(speaker.0.lock().unwrap().open, Some(Format { rate: 48000, channels: 2 }));
        assert_eq!(speaker.0.lock().unwrap().samples, [7; PERIOD]);
        assert_eq!(guest.command(request::STOP, OUTPUT), OK);
        assert_eq!(speaker.0.lock().unwrap().open, None);
        assert_eq!(guest.played(), None, "a stream that is stopped keeps its buffers");
        assert_eq!(guest.command(request::RELEASE, OUTPUT), OK);
        assert_eq!((guest.played(), guest.played()), (Some(OK), None));
    }

    #[test]
    fn a_buffer_comes_back_only_when_it_is_about_to_have_been_played() {
        let speaker = FakeSpeaker::default();
        let mut guest = Guest::new(Some(&speaker));
        guest.run(OUTPUT);
        for _ in 0..5 {
            guest.send(&[1; PERIOD]);
        }
        assert_eq!(speaker.0.lock().unwrap().samples.len(), 3 * PERIOD, "60 ms ahead and not much more");
        assert_eq!(guest.played(), None);
        speaker.0.lock().unwrap().waiting = 5 * PERIOD / 2 + 4;
        guest.work();
        // One more went to the speaker.
        assert_eq!(speaker.0.lock().unwrap().samples.len(), 4 * PERIOD);
        assert_eq!(guest.played(), None, "more than 10 ms of the first are still to come");
        speaker.0.lock().unwrap().waiting = 7 * PERIOD / 2 - 4;
        guest.work();
        assert_eq!(speaker.0.lock().unwrap().samples.len(), 4 * PERIOD);
        assert_eq!((guest.played(), guest.played()), (Some(OK), None));
    }

    #[test]
    fn what_a_stop_cuts_off_is_played_when_the_stream_goes_on() {
        let speaker = FakeSpeaker::default();
        let mut guest = Guest::new(Some(&speaker));
        guest.run(OUTPUT);
        for sample in [1, 2, 3] {
            guest.send(&[sample; PERIOD]);
        }
        // Half of the first has been heard.
        speaker.0.lock().unwrap().waiting = 5 * PERIOD / 2;
        assert_eq!(guest.command(request::STOP, OUTPUT), OK);
        speaker.0.lock().unwrap().samples.clear();
        assert_eq!(guest.command(request::START, OUTPUT), OK);
        assert_eq!(speaker.0.lock().unwrap().samples, [vec![1; PERIOD / 2], vec![2; PERIOD], vec![3; PERIOD]].concat());
        // Only the first is near enough its end; the others have yet to be heard.
        assert_eq!((guest.played(), guest.played()), (Some(OK), None));
    }

    #[test]
    fn without_a_speaker_time_passes_all_the_same() {
        let refusing = FakeSpeaker::default();
        refusing.0.lock().unwrap().refuses = true;
        // None at all, and one that does not open.
        for speaker in [None, Some(&refusing)] {
            let mut guest = Guest::new(speaker);
            let started = Instant::now();
            guest.run(OUTPUT);
            for _ in 0..5 {
                guest.send(&[1; PERIOD]);
            }
            let mut back = 0;
            while back < 5 {
                guest.work();
                back += usize::from(guest.played().is_some());
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(started.elapsed() >= Duration::from_millis(80), "100 ms of sound, less the last 10");
        }
    }

    #[test]
    fn a_speaker_that_breaks_does_not_stop_the_guest() {
        let speaker = FakeSpeaker::default();
        let mut guest = Guest::new(Some(&speaker));
        guest.run(OUTPUT);
        guest.send(&[1; PERIOD]);
        speaker.0.lock().unwrap().broken = true;
        guest.work();
        assert_eq!(guest.played(), Some(OK));
        assert_eq!(speaker.0.lock().unwrap().open, None);
    }

    #[test]
    fn the_microphone_hears_silence_at_the_right_pace() {
        let mut guest = Guest::new(None);
        guest.run(INPUT);
        let started = Instant::now();
        let memory = &guest.drivers[CAPTURE].memory;
        memory.write(crate::virtio::queue::tests::PIECES + 4096, &[9; PERIOD]).unwrap();
        guest.record();
        while guest.drivers[CAPTURE].finished().is_none() {
            std::thread::sleep(Duration::from_millis(1));
            guest.work();
        }
        assert!(started.elapsed() >= Duration::from_millis(15), "20 ms, less the time it took to start");
        assert_eq!(guest.drivers[CAPTURE].piece(1, PERIOD), [0; PERIOD]);
        assert_eq!(guest.drivers[CAPTURE].piece(2, 4), OK.to_le_bytes());
    }

    #[test]
    fn nothing_runs_while_no_stream_does() {
        let mut guest = Guest::new(None);
        let bell = Arc::new(Count::default());
        guest.device.attach(bell.clone());
        let rings = || bell.0.load(std::sync::atomic::Ordering::SeqCst);
        guest.set(OUTPUT);
        guest.command(request::PREPARE, OUTPUT);
        std::thread::sleep(3 * TICK);
        assert_eq!(rings(), 0);
        guest.command(request::START, OUTPUT);
        guest.run(INPUT);
        std::thread::sleep(5 * TICK);
        assert!(rings() > 0);
        guest.command(request::STOP, OUTPUT);
        // The guest resets the device with a stream running.
        guest.device.stop();
        std::thread::sleep(TICK);
        let before = rings();
        std::thread::sleep(5 * TICK);
        assert_eq!(rings(), before);
    }

    /// A bell that only counts.
    #[derive(Default)]
    struct Count(std::sync::atomic::AtomicU32);

    impl Bell for Count {
        fn ring(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn wait(&self) {}
    }

    #[test]
    fn parameters_we_cannot_do_are_refused() {
        let mut guest = Guest::new(None);
        for (parameters, problem) in [
            (parameters(0, 7680, PERIOD, 3, S16, 7), NOT_SUPPORTED),
            (parameters(0, 7680, PERIOD, 0, S16, 7), NOT_SUPPORTED),
            (parameters(0, 7680, PERIOD, 2, 17, 7), NOT_SUPPORTED),
            (parameters(0, 7680, PERIOD, 2, S16, 10), NOT_SUPPORTED),
            (parameters(0, 7680, PERIOD, 2, S16, 0), NOT_SUPPORTED),
            (parameters(0, 7680, 0, 2, S16, 7), BAD_MESSAGE),
            (parameters(0, 7680, 1918, 2, S16, 7), BAD_MESSAGE),
            (parameters(0, 1000, PERIOD, 2, S16, 7), BAD_MESSAGE),
            (parameters(0, 4_000_000_000, 4_000_000_000, 2, S16, 7), BAD_MESSAGE),
            (parameters(2, 7680, PERIOD, 2, S16, 7), BAD_MESSAGE),
        ] {
            assert_eq!(guest.ask(&parameters).0, problem, "{parameters:?}");
        }
        assert_eq!(guest.command(request::PREPARE, OUTPUT), BAD_MESSAGE, "none of them took");
    }

    #[test]
    fn a_guest_that_skips_steps_or_sends_half_a_request_is_told_so() {
        let mut guest = Guest::new(None);
        for code in [request::PREPARE, request::START, request::STOP, request::RELEASE] {
            assert_eq!(guest.command(code, OUTPUT), BAD_MESSAGE);
        }
        guest.set(OUTPUT);
        assert_eq!(guest.command(request::START, OUTPUT), BAD_MESSAGE);
        guest.command(request::PREPARE, OUTPUT);
        guest.command(request::START, OUTPUT);
        assert_eq!(guest.set(OUTPUT), BAD_MESSAGE, "not while it runs");
        assert_eq!(guest.command(request::RELEASE, OUTPUT), BAD_MESSAGE);

        let whole = parameters(1, 7680, PERIOD, 2, S16, 7);
        for length in 0..whole.len() {
            assert_eq!(guest.ask(&whole[..length]).0, BAD_MESSAGE, "{length} bytes");
        }
        assert_eq!(guest.command(0x999, OUTPUT), NOT_SUPPORTED);
        assert_eq!(guest.command(request::JACK_REMAP, 0), BAD_MESSAGE);
        assert_eq!(guest.ask(&query(request::JACK_INFO, 0, 1, 24)).0, BAD_MESSAGE, "there are none");
        assert_eq!(guest.ask(&query(request::CHANNEL_MAP_INFO, 0, 0, 24)).0, OK);
        for (start, count, size) in [(2, 1, 32), (u32::MAX, 2, 32), (0, 1, 31)] {
            assert_eq!(guest.ask(&query(request::PCM_INFO, start, count, size)).0, BAD_MESSAGE);
        }
    }

    #[test]
    fn buffers_that_are_not_right_come_straight_back() {
        let mut guest = Guest::new(None);
        guest.send(&[0; PERIOD]);
        assert_eq!(guest.played(), Some(BAD_MESSAGE), "no stream is ready for it");
        guest.run(OUTPUT);
        guest.send(&[0; PERIOD + 4]);
        assert_eq!(guest.played(), Some(BAD_MESSAGE), "longer than a period");
        guest.send(&[0; 1]);
        assert_eq!(guest.played(), Some(BAD_MESSAGE), "not a whole frame");
        for (readable, writable) in [(&[][..], &[8][..]), (&[&[1, 0, 0, 0][..]][..], &[8][..]), (&[][..], &[][..])] {
            guest.drivers[PLAYBACK].offer(readable, writable);
            guest.work();
            assert!(guest.drivers[PLAYBACK].finished().is_some());
        }
        // Nowhere to put the status.
        guest.run(INPUT);
        guest.drivers[CAPTURE].offer(&[&1u32.to_le_bytes()], &[4]);
        guest.work();
        assert_eq!(guest.drivers[CAPTURE].finished(), Some(4));
    }
}
