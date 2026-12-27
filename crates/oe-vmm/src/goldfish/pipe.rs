//! Named channels from programs in the guest to [services](crate::services) on our side: Google's "goldfish
//! pipe".
//!
//! A program opens the device, writes the name of a service, and then talks to it. Every open channel has a
//! page of memory for its current command. The guest fills in the page and writes the channel's number to a
//! register. When that write is over, so is the command.
//!
//! When there is nothing to read yet, or no room to write, the guest asks to be told. We then put the channel on
//! a list and raise the interrupt, and the guest fetches the list.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use crate::bus::{self, Device};
use crate::memory::{GuestMemory, OutOfRange};
use crate::record::{Kept, Record};
use crate::services::{Directory, Reception, Service};

pub const SIZE: u64 = 0x2000;

// The registers.
const COMMAND: u64 = 0;
const LIST_HIGH: u64 = 4;
const LIST_LOW: u64 = 8;
const LIST_ROOM: u64 = 12;
const OPENING_HIGH: u64 = 20;
const OPENING_LOW: u64 = 24;
const VERSION: u64 = 36;
const LISTED: u64 = 48;

/// The version of the device that the guest's driver knows.
const OUR_VERSION: u32 = 2;

mod command {
    pub const OPEN: u32 = 1;
    pub const CLOSE: u32 = 2;
    pub const POLL: u32 = 3;
    pub const WRITE: u32 = 4;
    pub const WAKE_ON_WRITE: u32 = 5;
    pub const READ: u32 = 6;
    pub const WAKE_ON_READ: u32 = 7;
}

// Where things lie on a channel's page, after the command. The addresses of the buffers come last, and their
// sizes after those.
const RESULT: u64 = 8;
const BUFFERS: u64 = 16;
const MOVED: u64 = 20;
const ADDRESSES: u64 = 24;

// Results that are not a number of bytes.
const INVALID: i32 = -1;
const NOT_YET: i32 = -2;
const FAILED: i32 = -4;

// The answer to "is there something to read, may I write, has it hung up?"
const CAN_READ: i32 = 1;
const CAN_WRITE: i32 = 2;
const HUNG_UP: i32 = 4;

// Why a channel is on the list.
const BECAUSE_HUNG_UP: u32 = 1;
const BECAUSE_READ: u32 = 2;
const BECAUSE_WRITE: u32 = 4;

/// How much is moved with one command. The guest sends the rest with the next.
const PIECE: usize = 1 << 16;
/// How much a service may have said that the guest has not read. Past this, nobody is reading.
const UNREAD_MOST: usize = 1 << 18;
/// The most buffers the guest's driver puts into one command.
const BUFFERS_MOST: u32 = 336;
/// How many channels there can be, far more than Android opens.
const CHANNELS_MOST: usize = 4096;

struct Channel {
    page: u64,
    /// How many buffers the page has room for.
    buffers: u32,
    /// None when it has hung up.
    service: Option<Reception>,
    /// What the service has said and the guest has not read yet.
    unread: VecDeque<u8>,
    /// The guest wants to know when there is something to read.
    reader_waits: bool,
    /// And this one, when there is room to write.
    writer_waits: bool,
}

impl Channel {
    /// Channel `id`, newly opened, with its page and the number of buffers that has room for.
    fn open(id: u32, page: u64, buffers: u32, services: &Directory, wakes: &Sender<u32>) -> Self {
        let mut service = Reception::new(services.clone());
        let wakes = wakes.clone();
        service.attach(Arc::new(move || {
            let _ = wakes.send(id);
        }));
        Self { page, buffers, service: Some(service), unread: VecDeque::new(), reader_waits: false, writer_waits: false }
    }

    /// The buffers of the current command: their addresses and sizes, [`PIECE`] bytes in all at most.
    fn buffers(&self, memory: &GuestMemory) -> Result<Vec<(u64, usize)>, OutOfRange> {
        let mut buffers = Vec::new();
        let mut room = PIECE;
        for index in 0..u64::from(memory.read_u32(self.page + BUFFERS)?.min(self.buffers)) {
            let address = memory.read_u64(self.page + ADDRESSES + 8 * index)?;
            let size = memory.read_u32(self.page + ADDRESSES + 8 * u64::from(self.buffers) + 4 * index)? as usize;
            buffers.push((address, size.min(room)));
            room -= size.min(room);
            if room == 0 {
                break;
            }
        }
        Ok(buffers)
    }

    /// The guest writes.
    fn hear(&mut self, memory: &GuestMemory) -> Result<i32, OutOfRange> {
        if !self.has_room() {
            return Ok(NOT_YET);
        }
        let mut data = Vec::new();
        for (address, size) in self.buffers(memory)? {
            let start = data.len();
            data.resize(start + size, 0);
            memory.read(address, &mut data[start..])?;
        }
        let Some(service) = &mut self.service else { return Ok(FAILED) };
        let mut answer = Vec::new();
        let goes_on = service.hear(&data, &mut answer);
        // A long text that the service says by itself is no fault of the guest's.
        let unread_fits = answer.is_empty() || self.unread.len() + answer.len() <= UNREAD_MOST;
        self.unread.extend(answer);
        if !unread_fits {
            // Thrown away, not just emptied, so that the room it took is free again.
            self.unread = VecDeque::new();
            self.service = None;
        }
        if !goes_on {
            self.service = None;
        }
        Ok(data.len() as i32)
    }

    fn has_room(&self) -> bool {
        self.service.as_ref().is_none_or(Service::has_room)
    }

    /// Asks the service whether it has anything to say by itself, once the guest has read all it said before.
    fn ask(&mut self) {
        if self.unread.is_empty()
            && let Some(service) = &mut self.service
        {
            let mut message = Vec::new();
            if !service.say(&mut message) {
                self.service = None;
            }
            self.unread = message.into();
        }
    }

    /// The guest reads.
    fn say(&mut self, memory: &GuestMemory) -> Result<i32, OutOfRange> {
        self.ask();
        if self.unread.is_empty() {
            // Nothing more ever comes from a service that has hung up: that is the end.
            return Ok(if self.service.is_some() { NOT_YET } else { 0 });
        }
        let mut moved = 0;
        for (address, size) in self.buffers(memory)? {
            let part = size.min(self.unread.len());
            memory.write(address, &self.unread.make_contiguous()[..part])?;
            self.unread.drain(..part);
            moved += part;
        }
        Ok(moved as i32)
    }
}

pub struct Pipe {
    memory: GuestMemory,
    services: Directory,
    line: Box<dyn Fn(bool) + Send>,
    channels: HashMap<u32, Channel>,
    /// The channels the guest should look at, and why.
    listed: VecDeque<(u32, u32)>,
    /// Where the guest fetches that list, and for how many it has room.
    list: u64,
    list_room: u32,
    /// Where it says which page a new channel has.
    opening: u64,
    /// Takes the numbers of channels whose services have something to say, or room again.
    wakes: Sender<u32>,
}

impl Pipe {
    /// `line` is the device's interrupt.
    fn new(memory: GuestMemory, services: Directory, line: Box<dyn Fn(bool) + Send>) -> (Self, Receiver<u32>) {
        let (channels, listed, (wakes, woken)) = (HashMap::new(), VecDeque::new(), channel());
        (Self { memory, services, line, channels, listed, list: 0, list_room: 0, opening: 0, wakes }, woken)
    }

    /// Makes the device, with a thread that hears its services.
    pub fn start(memory: GuestMemory, services: Directory, line: Box<dyn Fn(bool) + Send>) -> std::io::Result<Arc<Mutex<Self>>> {
        let (pipe, woken) = Self::new(memory, services, line);
        let pipe = Arc::new(Mutex::new(pipe));
        let weak = Arc::downgrade(&pipe);
        std::thread::Builder::new().name("pipe".to_string()).spawn(move || {
            while let Ok(id) = woken.recv()
                && let Some(pipe) = weak.upgrade()
            {
                bus::lock(&*pipe).woken(id);
            }
        })?;
        Ok(pipe)
    }

    /// The service of a channel has something to say, or room again.
    fn woken(&mut self, id: u32) {
        // The channel may be gone, or be another one by now, which does no harm.
        if let Some(channel) = self.channels.get_mut(&id) {
            channel.ask();
            self.tell(id);
        }
    }

    /// Puts a channel on the list if the guest waits for something that is now so.
    fn tell(&mut self, id: u32) {
        let Some(channel) = self.channels.get_mut(&id) else { return };
        let closed = channel.service.is_none();
        let reads = channel.reader_waits && (closed || !channel.unread.is_empty());
        let writes = channel.writer_waits && (closed || channel.has_room());
        let mut because = 0;
        if reads {
            channel.reader_waits = false;
            because |= if channel.unread.is_empty() { 0 } else { BECAUSE_READ };
        }
        if writes {
            channel.writer_waits = false;
            because |= BECAUSE_WRITE;
        }
        if reads || writes {
            self.put_on_list(id, because | if closed { BECAUSE_HUNG_UP } else { 0 });
        }
    }

    /// Does the command on the page of channel `id`.
    fn command(&mut self, id: u32) -> Result<(), OutOfRange> {
        let Some(channel) = self.channels.get_mut(&id) else { return self.open(id) };
        let (memory, page) = (&self.memory, channel.page);
        let result = match memory.read_u32(page)? {
            command::CLOSE => {
                self.channels.remove(&id);
                self.listed.retain(|(listed, _)| *listed != id);
                0
            }
            command::POLL => {
                channel.ask();
                let (readable, open, room) = (!channel.unread.is_empty(), channel.service.is_some(), channel.has_room());
                (channel.reader_waits, channel.writer_waits) = (!readable, !room);
                [(readable, CAN_READ), (open && room, CAN_WRITE), (!open, HUNG_UP)].iter().filter(|(is, _)| *is).map(|(_, bit)| bit).sum()
            }
            order @ (command::WRITE | command::READ) => {
                let result = if order == command::WRITE { channel.hear(memory) } else { channel.say(memory) };
                // An address outside memory is the guest's mistake, and so is an error it can see.
                let result = result.unwrap_or(FAILED);
                memory.write(page + MOVED, &result.max(0).to_le_bytes())?;
                result
            }
            command::WAKE_ON_WRITE => {
                channel.writer_waits = true;
                0
            }
            command::WAKE_ON_READ => {
                channel.reader_waits = true;
                0
            }
            _ => INVALID,
        };
        self.memory.write(page + RESULT, &result.to_le_bytes())?;
        self.tell(id);
        Ok(())
    }

    fn open(&mut self, id: u32) -> Result<(), OutOfRange> {
        let (page, buffers) = (self.memory.read_u64(self.opening)?, self.memory.read_u32(self.opening + 8)?);
        if self.memory.read_u32(page)? == command::OPEN {
            // The number of buffers says where their sizes lie on the page, so it cannot be cut down.
            if buffers > BUFFERS_MOST || self.channels.len() >= CHANNELS_MOST {
                return self.memory.write(page + RESULT, &INVALID.to_le_bytes());
            }
            self.channels.insert(id, Channel::open(id, page, buffers, &self.services, &self.wakes));
            self.memory.write(page + RESULT, &0i32.to_le_bytes())?;
        }
        Ok(())
    }

    fn put_on_list(&mut self, id: u32, because: u32) {
        match self.listed.iter_mut().find(|(listed, _)| *listed == id) {
            Some((_, reasons)) => *reasons |= because,
            None => self.listed.push_back((id, because)),
        }
        (self.line)(true);
    }

    /// Hands the list to the guest, as far as it has room. Returns how many channels that were.
    fn fetch_list(&mut self) -> u32 {
        let mut count = 0;
        while count < self.list_room
            && let Some((id, because)) = self.listed.pop_front()
        {
            let entry = [id, because].map(u32::to_le_bytes).concat();
            if self.memory.write(self.list + 8 * u64::from(count), &entry).is_err() {
                break;
            }
            count += 1;
        }
        if self.listed.is_empty() {
            (self.line)(false);
        }
        count
    }
}

impl Kept for Pipe {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.listed, &mut self.list, &mut self.list_room, &mut self.opening]);
        let mut ids: Vec<u32> = self.channels.keys().copied().collect();
        ids.keep(record);
        for id in ids {
            let new = || Channel::open(id, 0, 0, &self.services, &self.wakes);
            let channel = self.channels.entry(id).or_insert_with(new);
            record.keep([&mut channel.page, &mut channel.buffers, &mut channel.unread]);
            record.keep([&mut channel.reader_waits, &mut channel.writer_waits]);
            let mut is_open = channel.service.is_some();
            is_open.keep(record);
            channel.service.take_if(|_| !is_open);
            if let Some(service) = &mut channel.service {
                service.keep(record);
            }
        }
    }
}

impl Device for Pipe {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            VERSION => OUR_VERSION,
            LISTED => self.fetch_list(),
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
            COMMAND => {
                if let Err(problem) = self.command(value) {
                    trace!("a command on channel {value}: {problem}");
                }
            }
            LIST_HIGH | LIST_LOW => half(&mut self.list, offset == LIST_HIGH),
            LIST_ROOM => self.list_room = value,
            OPENING_HIGH | OPENING_LOW => half(&mut self.opening, offset == OPENING_HIGH),
            // The driver starts, and knows of no channels.
            VERSION => {
                self.channels.clear();
                self.listed.clear();
                (self.line)(false);
            }
            _ => {}
        }
    }

    /// The interrupt may have come just after the wires were written down. And a service that did not come back as it
    /// was has something to say.
    fn resume(&mut self) {
        if !self.listed.is_empty() {
            (self.line)(true);
        }
        for id in self.channels.keys() {
            let _ = self.wakes.send(*id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::record::test;

    /// Repeats what it hears, and hangs up at "bye".
    struct Echo;

    impl Kept for Echo {
        fn keep(&mut self, _: &mut Record) {}
    }

    impl Service for Echo {
        fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
            answer.extend(data);
            data != b"bye"
        }
    }

    const PAGE: u64 = 0x1000;
    const LIST: u64 = 0x8000;
    const OPENING: u64 = 0x9000;
    const DATA: u64 = 0x1_0000;
    const MOST: u32 = BUFFERS_MOST;

    /// The device as the guest's driver uses it.
    struct Driver {
        device: Pipe,
        memory: GuestMemory,
        up: Arc<AtomicBool>,
        woken: Receiver<u32>,
    }

    impl Driver {
        fn new() -> Self {
            let (memory, up) = (GuestMemory::new(1 << 20).unwrap(), Arc::new(AtomicBool::new(false)));
            let services: Directory = Arc::new(|name| (name == "echo").then(|| Box::new(Echo) as Box<dyn Service>));
            let line = up.clone();
            let (mut device, woken) = Pipe::new(memory.clone(), services, Box::new(move |on| line.store(on, Ordering::Relaxed)));
            for (register, value) in [(VERSION, 4), (LIST_HIGH, 0), (LIST_LOW, LIST as u32), (LIST_ROOM, 64), (OPENING_LOW, OPENING as u32)] {
                device.write(register, &value.to_le_bytes());
            }
            let mut version = [0; 4];
            device.read(VERSION, &mut version);
            assert_eq!(u32::from_le_bytes(version), OUR_VERSION);
            Self { device, memory, up, woken }
        }

        fn command(&mut self, id: u32, command: u32) -> i32 {
            let page = PAGE + u64::from(id) * 0x1000;
            self.memory.write(page, &[command, id, INVALID as u32].map(u32::to_le_bytes).concat()).unwrap();
            self.device.write(COMMAND, &id.to_le_bytes());
            self.memory.read_u32(page + RESULT).unwrap() as i32
        }

        fn open(&mut self, id: u32) -> i32 {
            self.memory.write(OPENING, &(PAGE + u64::from(id) * 0x1000).to_le_bytes()).unwrap();
            self.memory.write(OPENING + 8, &MOST.to_le_bytes()).unwrap();
            self.command(id, command::OPEN)
        }

        /// Moves data in buffers of `size` bytes, with gaps between them.
        fn transfer(&mut self, id: u32, command: u32, size: usize, count: usize) -> i32 {
            let page = PAGE + u64::from(id) * 0x1000;
            self.memory.write(page + BUFFERS, &(count as u32).to_le_bytes()).unwrap();
            for index in 0..count as u64 {
                self.memory.write(page + ADDRESSES + 8 * index, &(DATA + index * 0x100).to_le_bytes()).unwrap();
                let sizes = page + ADDRESSES + 8 * u64::from(MOST);
                self.memory.write(sizes + 4 * index, &(size as u32).to_le_bytes()).unwrap();
            }
            let result = self.command(id, command);
            assert_eq!(self.memory.read_u32(page + MOVED).unwrap() as i32, result.max(0));
            result
        }

        fn write(&mut self, id: u32, data: &[u8]) -> i32 {
            for (index, part) in data.chunks(7).enumerate() {
                self.memory.write(DATA + index as u64 * 0x100, part).unwrap();
            }
            // The last buffer is as long as the others, unless there is only one.
            if data.len() <= 7 { self.transfer(id, command::WRITE, data.len(), 1) } else { self.transfer(id, command::WRITE, 7, data.len() / 7) }
        }

        fn list(&mut self) -> Vec<(u32, u32)> {
            let mut count = [0; 4];
            self.device.read(LISTED, &mut count);
            let entry = |index: u64| (self.memory.read_u32(LIST + 8 * index).unwrap(), self.memory.read_u32(LIST + 8 * index + 4).unwrap());
            (0..u64::from(u32::from_le_bytes(count))).map(entry).collect()
        }
    }

    #[test]
    fn a_conversation() {
        let mut driver = Driver::new();
        assert_eq!(driver.open(3), 0);
        // The name comes in pieces of any size.
        assert_eq!((driver.write(3, b"pipe:"), driver.write(3, b"echo\0hi")), (5, 7));
        assert_eq!(driver.command(3, command::POLL), CAN_READ | CAN_WRITE);
        assert_eq!(driver.transfer(3, command::READ, 1, 5), 2);
        assert_eq!(driver.memory.read_array(DATA).unwrap(), *b"h");
        assert_eq!(driver.memory.read_array(DATA + 0x100).unwrap(), *b"i");
        assert_eq!(driver.transfer(3, command::READ, 7, 1), NOT_YET);

        // Now it wants to be told.
        assert_eq!(driver.command(3, command::WAKE_ON_READ), 0);
        assert!(!driver.up.load(Ordering::Relaxed));
        assert_eq!(driver.write(3, b"fourteen bytes"), 14);
        assert!(driver.up.load(Ordering::Relaxed));
        assert_eq!(driver.list(), [(3, BECAUSE_READ)]);
        assert!(!driver.up.load(Ordering::Relaxed));
        assert_eq!(driver.transfer(3, command::READ, 100, 1), 14);
        assert_eq!(driver.memory.read_array(DATA).unwrap(), *b"fourteen bytes");
        assert_eq!(driver.command(3, command::WAKE_ON_WRITE), 0);
        assert_eq!(driver.list(), [(3, BECAUSE_WRITE)], "there is always room to write");

        // The service hangs up. What it said before can still be read.
        assert_eq!(driver.command(3, command::POLL), CAN_WRITE);
        assert_eq!(driver.write(3, b"bye"), 3);
        assert_eq!(driver.list(), [(3, BECAUSE_READ | BECAUSE_HUNG_UP)]);
        assert_eq!(driver.write(3, b"hello?"), FAILED);
        assert_eq!(driver.transfer(3, command::READ, 7, 1), 3);
        assert_eq!(driver.transfer(3, command::READ, 7, 1), 0, "the end");
        assert_eq!(driver.command(3, command::POLL), HUNG_UP);
        assert_eq!(driver.command(3, command::CLOSE), 0);
        assert!(driver.device.channels.is_empty());
        assert_eq!(driver.command(3, command::WRITE), INVALID, "nobody touched the page");
    }

    #[test]
    fn a_guest_cannot_open_channels_without_end_or_ask_for_more_buffers() {
        let mut driver = Driver::new();
        driver.memory.write(OPENING, &PAGE.to_le_bytes()).unwrap();
        driver.memory.write(OPENING + 8, &(BUFFERS_MOST + 1).to_le_bytes()).unwrap();
        driver.memory.write(PAGE, &[command::OPEN, 0, 0].map(u32::to_le_bytes).concat()).unwrap();
        driver.device.write(COMMAND, &0u32.to_le_bytes());
        assert_eq!(driver.memory.read_u32(PAGE + RESULT).unwrap() as i32, INVALID);
        assert!(driver.device.channels.is_empty());

        // All of them on the same page, which only we would notice.
        driver.memory.write(OPENING + 8, &BUFFERS_MOST.to_le_bytes()).unwrap();
        for id in 0..CHANNELS_MOST as u32 {
            driver.device.write(COMMAND, &id.to_le_bytes());
            driver.memory.write(PAGE, &command::OPEN.to_le_bytes()).unwrap();
        }
        assert_eq!(driver.device.channels.len(), CHANNELS_MOST);
        driver.device.write(COMMAND, &(CHANNELS_MOST as u32).to_le_bytes());
        assert_eq!(driver.memory.read_u32(PAGE + RESULT).unwrap() as i32, INVALID);
        assert_eq!(driver.device.channels.len(), CHANNELS_MOST);
    }

    #[test]
    fn a_guest_that_talks_nonsense() {
        let mut driver = Driver::new();
        assert_eq!((driver.open(0), driver.open(1)), (0, 0));
        assert_eq!(driver.write(0, b"pipe:x\0"), 7);
        assert_eq!(driver.command(0, command::POLL), HUNG_UP, "no such service");
        assert_eq!(driver.command(1, 99), INVALID);
        assert_eq!(driver.write(1, b"echo\0"), 5, "older drivers leave out the first word");
        // A buffer outside memory, and more buffers than there can be.
        let page = PAGE + 0x1000;
        driver.memory.write(page + BUFFERS, &u32::MAX.to_le_bytes()).unwrap();
        driver.memory.write(page + ADDRESSES, &u64::MAX.to_le_bytes()).unwrap();
        assert_eq!(driver.command(1, command::WRITE), FAILED);
        // No more than a piece at a time.
        driver.memory.write(page + ADDRESSES, &DATA.to_le_bytes()).unwrap();
        driver.memory.write(page + ADDRESSES + 8 * u64::from(MOST), &u32::MAX.to_le_bytes()).unwrap();
        assert_eq!(driver.command(1, command::WRITE), PIECE as i32);
        // Nobody reads the answers: after a while it is cut off.
        for _ in 0..UNREAD_MOST / PIECE {
            driver.command(1, command::WRITE);
        }
        assert_eq!(driver.command(1, command::WRITE), FAILED);
        assert_eq!(driver.device.channels[&1].unread.capacity(), 0, "what it did not read is gone");
        // The page of a new channel lies nowhere.
        driver.memory.write(OPENING, &u64::MAX.to_le_bytes()).unwrap();
        driver.device.write(COMMAND, &7u32.to_le_bytes());
        assert!(!driver.device.channels.contains_key(&7));
    }

    /// Says what others give it, and has room only when they say so.
    struct Door {
        words: std::sync::mpsc::Receiver<&'static [u8]>,
        open: Arc<AtomicBool>,
        wake: Arc<Mutex<Option<crate::services::Wake>>>,
    }

    impl Kept for Door {
        fn keep(&mut self, _: &mut Record) {}
    }

    impl Service for Door {
        fn hear(&mut self, _: &[u8], _: &mut Vec<u8>) -> bool {
            true
        }

        fn attach(&mut self, wake: crate::services::Wake) {
            *self.wake.lock().unwrap() = Some(wake);
        }

        fn say(&mut self, message: &mut Vec<u8>) -> bool {
            match self.words.try_recv() {
                Ok(word) => message.extend(word),
                Err(problem) => return problem == std::sync::mpsc::TryRecvError::Empty,
            }
            true
        }

        fn has_room(&self) -> bool {
            self.open.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn channels_go_on_after_the_machine_was_saved() {
        let (mut before, mut after) = (Driver::new(), Driver::new());
        for id in [3, 4, 5] {
            before.open(id);
        }
        assert_eq!(before.write(3, b"echo\0hello!!!!"), 14);
        assert_eq!((before.write(4, b"ec"), before.command(4, command::WAKE_ON_READ)), (2, 0));
        assert_eq!((before.write(5, b"echo\0"), before.write(5, b"bye")), (5, 3));
        test::pass(&mut before.device, &mut after.device);
        after.device.resume();
        let mut woken: Vec<u32> = after.woken.try_iter().collect();
        woken.sort();
        assert_eq!(woken, [3, 4, 5]);
        assert_eq!(after.transfer(3, command::READ, 7, 2), 9);
        assert_eq!(after.memory.read_array(DATA), Ok(*b"hello!!"));
        // The rest of the name, and then the guest hears what it waits for.
        assert_eq!((after.write(4, b"ho\0now"), after.list()), (6, vec![(4, BECAUSE_READ)]));
        assert_eq!((after.write(5, b"more"), after.transfer(5, command::READ, 7, 1)), (FAILED, 3));
    }

    #[test]
    fn a_service_speaks_unasked_and_makes_the_guest_wait() {
        let (say, words) = channel::<&'static [u8]>();
        let (open, wake) = (Arc::new(AtomicBool::new(true)), Arc::new(Mutex::new(None)));
        let door = Mutex::new(Some(Door { words, open: open.clone(), wake: wake.clone() }));
        let mut driver = Driver::new();
        driver.device.services = Arc::new(move |_| door.lock().unwrap().take().map(|door| Box::new(door) as Box<dyn Service>));
        driver.open(3);
        assert_eq!(driver.write(3, b"door!!\0"), 7);
        let ring = || wake.lock().unwrap().as_ref().unwrap()();
        assert_eq!(driver.transfer(3, command::READ, 7, 1), NOT_YET);
        assert_eq!(driver.command(3, command::WAKE_ON_READ), 0);
        assert_eq!(driver.list(), []);
        say.send(b"news").unwrap();
        ring();
        let id = driver.woken.try_recv().unwrap();
        driver.device.woken(id);
        assert!(driver.up.load(Ordering::Relaxed));
        assert_eq!(driver.list(), [(3, BECAUSE_READ)]);
        assert_eq!(driver.transfer(3, command::READ, 7, 1), 4);

        // No room: the guest is told to wait, and then that it may go on.
        open.store(false, Ordering::Relaxed);
        assert_eq!((driver.write(3, b"more"), driver.command(3, command::POLL)), (NOT_YET, 0));
        assert_eq!(driver.command(3, command::WAKE_ON_WRITE), 0);
        assert_eq!(driver.list(), []);
        open.store(true, Ordering::Relaxed);
        driver.device.woken(3);
        assert_eq!(driver.list(), [(3, BECAUSE_WRITE)]);
        assert_eq!(driver.write(3, b"more"), 4);

        // The service hangs up while the guest waits for its next word.
        assert_eq!(driver.command(3, command::WAKE_ON_READ), 0);
        drop(say);
        driver.device.woken(3);
        assert_eq!(driver.list(), [(3, BECAUSE_HUNG_UP)]);
        assert_eq!(driver.transfer(3, command::READ, 7, 1), 0);
        driver.device.woken(9);
    }
}
