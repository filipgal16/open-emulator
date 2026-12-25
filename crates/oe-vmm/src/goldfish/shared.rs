//! Memory that the guest and this program both see: Google's "address space" device.
//!
//! The device has a large range of the guest's addresses, the [`Area`], with nothing behind them at first.
//! A program in the guest opens the device and says what for:
//!
//! - **Drawing.** It gets a [`Channel`], whose memory appears in the area. From then on the program writes its
//!   commands there, and touches a register only when the renderer has fallen asleep.
//! - **Memory** for pictures that Android draws without the graphics card. The program takes a block of the
//!   area and we put memory behind it. Later it tells the renderer the block's address.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::bus::{Device, lock};
use crate::goldfish::{CHANNEL_SIZE, Channel, RINGS_SIZE, Renderer};
use crate::memory::{GuestMemory, PAGE, Pages};
use crate::pci::{Config, Function, Identity};
use crate::record::{Kept, Record};

/// How much of the guest's addresses the registers and the area take.
pub const REGISTERS_SIZE: u32 = 0x1000;
pub const AREA_SIZE: u64 = 16 << 30;

/// How much memory may be behind the area: 1 GB if there are as many channels as there can be, and the rest for
/// Android's own drawing. A buffer for a phone's screen is about 10 MB.
const MEMORY_MOST: u64 = 3 << 30;

// The guest may not make us keep count of more than this, far more than Android ever asks for.
const BLOCKS_MOST: usize = 16384;
const USERS_MOST: usize = 4096;
/// Each of these has a channel, with memory and a thread of the renderer's.
const DRAWING_MOST: usize = 1024;

/// Makes memory of this process appear in the guest while it runs, and disappear again.
pub trait Stage: Send + Sync {
    /// Shows `size` bytes at `host` to the guest, at `address`. False if that cannot be done.
    ///
    /// # Safety
    /// The memory has to stay valid until it is [hidden](Stage::hide).
    unsafe fn show(&self, host: *mut u8, address: u64, size: u64) -> bool;
    fn hide(&self, address: u64, size: u64);
}

/// The range of addresses in which shared memory appears.
///
/// The renderer's threads look for pixels here. So its lock is only ever held for a moment, and never while
/// the renderer is called, which may be waiting for one of those threads.
pub struct Area {
    start: u64,
    stage: Arc<dyn Stage>,
    blocks: Mutex<Blocks>,
    /// What the renderer sees when it asks for pixels that are gone: the program that sent them may have
    /// ended since, which is no reason to stop. So it is real memory, more than a screen's picture needs. A
    /// renderer that runs past its end, or past the end of a block, meets [`Pages`]' empty addresses.
    nothing: Pages,
}

#[derive(Default)]
struct Blocks {
    /// By how far they are from the start of the area.
    taken: BTreeMap<u64, Block>,
    /// How much memory is behind all of them.
    memory: u64,
    /// What the renderer is reading right now, by the address it asked for.
    lent: HashMap<u64, Vec<Arc<Pages>>>,
}

#[derive(Default)]
struct Block {
    size: u64,
    /// The memory that the guest sees here.
    pages: Option<Arc<Pages>>,
}

impl Kept for Block {
    fn keep(&mut self, record: &mut Record) {
        self.size.keep(record);
        record.pages(&mut self.pages, self.size);
    }
}

impl Area {
    pub fn new(start: u64, stage: Arc<dyn Stage>) -> Self {
        let nothing = Pages::new(256 << 20).expect("room for an empty picture");
        Self { start, stage, blocks: Mutex::default(), nothing }
    }

    /// Takes the first gap that is large enough. Returns how far it is from the start, and its size in whole
    /// pages.
    fn take(&self, size: u64) -> Option<(u64, u64)> {
        let size = size.checked_next_multiple_of(PAGE).filter(|size| (PAGE..=AREA_SIZE).contains(size))?;
        let mut blocks = lock(&self.blocks);
        if blocks.taken.len() >= BLOCKS_MOST {
            return None;
        }
        let mut offset = 0;
        for (start, block) in &blocks.taken {
            if start - offset >= size {
                break;
            }
            offset = start + block.size;
        }
        if AREA_SIZE - offset < size {
            return None;
        }
        blocks.taken.insert(offset, Block { size, pages: None });
        Some((offset, size))
    }

    /// Gives a block back, and hides what is behind it.
    fn free(&self, offset: u64) -> bool {
        let emptied = self.empty(offset);
        lock(&self.blocks).taken.remove(&offset);
        emptied
    }

    /// Puts new memory behind a block, all zeros.
    fn fill(&self, offset: u64) -> Option<Arc<Pages>> {
        let mut blocks = lock(&self.blocks);
        let used = blocks.memory;
        let block = blocks.taken.get_mut(&offset)?;
        if block.pages.is_some() || block.size > MEMORY_MOST - used {
            return None;
        }
        let pages = Arc::new(Pages::new(block.size)?);
        // SAFETY: the block keeps the pages until `empty`, which hides them first.
        if !unsafe { self.stage.show(pages.start(), self.start + offset, block.size) } {
            return None;
        }
        block.pages = Some(pages.clone());
        blocks.memory = used + pages.size();
        Some(pages)
    }

    /// Takes away what is behind a block. False if there is no such block.
    fn empty(&self, offset: u64) -> bool {
        let mut blocks = lock(&self.blocks);
        let Some(block) = blocks.taken.get_mut(&offset) else { return false };
        if let Some(pages) = block.pages.take() {
            self.stage.hide(self.start + offset, pages.size());
            blocks.memory -= pages.size();
        }
        true
    }

    /// The memory behind a block.
    fn pages(&self, offset: u64) -> Option<Arc<Pages>> {
        lock(&self.blocks).taken.get(&offset)?.pages.clone()
    }

    /// Keeps all blocks, and what is in them.
    fn keep(&self, record: &mut Record) {
        let mut blocks = lock(&self.blocks);
        blocks.taken.keep(record);
        if !record.is_read() {
            return;
        }
        let mut memory = 0;
        for (offset, block) in &blocks.taken {
            let Some(pages) = &block.pages else { continue };
            // SAFETY: as in `fill`.
            if !unsafe { self.stage.show(pages.start(), self.start + offset, block.size) } {
                record.short();
            }
            memory += block.size;
        }
        blocks.memory = memory;
    }

    /// See [`Guest::borrow`](crate::goldfish::Guest::borrow).
    pub fn borrow(&self, address: u64) -> *mut u8 {
        let mut blocks = lock(&self.blocks);
        let found = address.checked_sub(self.start).and_then(|offset| {
            let (start, block) = blocks.taken.range(..=offset).next_back()?;
            let into = offset - start;
            block.pages.clone().filter(|_| into < block.size).map(|pages| (pages, into))
        });
        let Some((pages, into)) = found else { return self.nothing.start() };
        // SAFETY: just checked to lie within the pages.
        let pixels = unsafe { pages.start().add(into as usize) };
        blocks.lent.entry(address).or_default().push(pages);
        pixels
    }

    /// See [`Guest::give_back`](crate::goldfish::Guest::give_back).
    pub fn give_back(&self, address: u64) {
        let mut blocks = lock(&self.blocks);
        if let Some(lent) = blocks.lent.get_mut(&address) {
            lent.pop();
            if lent.is_empty() {
                blocks.lent.remove(&address);
            }
        }
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        let blocks: Vec<u64> = lock(&self.blocks).taken.keys().copied().collect();
        for offset in blocks {
            self.free(offset);
        }
    }
}

// The registers, by their place among them. Sizes and addresses take two each, the low half first.
const COMMAND: usize = 0;
const STATUS: usize = 1;
const BLOCK_SIZE: usize = 3;
const BLOCK_OFFSET: usize = 5;
const PING: usize = 7;
const PAGE_ADDRESS: usize = 8;
const HANDLE: usize = 10;
const REGISTERS: usize = 14;

/// What the guest writes to the first register.
mod command {
    pub const TAKE_BLOCK: u32 = 1;
    pub const FREE_BLOCK: u32 = 2;
    pub const OPEN: u32 = 3;
    pub const CLOSE: u32 = 4;
    pub const TELL_PAGE: u32 = 5;
}

// Linux's numbers for "no memory" and "that makes no sense".
const NO_MEMORY: u32 = 12;
const INVALID: u32 = 22;

/// What a program may want the device for: the first thing it says.
mod purpose {
    pub const DRAWING: u64 = 0;
    pub const MEMORY: u64 = 5;
}

/// What a program that draws may ask.
mod drawing {
    pub const WHERE_IS_RING: u64 = 0;
    pub const WHERE_IS_BUFFER: u64 = 1;
    pub const VERSION: u64 = 2;
    pub const WAKE: u64 = 3;
}

const DRAWING_VERSION: u64 = 1;

/// What a program that takes memory may ask.
const FILL: u64 = 1;
const EMPTY: u64 = 2;

const DONE: u64 = 0;
const REFUSED: u64 = u64::MAX;

/// A program that has opened the device.
struct User {
    /// The page on which it leaves messages for us.
    page: u64,
    purpose: Purpose,
}

enum Purpose {
    Unknown,
    /// With the channel, and where its memory appears.
    Drawing(Option<(Arc<dyn Channel>, u64)>),
    Memory,
}

pub struct SharedMemory {
    config: Config,
    memory: GuestMemory,
    area: Arc<Area>,
    renderer: Arc<dyn Renderer>,
    registers: [u32; REGISTERS],
    users: HashMap<u32, User>,
    last_handle: u32,
}

impl SharedMemory {
    /// The device with its registers at `address`.
    pub fn new(address: u32, memory: GuestMemory, area: Arc<Area>, renderer: Arc<dyn Renderer>) -> Self {
        let mut config =
            Config::new(Identity { vendor: 0x607D, device: 0xF153, subsystem: 0x1100, revision: 1, class: 0xFF_0000 });
        config.range(0, address, REGISTERS_SIZE);
        config.wide_range(1, area.start, AREA_SIZE);
        Self { config, memory, area, renderer, registers: [0; REGISTERS], users: HashMap::new(), last_handle: 0 }
    }

    fn wide(&self, register: usize) -> u64 {
        u64::from(self.registers[register + 1]) << 32 | u64::from(self.registers[register])
    }

    fn set_wide(&mut self, register: usize, value: u64) {
        (self.registers[register], self.registers[register + 1]) = (value as u32, (value >> 32) as u32);
    }

    /// Does what the first register asks, and returns Linux's number for what went wrong, or 0.
    fn command(&mut self, command: u32) -> u32 {
        let handle = self.registers[HANDLE];
        match command {
            command::TAKE_BLOCK => {
                let Some((offset, size)) = self.area.take(self.wide(BLOCK_SIZE)) else { return NO_MEMORY };
                self.set_wide(BLOCK_OFFSET, offset);
                // The driver lets a program see no more than this.
                self.set_wide(BLOCK_SIZE, size);
                0
            }
            command::FREE_BLOCK if self.area.free(self.wide(BLOCK_OFFSET)) => 0,
            command::OPEN => {
                if self.users.len() >= USERS_MOST {
                    return NO_MEMORY;
                }
                // After the largest number they start again, where an old one may still be in use.
                self.last_handle = self.last_handle.wrapping_add(1);
                while self.users.contains_key(&self.last_handle) {
                    self.last_handle = self.last_handle.wrapping_add(1);
                }
                self.registers[HANDLE] = self.last_handle;
                self.users.insert(self.last_handle, User { page: 0, purpose: Purpose::Unknown });
                0
            }
            command::CLOSE => match self.users.remove(&handle) {
                Some(user) => {
                    self.close(user);
                    0
                }
                None => INVALID,
            },
            command::TELL_PAGE => {
                let page = self.wide(PAGE_ADDRESS);
                self.users.get_mut(&handle).map_or(INVALID, |user| {
                    user.page = page;
                    0
                })
            }
            _ => INVALID,
        }
    }

    fn close(&self, user: User) {
        if let Purpose::Drawing(Some((channel, offset))) = user.purpose {
            self.area.free(offset);
            drop(channel);
        }
    }

    /// All channels for drawing.
    pub fn channels(&self) -> Vec<Arc<dyn Channel>> {
        let channel = |user: &User| match &user.purpose {
            Purpose::Drawing(Some((channel, _))) => Some(channel.clone()),
            _ => None,
        };
        self.users.values().filter_map(channel).collect()
    }

    /// How many programs have a channel for drawing.
    fn drawing(&self) -> usize {
        self.users.values().filter(|user| matches!(user.purpose, Purpose::Drawing(Some(_)))).count()
    }

    /// Answers the message that a program has left on its page: an address, a size, and what it wants.
    fn answer(&mut self, handle: u32) {
        let Some(page) = self.users.get(&handle).map(|user| user.page) else { return };
        let Ok(message) = self.memory.read_array::<24>(page) else { return };
        let number = |at: usize| u64::from_le_bytes(message[at..at + 8].try_into().expect("eight bytes"));
        let (address, size, what) = (number(0), number(8), number(16));
        let block = address.wrapping_sub(self.area.start);
        // Counted only when asked for, and before one of them is borrowed.
        let room_to_draw = what == drawing::WHERE_IS_RING && self.drawing() < DRAWING_MOST;
        let Some(user) = self.users.get_mut(&handle) else { return };
        let (size, answer) = match (&mut user.purpose, what) {
            (new @ Purpose::Unknown, purpose::DRAWING) => {
                *new = Purpose::Drawing(None);
                (size, DONE)
            }
            (new @ Purpose::Unknown, purpose::MEMORY) => {
                *new = Purpose::Memory;
                (size, DONE)
            }
            (Purpose::Drawing(channel), drawing::WHERE_IS_RING) => {
                if channel.is_none() && room_to_draw {
                    *channel = open_channel(&self.area, &*self.renderer);
                }
                channel.as_ref().map_or((0, REFUSED), |(_, offset)| (RINGS_SIZE, *offset))
            }
            (Purpose::Drawing(Some((_, offset))), drawing::WHERE_IS_BUFFER) => {
                (CHANNEL_SIZE - RINGS_SIZE, *offset + RINGS_SIZE)
            }
            (Purpose::Drawing(_), drawing::VERSION) => (size.min(DRAWING_VERSION), DONE),
            (Purpose::Drawing(Some((channel, _))), drawing::WAKE) => {
                channel.wake();
                (size, DONE)
            }
            (Purpose::Memory, FILL) => (size, if self.area.fill(block).is_some() { DONE } else { REFUSED }),
            (Purpose::Memory, EMPTY) => (size, if self.area.empty(block) { DONE } else { REFUSED }),
            _ => {
                trace!("message {what} to the shared memory");
                (size, REFUSED)
            }
        };
        // The page was there a moment ago.
        let _ = self.memory.write(page + 8, &[size, answer].map(u64::to_le_bytes).concat());
    }
}

/// Opens a channel with new memory in the area. Returns where that is, too.
fn open_channel(area: &Area, renderer: &dyn Renderer) -> Option<(Arc<dyn Channel>, u64)> {
    let (offset, _) = area.take(CHANNEL_SIZE)?;
    let channel = area.fill(offset).and_then(|memory| renderer.open_channel(memory, None));
    if channel.is_none() {
        area.free(offset);
    }
    Some((channel?, offset))
}

/// With all channels. The renderer saves its own things after this, but loads them before.
impl Kept for SharedMemory {
    fn keep(&mut self, record: &mut Record) {
        self.area.keep(record);
        record.keep([&mut self.config, &mut self.registers, &mut self.last_handle]);
        // Who draws, and with what: where the channel's memory is, and what the renderer knows.
        type User = (u32, (u64, (u8, Option<(u64, Vec<u8>)>)));
        let write = |(handle, user): (&u32, &self::User)| {
            let purpose = match &user.purpose {
                Purpose::Unknown => (0, None),
                Purpose::Memory => (1, None),
                Purpose::Drawing(channel) => (2, channel.as_ref().map(|(channel, offset)| (*offset, channel.save()))),
            };
            (*handle, (user.page, purpose))
        };
        let mut users: Vec<User> = self.users.iter().map(write).collect();
        users.keep(record);
        if !record.is_read() {
            return;
        }
        for (handle, (page, (purpose, channel))) in users {
            let open = |(offset, saved): (u64, Vec<u8>)| {
                let memory = self.area.pages(offset).filter(|memory| memory.size() == CHANNEL_SIZE);
                let channel = memory.and_then(|memory| self.renderer.open_channel(memory, Some(&saved)));
                if channel.is_none() {
                    record.damaged();
                }
                Some((channel?, offset))
            };
            let purpose = match purpose {
                0 => Purpose::Unknown,
                1 => Purpose::Memory,
                _ => Purpose::Drawing(channel.and_then(open)),
            };
            self.users.insert(handle, self::User { page, purpose });
        }
    }
}

impl Drop for SharedMemory {
    fn drop(&mut self) {
        for (_, user) in std::mem::take(&mut self.users) {
            self.close(user);
        }
    }
}

impl Function for SharedMemory {
    fn read_config(&mut self, offset: u8, data: &mut [u8]) {
        self.config.read(offset, data);
    }

    fn write_config(&mut self, offset: u8, data: &[u8]) {
        self.config.write(offset, data);
    }
}

impl Device for SharedMemory {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = self.registers.get(offset as usize / 4).copied().unwrap_or(0);
        data.fill(0);
        let size = data.len().min(4);
        data[..size].copy_from_slice(&value.to_le_bytes()[..size]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let Ok(value) = data.try_into().map(u32::from_le_bytes) else { return };
        match offset as usize / 4 {
            COMMAND => self.registers[STATUS] = self.command(value),
            PING => self.answer(value),
            register => {
                if let Some(register) = self.registers.get_mut(register) {
                    *register = value;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goldfish::test::Notes;
    use crate::record::test;

    const START: u64 = 0x4_0000_0000;
    const MESSAGES: u64 = 0x3000;

    /// Writes down what appears and disappears.
    #[derive(Default)]
    struct Seen(Mutex<BTreeMap<u64, (usize, u64)>>);

    impl Stage for Seen {
        unsafe fn show(&self, host: *mut u8, address: u64, size: u64) -> bool {
            assert!(lock(&self.0).insert(address, (host as usize, size)).is_none(), "shown over something else");
            true
        }

        fn hide(&self, address: u64, size: u64) {
            assert_eq!(lock(&self.0).remove(&address).map(|(_, size)| size), Some(size));
        }
    }

    /// The device as Android's driver uses it.
    struct Driver {
        device: SharedMemory,
        memory: GuestMemory,
        seen: Arc<Seen>,
        notes: Arc<Notes>,
    }

    impl Driver {
        fn new() -> Self {
            let (memory, seen, notes) = (GuestMemory::new(1 << 20).unwrap(), Arc::new(Seen::default()), Arc::new(Notes::default()));
            let area = Arc::new(Area::new(START, seen.clone()));
            Self { device: SharedMemory::new(0xC001_0000, memory.clone(), area, notes.clone()), memory, seen, notes }
        }

        fn set(&mut self, register: usize, value: u64) {
            self.device.write(4 * register as u64, &(value as u32).to_le_bytes());
            self.device.write(4 * register as u64 + 4, &((value >> 32) as u32).to_le_bytes());
        }

        fn get(&mut self, register: usize) -> u64 {
            let mut data = [0; 4];
            self.device.read(4 * register as u64, &mut data);
            u64::from(u32::from_le_bytes(data))
        }

        fn command(&mut self, command: u32) -> u64 {
            self.device.write(0, &command.to_le_bytes());
            self.get(STATUS)
        }

        fn open(&mut self, purpose: u64) -> u32 {
            assert_eq!(self.command(command::OPEN), 0);
            self.set(PAGE_ADDRESS, MESSAGES);
            assert_eq!((self.get(PAGE_ADDRESS), self.command(command::TELL_PAGE)), (MESSAGES, 0));
            let handle = self.get(HANDLE) as u32;
            assert_eq!(self.ask(handle, 0, 0, purpose), (0, DONE));
            handle
        }

        fn ask(&mut self, handle: u32, address: u64, size: u64, what: u64) -> (u64, u64) {
            self.memory.write(MESSAGES, &[address, size, what].map(u64::to_le_bytes).concat()).unwrap();
            self.device.write(4 * PING as u64, &handle.to_le_bytes());
            (self.memory.read_u64(MESSAGES + 8).unwrap(), self.memory.read_u64(MESSAGES + 16).unwrap())
        }

        fn take(&mut self, size: u64) -> u64 {
            self.set(BLOCK_SIZE, size);
            assert_eq!(self.command(command::TAKE_BLOCK), 0);
            assert_eq!(self.device.wide(BLOCK_SIZE), size.next_multiple_of(PAGE));
            self.get(BLOCK_OFFSET) | self.get(BLOCK_OFFSET + 1) << 32
        }

        fn free(&mut self, offset: u64) -> u64 {
            self.set(BLOCK_OFFSET, offset);
            self.command(command::FREE_BLOCK)
        }

        fn close(&mut self, handle: u32) -> u64 {
            self.device.write(4 * HANDLE as u64, &handle.to_le_bytes());
            self.command(command::CLOSE)
        }
    }

    #[test]
    fn a_program_draws_through_a_channel() {
        let mut driver = Driver::new();
        let program = driver.open(purpose::DRAWING);
        assert_eq!(driver.ask(program, 0, 0, drawing::WHERE_IS_RING), (RINGS_SIZE, 0));
        assert_eq!(driver.ask(program, 0, 0, drawing::WHERE_IS_BUFFER), (1 << 20, RINGS_SIZE));
        assert_eq!(driver.ask(program, 0, 1, drawing::VERSION), (1, DONE));
        assert_eq!(driver.ask(program, 0, 0, drawing::WAKE).1, DONE);
        assert_eq!(lock(&driver.seen.0)[&START].1, 259 * PAGE);
        // A second thread has its own, behind the first.
        let other = driver.open(purpose::DRAWING);
        assert_eq!(driver.ask(other, 0, 0, drawing::WHERE_IS_RING), (RINGS_SIZE, 259 * PAGE));
        assert_eq!(driver.close(program), 0);
        assert_eq!(driver.close(program), u64::from(INVALID), "gone");
        assert_eq!(lock(&driver.seen.0).keys().copied().collect::<Vec<_>>(), [START + 259 * PAGE]);
        assert_eq!(driver.notes.take(), ["open", "wake", "open", "closed"]);
        let (seen, notes) = (driver.seen.clone(), driver.notes.clone());
        drop(driver);
        assert!(lock(&seen.0).is_empty());
        assert_eq!(notes.take(), ["closed"]);
    }

    #[test]
    fn pixels_are_found_by_address_and_outlive_their_block() {
        let mut driver = Driver::new();
        let program = driver.open(purpose::MEMORY);
        let (first, second) = (driver.take(1), driver.take(2 * PAGE));
        assert_eq!((first, second), (0, PAGE));
        assert_eq!(driver.ask(program, START + second, 2 * PAGE, FILL).1, DONE);
        assert_eq!(driver.ask(program, START + second, 2 * PAGE, FILL).1, REFUSED, "there is memory already");
        let host = lock(&driver.seen.0)[&(START + second)].0;
        let area = driver.device.area.clone();
        assert_eq!(area.borrow(START + second + 100) as usize, host + 100);
        assert_eq!(driver.free(second), 0);
        assert!(lock(&driver.seen.0).is_empty());
        assert_eq!(lock(&area.blocks).lent[&(START + second + 100)].len(), 1, "still there for the renderer");
        area.give_back(START + second + 100);
        assert!(lock(&area.blocks).lent.is_empty());
        // Whatever else the renderer is told to read, it reads zeros.
        for address in [0, START + first, START + second, START + AREA_SIZE, u64::MAX] {
            // SAFETY: the area keeps this memory for good.
            assert_eq!(unsafe { *area.borrow(address) }, 0);
        }
        assert_eq!(driver.free(second), u64::from(INVALID), "gone");
        assert_eq!(driver.take(PAGE), second, "free for the next");
    }

    #[test]
    fn the_area_and_the_memory_have_an_end() {
        let mut driver = Driver::new();
        let program = driver.open(purpose::MEMORY);
        for size in [0, AREA_SIZE + 1, u64::MAX] {
            driver.set(BLOCK_SIZE, size);
            assert_eq!(driver.command(command::TAKE_BLOCK), u64::from(NO_MEMORY), "{size}");
        }
        let all = driver.take(AREA_SIZE);
        assert_eq!(driver.ask(program, START + all, AREA_SIZE, FILL).1, REFUSED, "more than Android may have");
        driver.set(BLOCK_SIZE, PAGE);
        assert_eq!(driver.command(command::TAKE_BLOCK), u64::from(NO_MEMORY));
        assert_eq!(driver.ask(program, 5, PAGE, FILL).1, REFUSED, "no block of ours");
        assert_eq!(driver.ask(99, 0, 0, 0), (0, 0), "nobody has this number, so nobody answers");
        let unknown = driver.command(command::OPEN);
        assert_eq!(unknown, 0);
        assert_eq!(driver.notes.take(), Vec::<String>::new());
    }

    #[test]
    fn a_guest_cannot_take_blocks_without_end() {
        let mut driver = Driver::new();
        // All but one, put there directly, because taking them one by one is slow.
        let taken = (0..BLOCKS_MOST as u64 - 1).map(|n| (n * PAGE, Block { size: PAGE, pages: None }));
        lock(&driver.device.area.blocks).taken.extend(taken);
        let last = driver.take(PAGE);
        driver.set(BLOCK_SIZE, PAGE);
        assert_eq!(driver.command(command::TAKE_BLOCK), u64::from(NO_MEMORY));
        assert_eq!(driver.free(last), 0);
        assert_eq!(driver.take(PAGE), last);
    }

    #[test]
    fn a_guest_cannot_open_the_device_without_end() {
        let mut driver = Driver::new();
        for _ in 0..USERS_MOST {
            assert_eq!(driver.command(command::OPEN), 0);
        }
        assert_eq!(driver.command(command::OPEN), u64::from(NO_MEMORY));
        assert_eq!(driver.close(7), 0);
        assert_eq!(driver.command(command::OPEN), 0);
    }

    #[test]
    fn everything_is_there_again_after_it_was_saved() {
        let (mut before, mut after) = (Driver::new(), Driver::new());
        let (idle, memory, drawing) = (before.open(purpose::MEMORY), before.open(purpose::MEMORY), before.open(purpose::DRAWING));
        assert_eq!(before.close(idle), 0);
        let (empty, block) = (before.take(PAGE), before.take(2 * PAGE));
        assert_eq!(before.ask(memory, START + block, 2 * PAGE, FILL).1, DONE);
        let (_, channel) = before.ask(drawing, 0, 0, drawing::WHERE_IS_RING);
        for (offset, fill) in [(block, 3), (channel, 4)] {
            // SAFETY: nobody else uses the memory of these two.
            unsafe { before.device.area.pages(offset).unwrap().start().add(PAGE as usize).write(fill) };
        }
        test::pass(&mut before.device, &mut after.device);
        assert_eq!(after.notes.take(), ["open a thread"]);
        let sizes = |driver: &Driver| lock(&driver.seen.0).iter().map(|(at, (_, size))| (*at, *size)).collect::<Vec<_>>();
        assert_eq!(sizes(&after), [(START + block, 2 * PAGE), (START + channel, CHANNEL_SIZE)]);
        assert_eq!(sizes(&after), sizes(&before));
        for (offset, fill) in [(block, 3), (channel, 4)] {
            // SAFETY: as above.
            assert_eq!(unsafe { *after.device.area.pages(offset).unwrap().start().add(PAGE as usize) }, fill);
        }
        assert_eq!(lock(&after.device.area.blocks).memory, 2 * PAGE + CHANNEL_SIZE);
        // The programs go on with the numbers they have.
        assert_eq!(after.ask(drawing, 0, 0, drawing::WHERE_IS_RING), (RINGS_SIZE, channel));
        assert_eq!(after.ask(drawing, 0, 0, drawing::WAKE).1, DONE);
        assert_eq!(after.ask(memory, START + empty, PAGE, FILL).1, DONE);
        assert_eq!(after.ask(idle, 0, 0, 0), (0, 0), "it was closed");
        assert_eq!(after.close(drawing), 0);
        assert_eq!(after.notes.take(), ["wake", "closed"]);
        assert_eq!(after.open(purpose::MEMORY), drawing + 1);
    }

    #[test]
    fn a_number_in_use_is_not_given_out_again() {
        let mut driver = Driver::new();
        assert_eq!((driver.command(command::OPEN), driver.get(HANDLE)), (0, 1));
        // As if it had counted all the way round.
        driver.device.last_handle = u32::MAX;
        assert_eq!((driver.command(command::OPEN), driver.get(HANDLE)), (0, 0));
        assert_eq!((driver.command(command::OPEN), driver.get(HANDLE)), (0, 2));
    }

    #[test]
    fn only_so_many_programs_draw_at_once() {
        let mut driver = Driver::new();
        let (idle, offset) = open_channel(&driver.device.area, &*driver.notes).unwrap();
        for handle in 1000..999 + DRAWING_MOST as u32 {
            let purpose = Purpose::Drawing(Some((idle.clone(), offset)));
            driver.device.users.insert(handle, User { page: 0, purpose });
        }
        let (last, one_more) = (driver.open(purpose::DRAWING), driver.open(purpose::DRAWING));
        // Behind the one above.
        let there = (RINGS_SIZE, CHANNEL_SIZE);
        assert_eq!(driver.ask(last, 0, 0, drawing::WHERE_IS_RING), there);
        assert_eq!(driver.ask(one_more, 0, 0, drawing::WHERE_IS_RING), (0, REFUSED));
        assert_eq!(driver.ask(last, 0, 0, drawing::WHERE_IS_RING), there, "it has its channel");
        assert_eq!(driver.close(last), 0);
        assert_eq!(driver.ask(one_more, 0, 0, drawing::WHERE_IS_RING), there);
    }
}
