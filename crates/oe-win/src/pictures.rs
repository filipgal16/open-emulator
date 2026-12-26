//! Pictures that one program makes and another one shows, through memory that both see.
//!
//! There is room for three. The maker draws into one, the viewer looks at one, and the third is the newest
//! that is finished. When one of them is done with its own, it takes the third for it. So nobody waits for the
//! other, and nobody sees half a picture.
//!
//! If both programs draw with the same graphics card, a picture need not leave it at all: the maker puts it into one
//! of five [`textures`], and the memory only says which. The viewer has to ask for that, and the maker may always go
//! back to memory, for every picture anew.
//!
//! The memory begins with a page of its own. It holds numbers of four bytes, the lowest first, at these places:
//!
//! - 0: the mark, the letters `oeP3`.
//! - 4 and 8: the width and height of the pictures. They do not change.
//! - 12: who has which picture, changed by both sides in one step each. Bits 0 and 1 say which picture (0 to 2)
//!   is the third, bits 2 and 3 which one the viewer looks at, and bit 4 that the viewer has not had the third
//!   one yet. All other bits are zero. The maker has the one that is left.
//! - 16, 20 and 24: the how-manieth picture each of the three is.
//! - 28: the number of the maker's process, or 0 if it makes no more pictures.
//! - 32, and this one has eight bytes: the graphics card on which the maker can leave pictures, by Windows' number
//!   for it (its LUID), or 0.
//! - 40: 1 if the viewer wants them left there.
//! - 44: who has which texture, changed by both sides like 12. Bits 0 to 4 say which ones the viewer still looks at,
//!   bits 8 to 10 which one is the newest, bit 11 that there is a newest one, and bit 12 that the viewer has not had
//!   it yet. All other bits are zero.
//! - 48, 52, 56, 60 and 64: the how-manieth picture is in each texture.
//!
//! The three pictures follow from byte 4096 on. A picture has four bytes for every pixel, and each takes whole
//! pages of 4096 bytes.
//!
//! Each side keeps the size for itself once it knows it: the other program can write into the memory at any time,
//! and nothing that says where to read or write may change under our feet.

use std::io::{Error, ErrorKind, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile, VirtualQuery,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};

use crate::system::wide;

mod textures;

pub use textures::{Canvas, Texture};

/// What the memory begins with, on a page of its own.
#[repr(C)]
struct Head {
    /// Says that this is what we think it is.
    mark: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    /// Which picture is the third, which one the viewer looks at (the next viewer goes on with it), and whether
    /// the viewer has not had the third one yet: [`THIRD`], [`VIEWED`] and [`NEW`].
    state: AtomicU32,
    /// The how-manieth picture each one is.
    numbers: [AtomicU32; 3],
    /// The maker's process, or 0 when it has finished.
    maker: AtomicU32,
    /// The graphics card on which the maker can leave pictures, or 0.
    card: AtomicU64,
    /// Whether the viewer wants that.
    wanted: AtomicU32,
    /// Which textures the viewer looks at, which one is the newest, whether there is one, and whether the viewer has
    /// not had it yet: [`HELD`], [`NEWEST`], [`ANY`] and [`FRESH`].
    turns: AtomicU32,
    /// The how-manieth picture is in each texture.
    drawn: [AtomicU32; TEXTURES],
}

const MARK: u32 = u32::from_le_bytes(*b"oeP3");
/// The parts of `state`.
const THIRD: u32 = 0b00011;
const VIEWED: u32 = 0b01100;
const NEW: u32 = 0b10000;
/// The parts of `turns`.
const HELD: u32 = 0b0_0000_0001_1111;
const NEWEST: u32 = 0b0_0111_0000_0000;
const ANY: u32 = 0b0_1000_0000_0000;
const FRESH: u32 = 0b1_0000_0000_0000;
/// One to draw into, the newest, and three for the viewer: the one that it shows, the one before, with which the graphics
/// card may still be busy, and an older one that fades out.
const TEXTURES: usize = 5;
const HEAD: usize = 4096;

/// The number of a picture from two bits of `state`. Another program writes them, so they may say anything.
fn index(bits: u32) -> u32 {
    (bits & 3) % 3
}

/// The number of the newest texture. These bits may say anything, too.
fn newest(turns: u32) -> usize {
    ((turns & NEWEST) >> NEWEST.trailing_zeros()) as usize % TEXTURES
}

struct Handle(HANDLE);

// SAFETY: a handle is a number that belongs to the whole program.
unsafe impl Send for Handle {}
// SAFETY: as above.
unsafe impl Sync for Handle {}

impl Handle {
    fn new(handle: HANDLE) -> Result<Self> {
        if handle.is_null() { Err(Error::last_os_error()) } else { Ok(Self(handle)) }
    }

    /// An event that resets itself, and starts unset.
    fn event(name: Option<&[u16]>) -> Result<Self> {
        // SAFETY: the name ends in a zero, if there is one.
        Self::new(unsafe { CreateEventW(std::ptr::null(), 0, 0, name.map_or(std::ptr::null(), <[u16]>::as_ptr)) })
    }

    /// Waits for an event, for at most this long.
    fn wait(&self, patience: Duration) -> bool {
        let patience = u32::try_from(patience.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: the event is open.
        unsafe { WaitForSingleObject(self.0, patience) == WAIT_OBJECT_0 }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened by us, and closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

struct Memory {
    start: *mut u8,
    /// Of the pictures. Our own copy, which the other program cannot change.
    width: u32,
    height: u32,
    /// Set after every new picture.
    news: Handle,
    /// Keeps the memory's name.
    _mapping: Handle,
}

// SAFETY: the pictures belong to one side at a time, and the head is atomic.
unsafe impl Send for Memory {}
// SAFETY: only the maker or the viewer itself gets at the pictures, and neither can be used by two threads at once.
unsafe impl Sync for Memory {}

/// The size of a picture in memory: four bytes for every pixel, and whole pages.
fn room(width: u32, height: u32) -> usize {
    (width as usize * height as usize * 4).next_multiple_of(4096)
}

/// The size of all the memory for pictures of this size, if there is such a number. Where there is, `room` and
/// everything within the memory can be counted without overflow.
fn whole(width: u32, height: u32) -> Option<usize> {
    let picture = (width as usize).checked_mul(height as usize)?.checked_mul(4)?.checked_next_multiple_of(4096)?;
    picture.checked_mul(3)?.checked_add(HEAD)
}

fn names(name: &str) -> [Vec<u16>; 2] {
    // For programs in this user's session.
    [wide(format!("Local\\{name}")), wide(format!("Local\\{name}-news"))]
}

impl Memory {
    fn new(mapping: Handle, news: Handle) -> Result<Self> {
        // SAFETY: the handle is a mapping's. All of it is shown.
        let view = unsafe { MapViewOfFile(mapping.0, FILE_MAP_ALL_ACCESS, 0, 0, 0) };
        if view.Value.is_null() {
            return Err(Error::last_os_error());
        }
        Ok(Self { start: view.Value.cast(), width: 0, height: 0, news, _mapping: mapping })
    }

    /// How many bytes from the start on are really there.
    fn mapped(&self) -> Result<usize> {
        let mut region = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: it only looks up the address, and writes no more than the size it is given.
        let written = unsafe { VirtualQuery(self.start.cast(), &mut region, size_of_val(&region)) };
        if written == 0 { Err(Error::last_os_error()) } else { Ok(region.RegionSize) }
    }

    fn head(&self) -> &Head {
        // SAFETY: the memory is larger than this, starts on a page, and all fields are atomic.
        unsafe { &*self.start.cast() }
    }

    /// Where a picture lies, and its size in bytes.
    fn picture(&self, index: u32) -> (*mut u8, usize) {
        let (width, height) = (self.width, self.height);
        // SAFETY: there are three, the index is taken modulo that, and the memory holds three pictures of our size.
        let start = unsafe { self.start.add(HEAD + (index % 3) as usize * room(width, height)) };
        (start, width as usize * height as usize * 4)
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: mapped by us, and nobody has a reference into it any more.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.start.cast() }) };
    }
}

/// The side that makes pictures.
pub struct Maker {
    memory: Arc<Memory>,
    name: String,
    mine: u32,
    count: u32,
    /// The graphics card has copied a picture into a texture.
    copied: Arc<Handle>,
}

impl Maker {
    /// Makes the memory, for pictures of this size. Nobody else may have used the name.
    pub fn new(name: &str, width: u32, height: u32) -> Result<Self> {
        let size = whole(width, height).ok_or(ErrorKind::InvalidInput)? as u64;
        let [memory, news] = names(name);
        // SAFETY: the names end in a zero. Without a file, the memory is new and starts as zeros.
        let (mapping, taken) = unsafe {
            let (high, low) = ((size >> 32) as u32, size as u32);
            let mapping = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, high, low, memory.as_ptr());
            (mapping, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        let mapping = Handle::new(mapping)?;
        if taken {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let mut memory = Memory::new(mapping, Handle::event(Some(&news))?)?;
        (memory.width, memory.height) = (width, height);
        let head = memory.head();
        head.width.store(width, Ordering::Relaxed);
        head.height.store(height, Ordering::Relaxed);
        // The third is picture 1, the viewer has picture 2, and we begin with picture 0.
        head.state.store(1 | 2 << VIEWED.trailing_zeros(), Ordering::Relaxed);
        head.maker.store(std::process::id(), Ordering::Relaxed);
        head.mark.store(MARK, Ordering::Release);
        Ok(Self { memory: memory.into(), name: name.to_owned(), mine: 0, count: 0, copied: Handle::event(None)?.into() })
    }

    /// The place for the next picture: red, green, blue and alpha, a byte each, row by row from the top. What was
    /// there before is an older one.
    pub fn place(&mut self) -> &mut [u8] {
        let (start, size) = self.memory.picture(self.mine);
        // SAFETY: this picture is ours until `finish`, and it was made with this size.
        unsafe { std::slice::from_raw_parts_mut(start, size) }
    }

    /// Hands the picture to the viewer.
    pub fn finish(&mut self) {
        self.count = self.count.wrapping_add(1);
        let head = self.memory.head();
        head.numbers[self.mine as usize].store(self.count, Ordering::Relaxed);
        // If the one before is in a texture, it is not news any more.
        head.turns.fetch_and(!FRESH, Ordering::AcqRel);
        // Ours becomes the third and is new, and the one that was third becomes ours.
        let change = |state| Some(state & VIEWED | self.mine | NEW);
        let (Ok(before) | Err(before)) = head.state.fetch_update(Ordering::AcqRel, Ordering::Acquire, change);
        self.mine = index(before & THIRD);
        self.tell();
    }

    /// For pictures that stay on the graphics card.
    pub fn canvas(&self) -> Canvas {
        Canvas::new(self.memory.clone(), self.name.clone(), self.copied.clone())
    }

    /// Hands the viewer the picture that [`Canvas::copy`] put into this texture, once the card has done it. False if
    /// that takes longer than it ever should.
    pub fn finish_texture(&mut self, index: usize) -> bool {
        const PATIENCE: Duration = Duration::from_secs(5);
        if !self.copied.wait(PATIENCE) {
            return false;
        }
        self.count = self.count.wrapping_add(1);
        let head = self.memory.head();
        head.drawn[index].store(self.count, Ordering::Relaxed);
        head.state.fetch_and(!NEW, Ordering::AcqRel);
        let change = |turns| Some(turns & HELD | (index as u32) << NEWEST.trailing_zeros() | ANY | FRESH);
        let _ = head.turns.fetch_update(Ordering::AcqRel, Ordering::Acquire, change);
        self.tell();
        true
    }

    fn tell(&self) {
        // SAFETY: the event is open.
        unsafe { SetEvent(self.memory.news.0) };
    }
}

impl Drop for Maker {
    fn drop(&mut self) {
        self.memory.head().maker.store(0, Ordering::Release);
    }
}

/// A picture to look at.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    /// Counts all pictures that were made: a gap means that the ones between were never seen.
    pub number: u32,
    pub pixels: Pixels<'a>,
}

/// Where a picture is.
pub enum Pixels<'a> {
    Memory(&'a [u8]),
    Card(Texture),
}

/// The side that looks at them. There can be one at a time.
pub struct Viewer {
    memory: Arc<Memory>,
    name: String,
    /// Nothing has been looked at yet.
    is_new: bool,
}

impl Viewer {
    pub fn open(name: &str) -> Result<Self> {
        let [memory, news] = names(name);
        // SAFETY: the names end in a zero.
        let (mapping, news) = unsafe {
            let mapping = Handle::new(OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, memory.as_ptr()))?;
            (mapping, Handle::new(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE, 0, news.as_ptr()))?)
        };
        let mut memory = Memory::new(mapping, news)?;
        let head = memory.head();
        if head.mark.load(Ordering::Acquire) != MARK {
            return Err(ErrorKind::InvalidData.into());
        }
        let (width, height) = (head.width.load(Ordering::Relaxed), head.height.load(Ordering::Relaxed));
        let mapped = memory.mapped()?;
        if whole(width, height).is_none_or(|size| size > mapped) {
            return Err(ErrorKind::InvalidData.into());
        }
        // Whoever looked before has gone. Its textures are free.
        head.wanted.store(0, Ordering::Release);
        head.turns.fetch_and(!HELD, Ordering::AcqRel);
        (memory.width, memory.height) = (width, height);
        Ok(Self { memory: memory.into(), name: name.to_owned(), is_new: true })
    }

    /// The graphics card on which the maker can leave pictures, by Windows' number for it. 0 if it cannot, or does not
    /// know yet.
    pub fn card(&self) -> u64 {
        self.memory.head().card.load(Ordering::Acquire)
    }

    /// Whether it should. Some may come through memory all the same, and some on the card although nobody wants it: a
    /// viewer that opens while the screen stands still gets what the one before it wanted.
    pub fn want_card(&self, wanted: bool) {
        self.memory.head().wanted.store(wanted.into(), Ordering::Release);
    }

    /// Whether somebody still makes pictures. If not, let go of them: nobody else can make the memory again under
    /// this name before.
    pub fn has_maker(&self) -> bool {
        let maker = self.memory.head().maker.load(Ordering::Acquire);
        maker != 0 && crate::process::is_running(maker)
    }

    /// Waits for a picture that has not been seen, for at most this long. The first time, one that only the
    /// viewer before this one has seen will do: while the screen stands still, no other comes.
    pub fn next(&mut self, patience: Duration) -> Option<Picture<'_>> {
        let start = Instant::now();
        let is_first = std::mem::take(&mut self.is_new);
        while self.memory.head().state.load(Ordering::Acquire) & NEW == 0 {
            let head = self.memory.head();
            let turns = head.turns.load(Ordering::Acquire);
            if turns & FRESH != 0 {
                return Some(self.look_at_newest());
            }
            if is_first {
                let seen = index((head.state.load(Ordering::Acquire) & VIEWED) >> VIEWED.trailing_zeros());
                let number = head.numbers[seen as usize].load(Ordering::Relaxed);
                let is_later = |other: u32| number == 0 || (other.wrapping_sub(number) as i32) > 0;
                if turns & ANY != 0 && is_later(head.drawn[newest(turns)].load(Ordering::Relaxed)) {
                    return Some(self.look_at_newest());
                }
                if number != 0 {
                    return Some(self.look_at(seen));
                }
            }
            // The event may still be set from a picture that was seen without waiting. Then this goes round again.
            if !self.memory.news.wait(patience.saturating_sub(start.elapsed())) {
                return None;
            }
        }
        let head = self.memory.head();
        // The third and the one we looked at change places, in one step: whenever we are ended, all is well.
        let shift = VIEWED.trailing_zeros();
        let change = |state| Some((state & VIEWED) >> shift | (state & THIRD) << shift);
        let (Ok(before) | Err(before)) = head.state.fetch_update(Ordering::AcqRel, Ordering::Acquire, change);
        Some(self.look_at(index(before & THIRD)))
    }

    /// The picture with this index, which has to be the viewer's.
    fn look_at(&mut self, index: u32) -> Picture<'_> {
        let (width, height) = (self.memory.width, self.memory.height);
        let (start, size) = self.memory.picture(index);
        // SAFETY: this picture is ours until the next call, which cannot happen while this is borrowed.
        let pixels = Pixels::Memory(unsafe { std::slice::from_raw_parts(start, size) });
        let number = self.memory.head().numbers[index as usize].load(Ordering::Relaxed);
        Picture { width, height, number, pixels }
    }

    /// The newest texture. From now on the maker leaves it alone.
    fn look_at_newest(&mut self) -> Picture<'_> {
        let (width, height) = (self.memory.width, self.memory.height);
        let head = self.memory.head();
        let change = |turns| Some((turns | 1 << newest(turns)) & !FRESH);
        let (Ok(before) | Err(before)) = head.turns.fetch_update(Ordering::AcqRel, Ordering::Acquire, change);
        let index = newest(before);
        let number = head.drawn[index].load(Ordering::Relaxed);
        Picture { width, height, number, pixels: Pixels::Card(Texture::new(&self.memory, &self.name, index)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(what: &str) -> String {
        format!("open-emulator-test-{what}-{}", std::process::id())
    }

    impl<'a> Picture<'a> {
        fn in_memory(&self) -> &'a [u8] {
            let Pixels::Memory(pixels) = self.pixels else { panic!("it is on the card") };
            pixels
        }
    }

    #[test]
    fn the_viewer_gets_the_newest_picture() {
        let name = name("newest");
        assert!(Viewer::open(&name).is_err(), "not there yet");
        let mut maker = Maker::new(&name, 3, 2).unwrap();
        assert_eq!(Maker::new(&name, 3, 2).err().map(|error| error.kind()), Some(ErrorKind::AlreadyExists));
        let mut viewer = Viewer::open(&name).unwrap();
        assert!(viewer.next(Duration::ZERO).is_none());
        for color in 1..=5 {
            maker.place().fill(color);
            maker.finish();
        }
        let picture = viewer.next(Duration::ZERO).unwrap();
        assert_eq!((picture.width, picture.height, picture.number), (3, 2, 5));
        assert_eq!(picture.in_memory(), [5; 24]);
        assert!(viewer.next(Duration::ZERO).is_none(), "seen already");

        // Another viewer goes on where the last one was.
        maker.place().fill(6);
        drop(viewer);
        maker.finish();
        let mut viewer = Viewer::open(&name).unwrap();
        assert_eq!(viewer.next(Duration::ZERO).unwrap().in_memory(), [6; 24]);
        assert!(viewer.next(Duration::ZERO).is_none());
        // And if nothing has changed since, it gets the same picture, once.
        drop(viewer);
        let mut viewer = Viewer::open(&name).unwrap();
        assert_eq!(viewer.next(Duration::ZERO).unwrap().in_memory(), [6; 24]);
        assert!(viewer.next(Duration::ZERO).is_none());
        assert!(viewer.has_maker());
        drop(maker);
        assert!(!viewer.has_maker());
        drop(viewer);
        assert!(Viewer::open(&name).is_err(), "gone with the last of the two");
    }

    #[test]
    fn what_the_other_program_writes_leads_nowhere_outside() {
        let name = name("outside");
        let mut maker = Maker::new(&name, 3, 2).unwrap();
        // A size that does not fit into the memory, and one that cannot even be counted.
        for (width, height) in [(64, 64), (u32::MAX, u32::MAX)] {
            maker.memory.head().width.store(width, Ordering::Relaxed);
            maker.memory.head().height.store(height, Ordering::Relaxed);
            assert_eq!(Viewer::open(&name).err().map(|error| error.kind()), Some(ErrorKind::InvalidData));
        }
        maker.memory.head().width.store(3, Ordering::Relaxed);
        maker.memory.head().height.store(2, Ordering::Relaxed);
        let mut viewer = Viewer::open(&name).unwrap();
        // Another size, and pictures that are not there, once both sides are at work.
        maker.memory.head().width.store(u32::MAX, Ordering::Relaxed);
        for _ in 0..3 {
            maker.memory.head().state.store(u32::MAX, Ordering::Relaxed);
            assert_eq!(maker.place().len(), 24);
            maker.finish();
            let picture = viewer.next(Duration::ZERO).unwrap();
            assert_eq!((picture.width, picture.height, picture.in_memory().len()), (3, 2, 24));
            maker.memory.head().state.store(u32::MAX, Ordering::Relaxed);
            assert_eq!(viewer.next(Duration::ZERO).unwrap().in_memory().len(), 24);
        }
    }

    #[test]
    fn pictures_are_whole() {
        const LAST: u32 = 20_000;
        let name = name("whole");
        let mut maker = Maker::new(&name, 64, 16).unwrap();
        let mut viewer = Viewer::open(&name).unwrap();
        let making = std::thread::spawn(move || {
            for number in 1..=LAST {
                maker.place().fill(number as u8);
                maker.finish();
            }
        });
        let mut last = 0;
        while last < LAST {
            let picture = viewer.next(Duration::from_secs(5)).expect("the next picture");
            assert!(picture.number > last, "{} after {last}", picture.number);
            last = picture.number;
            assert!(picture.in_memory().iter().all(|byte| *byte == last as u8), "picture {last} is mixed with another");
        }
        making.join().unwrap();
    }
}
