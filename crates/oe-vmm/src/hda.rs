//! The sound card for Android 11, which does not know the one in [`virtio::sound`](crate::virtio::sound): Intel's
//! "High Definition Audio", as the specification of that name, revision 1.0a, describes it.
//!
//! There are two parts. The controller sits on the PCI bus. It fetches samples from the guest's memory by itself,
//! through a list of buffers that goes round in circles, and raises an interrupt at the end of a buffer. The
//! [`Codec`] is the chip that would have the sockets. The guest sends it orders through a ring in memory, and the
//! answers come back through another.
//!
//! What plays goes to a [`Voice`], which sets the pace. The microphone only ever hears silence.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::bus::{Device, lock};
use crate::ioapic::{Message, Processors};
use crate::memory::{GuestMemory, OutOfRange};
use crate::pci::{Config, Function, Identity};
use crate::record::{Kept, Record};
use crate::speaker::{AHEAD, Format, Speaker, Ticker, Voice};
use crate::virtio::{Bell, PlainBell};

/// How much of the address space it takes.
pub const SIZE: u32 = 0x4000;

// The registers (section 3.3), by their offsets.
const ABILITIES: u64 = 0x00;
const VERSION_MAJOR: u64 = 0x03;
const OUT_PAYLOAD: u64 = 0x04;
const IN_PAYLOAD: u64 = 0x06;
const CONTROL: u64 = 0x08;
const CODECS_AWAKE: u64 = 0x0E;
const INTERRUPTS_ON: u64 = 0x20;
const INTERRUPTS: u64 = 0x24;
const CLOCK: u64 = 0x30;
const ORDERS_LOW: u64 = 0x40;
const ORDERS_HIGH: u64 = 0x44;
const ORDERS_WRITTEN: u64 = 0x48;
const ORDERS_READ: u64 = 0x4A;
const ORDERS_CONTROL: u64 = 0x4C;
const ORDERS_SIZE: u64 = 0x4E;
const ANSWERS_LOW: u64 = 0x50;
const ANSWERS_HIGH: u64 = 0x54;
const ANSWERS_WRITTEN: u64 = 0x58;
const ANSWERS_COUNT: u64 = 0x5A;
const ANSWERS_CONTROL: u64 = 0x5C;
const ANSWERS_STATUS: u64 = 0x5D;
const ANSWERS_SIZE: u64 = 0x5E;
const POSITIONS_LOW: u64 = 0x70;
const POSITIONS_HIGH: u64 = 0x74;
const STREAMS: u64 = 0x80;
/// Where the registers that do something end.
const END: u64 = STREAMS + 2 * STREAM_SIZE;

// The registers of a stream, by their offsets in its part.
const STREAM_SIZE: u64 = 0x20;
const STREAM_CONTROL: u64 = 0x00;
const STREAM_STATUS: u64 = 0x03;
const STREAM_POSITION: u64 = 0x04;
const STREAM_LENGTH: u64 = 0x08;
const STREAM_LAST: u64 = 0x0C;
const STREAM_FIFO: u64 = 0x10;
const STREAM_FORMAT: u64 = 0x12;
const STREAM_LIST_LOW: u64 = 0x18;
const STREAM_LIST_HIGH: u64 = 0x1C;

/// One stream that records and one that plays, and addresses of 64 bits.
const ABILITIES_VALUE: u16 = 1 << 12 | 1 << 8 | 1;
/// The controller runs. Without this bit it is in its reset.
const RUNNING: u32 = 1;
/// Bits of `INTERRUPTS_ON` and `INTERRUPTS`: an answer has come, and any at all. The streams have the lowest.
const FROM_ANSWERS: u32 = 1 << 30;
const ANY: u32 = 1 << 31;
/// In the two positions of the rings: back to the start.
const TO_START: u16 = 1 << 15;
/// The rings: only 256 entries, and that is what is set.
const RING_SIZE: u8 = 0x42;
const ORDERS_RUN: u8 = 2;
const ANSWERS_RUN: u8 = 2;
/// In `ANSWERS_CONTROL` and `ANSWERS_STATUS`.
const ANSWERS_TELL: u8 = 1;

// Bits of a stream's control and status.
const STREAM_RESET: u32 = 1;
const STREAM_RUN: u32 = 2;
const STREAM_TELL: u32 = 4;
const BUFFER_DONE: u8 = 4;
const FIFO_READY: u8 = 0x20;

/// The streams, by their numbers here.
const INPUT: usize = 0;
const OUTPUT: usize = 1;

/// The most entries a list of buffers has.
const BUFFERS_MOST: usize = 256;

#[derive(Default)]
struct Stream {
    control: u32,
    done: bool,
    /// How far the guest's buffers are used, counted from the start of the first.
    position: u32,
    length: u32,
    last: u16,
    format: u16,
    list: u64,
    /// The buffers, while it runs: address, size, and whether to tell the guest at the end.
    buffers: Vec<(u64, u32, bool)>,
    /// The buffer it is in, and how far.
    buffer: usize,
    offset: u32,
    /// It has begun to run, and the device's thread knows of it.
    started: bool,
}

/// A stream that ran starts again by itself, and goes on in the same buffer.
impl Kept for Stream {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.control, &mut self.done, &mut self.position, &mut self.length, &mut self.last]);
        record.keep([&mut self.format, &mut self.list, &mut self.buffers, &mut self.buffer, &mut self.offset]);
    }
}

impl Stream {
    fn runs(&self) -> bool {
        self.control & STREAM_RUN != 0
    }

    /// Reads the list of buffers.
    fn load(&mut self, memory: &GuestMemory) -> Result<(), OutOfRange> {
        self.buffers.clear();
        for index in 0..(usize::from(self.last) + 1).min(BUFFERS_MOST) {
            let entry: [u8; 16] = memory.read_array(self.list.wrapping_add(16 * index as u64))?;
            let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().expect("four bytes"));
            self.buffers.push((u64::from(word(0)) | u64::from(word(4)) << 32, word(8), word(12) & 1 != 0));
        }
        // An empty list would keep us here for ever.
        if self.buffers.iter().all(|(_, size, _)| *size == 0) {
            self.buffers.clear();
        }
        (self.buffer, self.offset) = (0, 0);
        Ok(())
    }

    /// Goes on by `size` bytes. `use_piece` gets the address and the size of each piece of memory on the way.
    fn go(&mut self, mut size: u32, mut use_piece: impl FnMut(u64, u32)) {
        while size > 0
            && let Some(&(address, whole, tell)) = self.buffers.get(self.buffer)
        {
            let piece = size.min(whole.saturating_sub(self.offset));
            if piece > 0 {
                use_piece(address.wrapping_add(u64::from(self.offset)), piece);
            }
            (size, self.offset, self.position) = (size - piece, self.offset + piece, self.position.wrapping_add(piece));
            if self.offset >= whole {
                self.done |= tell;
                (self.buffer, self.offset) = ((self.buffer + 1) % self.buffers.len(), 0);
            }
            if self.length > 0 {
                self.position %= self.length;
            }
        }
    }

    /// What the format register says. The sizes other than 16 bits are not offered, and the guest does not ask
    /// for them.
    fn samples(&self) -> Format {
        let format = u32::from(self.format);
        let base = if format & 1 << 14 != 0 { 44_100 } else { 48_000 };
        let rate = base * ((format >> 11 & 7) + 1) / ((format >> 8 & 7) + 1);
        Format { rate, channels: ((format & 15) + 1).min(2) as u8 }
    }
}

/// The controller.
pub struct Hda {
    config: Config,
    /// Where the control word of the interrupt messages lies in `config`.
    message_control: u8,
    memory: GuestMemory,
    processors: Arc<dyn Processors>,
    bell: Arc<dyn Bell>,
    /// What the clock showed at a moment.
    clock: (u32, Instant),
    codec: Codec,
    control: u32,
    awake: u8,
    interrupts_on: u32,
    orders: u64,
    orders_written: u8,
    orders_read: u16,
    orders_control: u8,
    answers: u64,
    answers_written: u8,
    answers_count: u16,
    answers_control: u8,
    answers_status: u8,
    /// Where the guest wants to find the positions of the streams. Bit 0 says that it does.
    positions: u64,
    streams: [Stream; 2],
    voice: Voice,
    /// While recording: the clock, since when, and how many bytes the guest has had.
    microphone: Option<(Ticker, Instant, u64)>,
}

impl Hda {
    /// Makes the device, with its registers at `address`. The caller has a thread that calls [`Hda::turn`].
    pub fn new(address: u32, memory: GuestMemory, processors: Arc<dyn Processors>, speaker: Option<Box<dyn Speaker>>) -> Self {
        // Intel's sixth "I/O controller hub", which every driver knows.
        let mut config =
            Config::new(Identity { vendor: 0x8086, device: 0x2668, subsystem: 0x1100, revision: 1, class: 0x04_0300 });
        config.range(0, address, SIZE);
        // Linux changes a byte at 0x44 of this controller, so nothing of ours may lie there.
        config.leave_room(0x60);
        // The control word, the address and the data of the message.
        let message_control = config.capability(0x05, &[0; 8]);
        config.allow(message_control, &[0x01, 0x00, 0xFC, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        let bell: Arc<dyn Bell> = Arc::new(PlainBell::default());
        let mut voice = Voice::new(speaker);
        voice.attach(bell.clone());
        Self {
            config,
            message_control,
            memory,
            processors,
            bell,
            clock: (0, Instant::now()),
            codec: Codec::default(),
            control: 0,
            awake: 0,
            interrupts_on: 0,
            orders: 0,
            orders_written: 0,
            orders_read: 0,
            orders_control: 0,
            answers: 0,
            answers_written: 0,
            answers_count: 0,
            answers_control: 0,
            answers_status: 0,
            positions: 0,
            streams: Default::default(),
            voice,
            microphone: None,
        }
    }

    /// The clock, which ticks 24 million times a second.
    fn ticks(&self) -> u32 {
        self.clock.0.wrapping_add((self.clock.1.elapsed().as_nanos() * 24 / 1000) as u32)
    }

    pub fn bell(&self) -> Arc<dyn Bell> {
        self.bell.clone()
    }

    /// Waits for the bell once, and moves samples.
    pub fn turn(device: &Mutex<Self>, bell: &dyn Bell) {
        bell.wait();
        lock(device).work();
    }

    /// Back to how it was when the machine started.
    fn reset(&mut self) {
        self.codec = Codec::default();
        (self.awake, self.interrupts_on, self.positions) = (0, 0, 0);
        (self.orders, self.orders_written, self.orders_read, self.orders_control) = (0, 0, 0, 0);
        (self.answers, self.answers_written, self.answers_count) = (0, 0, 0);
        (self.answers_control, self.answers_status) = (0, 0);
        for stream in 0..self.streams.len() {
            self.halt(stream);
            self.streams[stream] = Stream::default();
        }
    }

    /// Which interrupts there are causes for.
    fn causes(&self) -> u32 {
        let mut causes = 0;
        for (number, stream) in self.streams.iter().enumerate() {
            causes |= u32::from(stream.done && stream.control & STREAM_TELL != 0) << number;
        }
        if self.answers_status & self.answers_control & ANSWERS_TELL != 0 {
            causes |= FROM_ANSWERS;
        }
        causes | if causes & self.interrupts_on != 0 { ANY } else { 0 }
    }

    /// Sends an interrupt if there is a cause for one that the guest wants to hear of.
    fn tell(&self) {
        let at = self.message_control;
        if self.causes() & ANY == 0 || self.interrupts_on & ANY == 0 || self.config.word(at) & 1 == 0 {
            return;
        }
        let address = u32::from(self.config.word(at + 2)) | u32::from(self.config.word(at + 4)) << 16;
        self.processors.interrupt(Message::from_memory_write(address, self.config.word(at + 6).into()));
    }

    /// Passes the guest's orders to the codec, and the answers back.
    fn pass_orders(&mut self) -> Result<(), OutOfRange> {
        let mut answered = 0;
        while self.orders_control & ORDERS_RUN != 0
            && self.answers_control & ANSWERS_RUN != 0
            && self.orders_read != u16::from(self.orders_written)
        {
            self.orders_read = (self.orders_read + 1) % 256;
            let order = self.memory.read_u32(self.orders.wrapping_add(4 * u64::from(self.orders_read)))?;
            // Nobody has the other addresses.
            if order >> 28 != 0 {
                continue;
            }
            let answer = self.codec.order(order);
            self.answers_written = self.answers_written.wrapping_add(1);
            let entry = [answer, 0].map(u32::to_le_bytes).concat();
            self.memory.write(self.answers.wrapping_add(8 * u64::from(self.answers_written)), &entry)?;
            answered += 1;
        }
        if answered > 0 {
            // The guest can ask to be told only after a number of answers, but also when there are no more orders.
            self.answers_status |= ANSWERS_TELL;
            self.tell();
        }
        Ok(())
    }

    fn halt(&mut self, number: usize) {
        if std::mem::take(&mut self.streams[number].started) {
            if number == OUTPUT { self.voice.close() } else { self.microphone = None }
        }
        self.streams[number].buffers.clear();
    }

    /// What the device's thread does: starts what the guest has started, and moves samples.
    fn work(&mut self) {
        for number in [INPUT, OUTPUT] {
            if !self.streams[number].runs() {
                continue;
            }
            if !self.streams[number].started
                && let Err(problem) = self.start(number)
            {
                trace!("sound stream {number}: {problem}");
                self.streams[number].control &= !STREAM_RUN;
                continue;
            }
            let moved = if number == OUTPUT { self.play() } else { self.record() };
            if moved > 0 {
                self.note_position(number);
            }
        }
        self.tell();
    }

    fn start(&mut self, number: usize) -> io::Result<()> {
        let stream = &mut self.streams[number];
        // They are there already if the machine was saved while the stream ran.
        if stream.buffers.is_empty() {
            stream.load(&self.memory).map_err(io::Error::other)?;
        }
        let format = stream.samples();
        if number == OUTPUT {
            self.voice.open(format)?;
            // The speaker needs some sound at hand. If that came from the guest, its buffers would be used up in
            // leaps. So there is a little silence first, and then the guest's go at an even pace.
            self.voice.play(&vec![0; whole(format.bytes(AHEAD), format)]);
        } else {
            self.microphone = Some((Ticker::new(Some(&self.bell))?, Instant::now(), 0));
        }
        self.streams[number].started = true;
        Ok(())
    }

    /// Gives the speaker as much as it has played. Returns how much that was.
    fn play(&mut self) -> usize {
        let Ok(waiting) = self.voice.waiting() else { return 0 };
        let stream = &mut self.streams[OUTPUT];
        let format = stream.samples();
        let size = whole(format.bytes(AHEAD).saturating_sub(waiting), format);
        let mut samples = Vec::with_capacity(size);
        stream.go(size as u32, |address, piece| {
            let start = samples.len();
            samples.resize(start + piece as usize, 0);
            // Memory that is not there is silent.
            let _ = self.memory.read(address, &mut samples[start..]);
        });
        // Without buffers there is nothing to hear, but time passes.
        samples.resize(size, 0);
        self.codec.set_volume(&mut samples, format.channels);
        self.voice.play(&samples);
        size
    }

    /// Fills the guest's buffers with as much silence as time has passed.
    fn record(&mut self) -> usize {
        let Some((_, since, given)) = &mut self.microphone else { return 0 };
        let stream = &mut self.streams[INPUT];
        let format = stream.samples();
        let heard = whole(format.bytes(since.elapsed()), format) as u64;
        // After a long pause of the PC the guest does not get all of it.
        let size = heard.saturating_sub(*given).min(u64::from(stream.length));
        *given = heard;
        stream.go(size as u32, |address, piece| {
            let _ = self.memory.write(address, &vec![0; piece as usize]);
        });
        size as usize
    }

    /// Writes how far a stream is to where the guest looks for it.
    fn note_position(&self, number: usize) {
        if self.positions & 1 != 0 {
            let place = (self.positions & !127).wrapping_add(8 * number as u64);
            let _ = self.memory.write(place, &self.streams[number].position.to_le_bytes());
        }
    }

    /// All registers, as bytes.
    fn registers(&self) -> [u8; END as usize] {
        let mut registers = [0; END as usize];
        let mut put = |offset: u64, bytes: &[u8]| registers[offset as usize..][..bytes.len()].copy_from_slice(bytes);
        put(ABILITIES, &ABILITIES_VALUE.to_le_bytes());
        put(VERSION_MAJOR, &[1]);
        // How many words fit into a frame of the wire between controller and codec, by the specification.
        put(OUT_PAYLOAD, &0x3Cu16.to_le_bytes());
        put(IN_PAYLOAD, &0x1Du16.to_le_bytes());
        put(CONTROL, &self.control.to_le_bytes());
        put(CODECS_AWAKE, &[self.awake]);
        put(INTERRUPTS_ON, &self.interrupts_on.to_le_bytes());
        put(INTERRUPTS, &self.causes().to_le_bytes());
        put(CLOCK, &self.ticks().to_le_bytes());
        put(ORDERS_LOW, &self.orders.to_le_bytes());
        put(ORDERS_WRITTEN, &[self.orders_written]);
        put(ORDERS_READ, &self.orders_read.to_le_bytes());
        put(ORDERS_CONTROL, &[self.orders_control]);
        put(ORDERS_SIZE, &[RING_SIZE]);
        put(ANSWERS_LOW, &self.answers.to_le_bytes());
        put(ANSWERS_WRITTEN, &[self.answers_written]);
        put(ANSWERS_COUNT, &self.answers_count.to_le_bytes());
        put(ANSWERS_CONTROL, &[self.answers_control]);
        put(ANSWERS_STATUS, &[self.answers_status]);
        put(ANSWERS_SIZE, &[RING_SIZE]);
        put(POSITIONS_LOW, &self.positions.to_le_bytes());
        for (stream, start) in self.streams.iter().zip((STREAMS..).step_by(STREAM_SIZE as usize)) {
            put(start + STREAM_CONTROL, &stream.control.to_le_bytes());
            let done = if stream.done { BUFFER_DONE } else { 0 };
            put(start + STREAM_STATUS, &[done | if stream.runs() { FIFO_READY } else { 0 }]);
            put(start + STREAM_POSITION, &stream.position.to_le_bytes());
            put(start + STREAM_LENGTH, &stream.length.to_le_bytes());
            put(start + STREAM_LAST, &stream.last.to_le_bytes());
            put(start + STREAM_FIFO, &0xFFu16.to_le_bytes());
            put(start + STREAM_FORMAT, &stream.format.to_le_bytes());
            put(start + STREAM_LIST_LOW, &stream.list.to_le_bytes());
        }
        registers
    }

    /// Takes one byte that the guest writes. Registers of more than one byte act when their last one is written.
    fn set_byte(&mut self, offset: u64, value: u8) {
        if self.control & RUNNING == 0 && offset != CONTROL {
            return;
        }
        if (STREAMS..END).contains(&offset) {
            return self.set_stream_byte(((offset - STREAMS) / STREAM_SIZE) as usize, (offset - STREAMS) % STREAM_SIZE, value);
        }
        match offset {
            CONTROL => {
                let before = std::mem::replace(&mut self.control, u32::from(value) & RUNNING);
                if self.control == 0 {
                    self.reset();
                } else if before == 0 {
                    // The codec, number 0, says that it is there.
                    self.awake = 1;
                }
            }
            CODECS_AWAKE => self.awake &= !value,
            _ if (INTERRUPTS_ON..INTERRUPTS_ON + 4).contains(&offset) => {
                set(&mut self.interrupts_on, offset - INTERRUPTS_ON, value);
                if offset == INTERRUPTS_ON + 3 {
                    self.tell();
                }
            }
            _ if (ORDERS_LOW..ORDERS_HIGH + 4).contains(&offset) => set_wide(&mut self.orders, offset - ORDERS_LOW, value, 127),
            ORDERS_WRITTEN => self.orders_written = value,
            // It stays as written, so that the guest sees that it has been heard.
            _ if offset == ORDERS_READ + 1 => self.orders_read = u16::from(value) << 8 & TO_START,
            ORDERS_CONTROL => self.orders_control = value & (ORDERS_RUN | 1),
            _ if (ANSWERS_LOW..ANSWERS_HIGH + 4).contains(&offset) => {
                set_wide(&mut self.answers, offset - ANSWERS_LOW, value, 127);
            }
            _ if offset == ANSWERS_WRITTEN + 1 && u16::from(value) << 8 & TO_START != 0 => self.answers_written = 0,
            ANSWERS_COUNT => self.answers_count = value.into(),
            ANSWERS_CONTROL => self.answers_control = value & 7,
            ANSWERS_STATUS => self.answers_status &= !value,
            _ if (POSITIONS_LOW..POSITIONS_HIGH + 4).contains(&offset) => {
                set_wide(&mut self.positions, offset - POSITIONS_LOW, value, 126);
            }
            _ => {}
        }
        if matches!(offset, ORDERS_WRITTEN | ORDERS_CONTROL | ANSWERS_CONTROL)
            && let Err(problem) = self.pass_orders()
        {
            trace!("orders for the sound card: {problem}");
        }
    }

    fn set_stream_byte(&mut self, number: usize, offset: u64, value: u8) {
        let stream = &mut self.streams[number];
        match offset {
            STREAM_CONTROL => {
                let ran = stream.runs();
                stream.control = stream.control & !0xFF | u32::from(value & 0x1F);
                if value & STREAM_RESET as u8 != 0 {
                    self.halt(number);
                    self.streams[number] = Stream { control: STREAM_RESET, ..Stream::default() };
                } else if ran && !self.streams[number].runs() {
                    self.halt(number);
                } else if !ran {
                    self.bell.ring();
                }
            }
            1 | 2 => stream.control = stream.control & !(0xFF << (8 * offset)) | u32::from(value) << (8 * offset),
            STREAM_STATUS => stream.done &= value & BUFFER_DONE == 0,
            _ if (STREAM_LENGTH..STREAM_LENGTH + 4).contains(&offset) => set(&mut stream.length, offset - STREAM_LENGTH, value),
            STREAM_LAST => stream.last = value.into(),
            STREAM_FORMAT => stream.format = stream.format & 0xFF00 | u16::from(value),
            _ if offset == STREAM_FORMAT + 1 => stream.format = stream.format & 0xFF | u16::from(value) << 8,
            _ if (STREAM_LIST_LOW..STREAM_LIST_HIGH + 4).contains(&offset) => {
                set_wide(&mut stream.list, offset - STREAM_LIST_LOW, value, 127);
            }
            _ => {}
        }
    }
}

/// `size`, less what is not a whole frame.
fn whole(size: usize, format: Format) -> usize {
    size - size % format.frame()
}

fn set(register: &mut u32, byte: u64, value: u8) {
    *register = *register & !(0xFF << (8 * byte)) | u32::from(value) << (8 * byte);
}

/// The same for an address, of which the bits in `fixed` are always zero.
fn set_wide(register: &mut u64, byte: u64, value: u8, fixed: u64) {
    *register = (*register & !(0xFF << (8 * byte)) | u64::from(value) << (8 * byte)) & !fixed;
}

impl Function for Hda {
    fn read_config(&mut self, offset: u8, data: &mut [u8]) {
        self.config.read(offset, data);
    }

    fn write_config(&mut self, offset: u8, data: &[u8]) {
        self.config.write(offset, data);
    }
}

impl Kept for Hda {
    fn keep(&mut self, record: &mut Record) {
        self.clock = (self.ticks(), Instant::now());
        record.keep([&mut self.config, &mut self.clock.0, &mut self.codec, &mut self.streams]);
        record.keep([&mut self.control, &mut self.awake, &mut self.interrupts_on, &mut self.positions]);
        record.keep([&mut self.orders, &mut self.orders_written, &mut self.orders_read, &mut self.orders_control]);
        record.keep([&mut self.answers, &mut self.answers_written, &mut self.answers_count]);
        record.keep([&mut self.answers_control, &mut self.answers_status]);
    }
}

impl Device for Hda {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        let registers = self.registers();
        for (at, byte) in (offset as usize..).zip(data) {
            *byte = registers.get(at).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        for (at, byte) in (offset..).zip(data) {
            self.set_byte(at, *byte);
        }
    }
}

// The parts of the codec, which the guest finds by asking.
const ROOT: u8 = 0;
const GROUP: u8 = 1;
const CONVERTER_OUT: u8 = 2;
const SOCKET_OUT: u8 = 3;
const CONVERTER_IN: u8 = 4;
const SOCKET_IN: u8 = 5;

/// The loudest step of the volume, at which nothing is changed. Each step below it is 1 dB less.
const LOUDEST: u8 = 0x4A;
const MUTE: u8 = 0x80;

/// The chip behind the controller (section 7): a way out to a socket, and a way in from another.
struct Codec {
    /// The volume on the way out and on the way in, left and right.
    volumes: [[u8; 2]; 2],
    /// What the guest has set for each part and wants to read back: format, stream, power, socket and amplifier.
    formats: [u16; 6],
    streams: [u8; 6],
    power: [u8; 6],
    sockets: [u8; 6],
    amplifiers: [u8; 6],
}

impl Default for Codec {
    fn default() -> Self {
        Self {
            volumes: [[LOUDEST; 2]; 2],
            formats: [0; 6],
            streams: [0; 6],
            power: [0; 6],
            sockets: [0, 0, 0, 0x40, 0, 0x20],
            amplifiers: [2; 6],
        }
    }
}

impl Kept for Codec {
    fn keep(&mut self, record: &mut Record) {
        let Self { volumes, formats, streams, power, sockets, amplifiers } = self;
        record.keep([volumes, formats, streams, power, sockets, amplifiers]);
    }
}

impl Codec {
    /// Answers an order: a part's number, what to do, and a value. Some orders have 4 bits and a value of 16, the
    /// others 12 bits and a value of 8.
    fn order(&mut self, order: u32) -> u32 {
        let (part, what, value) = ((order >> 20 & 0x7F) as u8, order >> 8 & 0xFFF, order as u8);
        let at = usize::from(part);
        if at >= self.formats.len() {
            return 0;
        }
        let volume = match part {
            CONVERTER_OUT => Some(0),
            CONVERTER_IN => Some(1),
            _ => None,
        };
        let long = order as u16;
        match what >> 8 {
            // The format of the samples.
            0x2 => {
                self.formats[at] = long;
                return 0;
            }
            0xA => return self.formats[at].into(),
            // The volume. The value says which side, in or out.
            0x3 => {
                if let Some(volume) = volume {
                    for (side, bit) in [(0, 13), (1, 12)] {
                        if long & 1 << bit != 0 {
                            self.volumes[volume][side] = value & MUTE | (value & !MUTE).min(LOUDEST);
                        }
                    }
                }
                return 0;
            }
            0xB => return volume.map_or(0, |volume| self.volumes[volume][usize::from(long & 1 << 13 == 0)].into()),
            _ => {}
        }
        match what {
            0xF00 => return describe(part, value),
            // What it is connected to: the first entries of a list of one.
            0xF02 if value == 0 => return connection(part).unwrap_or(0).into(),
            0xF05 => return u32::from(self.power[at]) * 0x11,
            0xF06 => return self.streams[at].into(),
            0xF07 => return self.sockets[at].into(),
            // Something is plugged in.
            0xF09 if matches!(part, SOCKET_OUT | SOCKET_IN) => return 1 << 31,
            0xF0C => return self.amplifiers[at].into(),
            // What the sockets are, as a PC's maker would describe them: a green one for speakers and a blue one to
            // record from, both at the back. That something is plugged in cannot be asked.
            0xF1C if part == SOCKET_OUT => return 0x0101_4110,
            0xF1C if part == SOCKET_IN => return 0x0181_3120,
            0xF20 if part == GROUP => return NAME,
            0x705 => self.power[at] = value & 3,
            0x706 => self.streams[at] = value,
            0x707 => self.sockets[at] = value,
            0x70C => self.amplifiers[at] = value,
            0x7FF => *self = Self::default(),
            _ => {}
        }
        0
    }

    /// Does to samples what the volume says.
    fn set_volume(&self, samples: &mut [u8], channels: u8) {
        let factors = self.volumes[0].map(|volume| match volume {
            LOUDEST => None,
            _ if volume & MUTE != 0 => Some(0.0),
            _ => Some(10f32.powf((f32::from(volume) - f32::from(LOUDEST)) / 20.0)),
        });
        if factors == [None; 2] {
            return;
        }
        for (index, sample) in samples.chunks_exact_mut(2).enumerate() {
            if let Some(factor) = factors[index % usize::from(channels)] {
                let louder = f32::from(i16::from_le_bytes([sample[0], sample[1]]));
                sample.copy_from_slice(&((louder * factor) as i16).to_le_bytes());
            }
        }
    }
}

/// The codec's maker and model. There is no real one of this name; virtual machines use it.
const NAME: u32 = 0x1AF4_0022;

fn connection(part: u8) -> Option<u8> {
    match part {
        SOCKET_OUT => Some(CONVERTER_OUT),
        CONVERTER_IN => Some(SOCKET_IN),
        _ => None,
    }
}

/// Describes a part of the codec (section 7.3.4).
fn describe(part: u8, question: u8) -> u32 {
    // Bits of what a part is.
    const STEREO: u32 = 1;
    const VOLUME_IN: u32 = 1 << 1;
    const VOLUME_OUT: u32 = 1 << 2;
    const OWN_VOLUME: u32 = 1 << 3;
    const OWN_FORMATS: u32 = 1 << 4;
    const CONNECTED: u32 = 1 << 8;
    const RECORDS: u32 = 1 << 20;
    const SOCKET: u32 = 4 << 20;
    /// 16-bit samples, and all rates from 8 to 48 kHz.
    const FORMATS: u32 = 1 << 17 | 0x7F;
    /// It can be silent, and has this many steps of 1 dB.
    const VOLUME: u32 = 1 << 31 | 3 << 16 | (LOUDEST as u32) << 8 | LOUDEST as u32;
    match (question, part) {
        (0x00, ROOT) => NAME,
        (0x02, ROOT) => 0x0010_0101,
        // The first part below, and how many.
        (0x04, ROOT) => 1 << 16 | 1,
        (0x04, GROUP) => 2 << 16 | 4,
        // It is for sound.
        (0x05, GROUP) => 1,
        (0x08, GROUP) => 0x0808,
        (0x09, CONVERTER_OUT) => STEREO | VOLUME_OUT | OWN_VOLUME | OWN_FORMATS,
        (0x09, SOCKET_OUT) => SOCKET | CONNECTED | STEREO,
        (0x09, CONVERTER_IN) => RECORDS | CONNECTED | STEREO | VOLUME_IN | OWN_VOLUME | OWN_FORMATS,
        (0x09, SOCKET_IN) => SOCKET | STEREO,
        (0x0A, GROUP | CONVERTER_OUT | CONVERTER_IN) => FORMATS,
        // Plain samples, not packed in any way.
        (0x0B, GROUP | CONVERTER_OUT | CONVERTER_IN) => 1,
        (0x0C, SOCKET_OUT) => 1 << 4,
        (0x0C, SOCKET_IN) => 1 << 5,
        (0x0D, CONVERTER_IN) | (0x12, CONVERTER_OUT) => VOLUME,
        (0x0E, _) => connection(part).map_or(0, |_| 1),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::record;
    use crate::speaker::test::FakeSpeaker;

    /// Counts the interrupts.
    #[derive(Default)]
    struct Counter(Mutex<Vec<Message>>);

    impl Processors for Counter {
        fn interrupt(&self, message: Message) {
            lock(&self.0).push(message);
        }
    }

    const ORDERS: u64 = 0x1000;
    const ANSWERS: u64 = 0x2000;
    const LIST: u64 = 0x3000;
    const POSITIONS: u64 = 0x4000;
    const SOUND: u64 = 0x1_0000;
    /// 20 ms of 48 kHz stereo.
    const PERIOD: usize = 3840;
    const OUT: u64 = STREAMS + STREAM_SIZE;

    struct Guest {
        device: Hda,
        memory: GuestMemory,
        interrupts: Arc<Counter>,
        written: u8,
    }

    impl Guest {
        /// A guest that has set up the controller as Linux does.
        fn new(speaker: Option<&FakeSpeaker>) -> Self {
            let (memory, interrupts) = (GuestMemory::new(1 << 20).unwrap(), Arc::new(Counter::default()));
            let speaker = speaker.map(|speaker| Box::new(speaker.clone()) as Box<dyn Speaker>);
            let device = Hda::new(0xC000_0000, memory.clone(), interrupts.clone(), speaker);
            let mut guest = Self { device, memory, interrupts, written: 0 };
            let at = guest.device.message_control;
            guest.device.write_config(at, &[1, 0]);
            guest.device.write_config(at + 2, &0xFEE0_1000u32.to_le_bytes());
            guest.device.write_config(at + 6, &0x41u16.to_le_bytes());
            // Linux writes here, and it must not change the address above.
            guest.device.write_config(0x44, &[0]);
            guest.set(CONTROL, 1);
            assert_eq!(guest.get(CODECS_AWAKE) as u16, 1, "there is one codec");
            guest.set(ORDERS_LOW, ORDERS as u32);
            guest.set(ANSWERS_LOW, ANSWERS as u32);
            guest.device.write(ORDERS_READ, &TO_START.to_le_bytes());
            assert_eq!((guest.get(ORDERS_WRITTEN) >> 16) as u16, TO_START);
            guest.device.write(ORDERS_READ, &[0, 0]);
            assert_eq!(guest.get(ORDERS_WRITTEN) >> 16, 0);
            guest.device.write(ANSWERS_WRITTEN, &TO_START.to_le_bytes());
            guest.device.write(ANSWERS_COUNT, &[1, 0]);
            guest.device.write(ORDERS_CONTROL, &[ORDERS_RUN]);
            guest.device.write(ANSWERS_CONTROL, &[ANSWERS_RUN | ANSWERS_TELL]);
            guest.set(INTERRUPTS_ON, ANY | FROM_ANSWERS | 3);
            guest.set(POSITIONS_LOW, POSITIONS as u32 | 1);
            guest
        }

        fn set(&mut self, offset: u64, value: u32) {
            self.device.write(offset, &value.to_le_bytes());
        }

        fn get(&mut self, offset: u64) -> u32 {
            let mut value = [0; 4];
            self.device.read(offset, &mut value);
            u32::from_le_bytes(value)
        }

        fn order(&mut self, part: u8, order: u32) -> u32 {
            self.written = self.written.wrapping_add(1);
            let order = u32::from(part) << 20 | order;
            self.memory.write(ORDERS + 4 * u64::from(self.written), &order.to_le_bytes()).unwrap();
            self.device.write(ORDERS_WRITTEN, &[self.written, 0]);
            assert_eq!(self.get(ANSWERS_WRITTEN) as u8, self.written);
            self.memory.read_u32(ANSWERS + 8 * u64::from(self.written)).unwrap()
        }

        fn describe(&mut self, part: u8, question: u32) -> u32 {
            self.order(part, 0xF0000 | question)
        }

        /// Starts a stream over four buffers of 20 ms, each filled with its number.
        fn run(&mut self, stream: u64) {
            for index in 0..4 {
                let address = SOUND + index * PERIOD as u64;
                self.memory.write(address, &[index as u8 + 1; PERIOD]).unwrap();
                let entry = [address as u32, 0, PERIOD as u32, 1].map(u32::to_le_bytes).concat();
                self.memory.write(LIST + 16 * index, &entry).unwrap();
            }
            self.set(stream + STREAM_LIST_LOW, LIST as u32);
            self.set(stream + STREAM_LENGTH, 4 * PERIOD as u32);
            self.device.write(stream + STREAM_LAST, &[3, 0]);
            // 48 kHz, 16 bits, two channels.
            self.device.write(stream + STREAM_FORMAT, &0x0011u16.to_le_bytes());
            self.device.write(stream + STREAM_CONTROL, &[(STREAM_RUN | STREAM_TELL) as u8]);
            self.device.work();
        }
    }

    #[test]
    fn a_stream_goes_on_in_the_same_buffer_after_the_machine_was_saved() {
        let (before, after) = (FakeSpeaker::default(), FakeSpeaker::default());
        let mut guest = Guest::new(Some(&before));
        guest.order(CONVERTER_OUT, 0x7_0650);
        guest.run(OUT);
        // The silence in front is all the speaker needs. Then it wants one buffer and a half.
        lock(&before.0).waiting -= PERIOD * 3 / 2;
        guest.device.work();
        assert_eq!(guest.get(OUT + STREAM_POSITION), PERIOD as u32 * 3 / 2);
        let mut again = Guest::new(Some(&after));
        record::test::pass(&mut guest.device, &mut again.device);
        again.memory = guest.memory.clone();
        again.device.memory = guest.memory.clone();
        again.written = guest.written;
        assert_eq!(again.order(CONVERTER_OUT, 0xF_0600), 0x50);
        assert_eq!(again.get(OUT + STREAM_POSITION), PERIOD as u32 * 3 / 2);
        again.device.work();
        let silence = std::mem::take(&mut *lock(&after.0)).samples.len();
        assert_eq!(silence, 3 * PERIOD);
        lock(&after.0).waiting = 2 * PERIOD;
        again.device.work();
        assert_eq!(lock(&after.0).samples, [[2; PERIOD / 2], [3; PERIOD / 2]].concat());
        assert_eq!(again.get(OUT + STREAM_POSITION), PERIOD as u32 * 5 / 2);
    }

    #[test]
    fn linux_finds_a_way_from_each_converter_to_its_socket() {
        let mut guest = Guest::new(None);
        assert_eq!(guest.describe(ROOT, 0), NAME);
        assert_eq!((guest.describe(ROOT, 4), guest.describe(GROUP, 5)), (0x1_0001, 1));
        let parts = guest.describe(GROUP, 4);
        assert_eq!((parts >> 16, parts & 0xFF), (2, 4));
        let kinds: Vec<u32> = (2..6).map(|part| guest.describe(part, 9) >> 20).collect();
        assert_eq!(kinds, [0, 4, 1, 4]);
        // The socket for speakers is fed by the converter; the other converter is fed by its socket.
        assert_eq!((guest.describe(SOCKET_OUT, 0xE), guest.order(SOCKET_OUT, 0xF0200)), (1, CONVERTER_OUT.into()));
        assert_eq!((guest.describe(CONVERTER_IN, 0xE), guest.order(CONVERTER_IN, 0xF0200)), (1, SOCKET_IN.into()));
        // What is set can be read back.
        guest.order(CONVERTER_OUT, 0x20011);
        guest.order(CONVERTER_OUT, 0x70650);
        assert_eq!((guest.order(CONVERTER_OUT, 0xA0000), guest.order(CONVERTER_OUT, 0xF0600)), (0x11, 0x50));
        assert_eq!(guest.order(9, 0xF0000), 0, "there is no such part");
    }

    #[test]
    fn answers_come_with_an_interrupt() {
        let mut guest = Guest::new(None);
        guest.describe(ROOT, 0);
        assert_eq!(lock(&guest.interrupts.0).len(), 1);
        let message = lock(&guest.interrupts.0)[0];
        assert_eq!((message.vector, message.destination, message.level), (0x41, 1, false));
        assert_eq!(guest.get(INTERRUPTS), ANY | FROM_ANSWERS);
        guest.device.write(ANSWERS_STATUS, &[ANSWERS_TELL]);
        assert_eq!(guest.get(INTERRUPTS), 0);
    }

    #[test]
    fn it_plays_the_buffers_round_and_round_at_the_speakers_pace() {
        let speaker = FakeSpeaker::default();
        let mut guest = Guest::new(Some(&speaker));
        guest.run(OUT);
        let ahead = 3 * PERIOD;
        assert_eq!(lock(&speaker.0).open, Some(Format { rate: 48000, channels: 2 }));
        assert_eq!(lock(&speaker.0).samples, vec![0; ahead], "silence first, and nothing of the guest's");
        assert_eq!(guest.get(OUT + STREAM_POSITION), 0);

        // Half a buffer has been played.
        lock(&speaker.0).waiting = ahead - PERIOD / 2;
        guest.device.work();
        assert_eq!(lock(&speaker.0).samples[ahead..], [1; PERIOD / 2]);
        assert_eq!(guest.get(OUT + STREAM_POSITION), PERIOD as u32 / 2);
        assert_eq!(guest.memory.read_u32(POSITIONS + 8).unwrap(), PERIOD as u32 / 2);
        assert!(lock(&guest.interrupts.0).is_empty());

        // The rest of it, and of the next.
        lock(&speaker.0).waiting = ahead - PERIOD;
        guest.device.work();
        assert_eq!(lock(&speaker.0).samples[ahead + PERIOD..], [2; PERIOD / 2]);
        assert_eq!(lock(&guest.interrupts.0).len(), 1);
        assert_eq!(guest.get(INTERRUPTS), ANY | 1 << OUTPUT);
        guest.device.write(OUT + STREAM_STATUS, &[BUFFER_DONE]);
        assert_eq!(guest.get(INTERRUPTS), 0);

        // Past the end it goes on at the start.
        lock(&speaker.0).waiting = 0;
        guest.device.work();
        assert_eq!(guest.get(OUT + STREAM_POSITION), PERIOD as u32 / 2);
        assert_eq!(lock(&speaker.0).samples[ahead + 4 * PERIOD..], [1; PERIOD / 2]);

        guest.device.write(OUT + STREAM_CONTROL, &[0]);
        assert_eq!(lock(&speaker.0).open, None);
    }

    #[test]
    fn the_volume_changes_what_is_heard() {
        let mut codec = Codec::default();
        let sound = [1000i16, 1000].map(i16::to_le_bytes).concat();
        let heard = |codec: &Codec| {
            let mut samples = sound.clone();
            codec.set_volume(&mut samples, 2);
            [i16::from_le_bytes([samples[0], samples[1]]), i16::from_le_bytes([samples[2], samples[3]])]
        };
        assert_eq!(heard(&codec), [1000, 1000]);
        // Left 20 dB less, right silent.
        codec.order(u32::from(CONVERTER_OUT) << 20 | 0x3_A000 | u32::from(LOUDEST - 20));
        codec.order(u32::from(CONVERTER_OUT) << 20 | 0x3_9000 | u32::from(MUTE));
        assert_eq!(heard(&codec), [100, 0]);
        assert_eq!(codec.order(u32::from(CONVERTER_OUT) << 20 | 0xB_A000), u32::from(LOUDEST - 20));
    }

    #[test]
    fn the_microphone_hears_silence_at_the_right_pace() {
        let mut guest = Guest::new(None);
        guest.run(STREAMS);
        std::thread::sleep(Duration::from_millis(30));
        guest.device.work();
        let position = guest.get(STREAMS + STREAM_POSITION) as usize;
        assert!((3 * PERIOD / 2..4 * PERIOD).contains(&position), "{position}");
        assert_eq!(guest.memory.read_array(SOUND).unwrap(), [0; PERIOD]);
        assert_eq!(guest.get(INTERRUPTS), ANY | 1 << INPUT);
    }

    #[test]
    fn a_guest_with_nonsense_does_no_harm() {
        let mut guest = Guest::new(None);
        // Buffers with nothing in them, and then a list that is not in memory.
        guest.set(OUT + STREAM_LIST_LOW, LIST as u32);
        guest.device.write(OUT + STREAM_CONTROL, &[STREAM_RUN as u8]);
        guest.device.work();
        guest.device.write(OUT + STREAM_CONTROL, &[0]);
        guest.set(OUT + STREAM_LIST_HIGH, 0xFFFF_FFFF);
        guest.device.write(OUT + STREAM_CONTROL, &[STREAM_RUN as u8]);
        guest.device.work();
        assert!(!guest.device.streams[OUTPUT].runs());
        // Buffers and rings at the end of all addresses.
        guest.memory.write(LIST, &[&[0xFF; 8][..], &[0, 1, 0, 0, 1, 0, 0, 0]].concat()).unwrap();
        guest.set(OUT + STREAM_LIST_HIGH, 0);
        guest.device.write(OUT + STREAM_CONTROL, &[STREAM_RUN as u8]);
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(5));
            guest.device.work();
        }
        for register in [ORDERS_LOW, ORDERS_HIGH, ANSWERS_LOW, ANSWERS_HIGH, POSITIONS_LOW, POSITIONS_HIGH] {
            guest.set(register, 0xFFFF_FFFF);
        }
        guest.device.write(ORDERS_WRITTEN, &[99, 0]);
        guest.device.work();
        // The reset forgets all of it.
        guest.set(CONTROL, 0);
        guest.set(ORDERS_LOW, 5 << 10);
        assert_eq!((guest.get(CONTROL), guest.get(ORDERS_LOW), guest.get(ORDERS_HIGH)), (0, 0, 0));
        guest.device.read(END - 2, &mut [0; 8]);
    }
}
