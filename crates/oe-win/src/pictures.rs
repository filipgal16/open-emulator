//! Pictures that one program makes and another one shows, through memory that both see.
//!
//! There is room for three. The maker draws into one, the viewer looks at one, and the third is the newest
//! that is finished. When one of them is done with its own, it takes the third for it. So nobody waits for the
//! other, and nobody sees half a picture.

use std::io::{Error, ErrorKind, Result};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};

use crate::system::wide;

/// What the memory begins with, on a page of its own.
#[repr(C)]
struct Head {
    /// Says that this is what we think it is.
    mark: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    /// Which picture is the third, and whether the viewer has not had it yet.
    third: AtomicU32,
    /// Which one the viewer looks at. The next viewer goes on with it.
    viewed: AtomicU32,
    /// The how-manieth picture each one is.
    numbers: [AtomicU32; 3],
}

const MARK: u32 = u32::from_le_bytes(*b"oeP1");
const NEW: u32 = 4;
const HEAD: usize = 4096;

struct Handle(HANDLE);

// SAFETY: a handle is a number that belongs to the whole program.
unsafe impl Send for Handle {}

impl Handle {
    fn new(handle: HANDLE) -> Result<Self> {
        if handle.is_null() { Err(Error::last_os_error()) } else { Ok(Self(handle)) }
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
    /// Set after every new picture.
    news: Handle,
    /// Keeps the memory's name.
    _mapping: Handle,
}

// SAFETY: the pictures belong to one side at a time, and the head is atomic.
unsafe impl Send for Memory {}

/// The size of a picture in memory: four bytes for every pixel, and whole pages.
fn room(width: u32, height: u32) -> usize {
    (width as usize * height as usize * 4).next_multiple_of(4096)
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
        Ok(Self { start: view.Value.cast(), news, _mapping: mapping })
    }

    fn head(&self) -> &Head {
        // SAFETY: the memory is larger than this, starts on a page, and all fields are atomic.
        unsafe { &*self.start.cast() }
    }

    fn size(&self) -> (u32, u32) {
        (self.head().width.load(Ordering::Relaxed), self.head().height.load(Ordering::Relaxed))
    }

    /// Where a picture lies, and its size in bytes.
    fn picture(&self, index: u32) -> (*mut u8, usize) {
        let (width, height) = self.size();
        // SAFETY: there are three, and the index comes from numbers below that.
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
    memory: Memory,
    mine: u32,
    count: u32,
}

impl Maker {
    /// Makes the memory, for pictures of this size. Nobody else may have used the name.
    pub fn new(name: &str, width: u32, height: u32) -> Result<Self> {
        let size = (HEAD + 3 * room(width, height)) as u64;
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
        // SAFETY: as above. The event resets itself, and starts unset.
        let news = Handle::new(unsafe { CreateEventW(std::ptr::null(), 0, 0, news.as_ptr()) })?;
        let memory = Memory::new(mapping, news)?;
        let head = memory.head();
        head.width.store(width, Ordering::Relaxed);
        head.height.store(height, Ordering::Relaxed);
        head.third.store(1, Ordering::Relaxed);
        head.viewed.store(2, Ordering::Relaxed);
        head.mark.store(MARK, Ordering::Release);
        Ok(Self { memory, mine: 0, count: 0 })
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
        self.mine = (head.third.swap(self.mine | NEW, Ordering::AcqRel) & !NEW) % 3;
        // SAFETY: the event is open.
        unsafe { SetEvent(self.memory.news.0) };
    }
}

/// A picture to look at.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    /// Counts all pictures that were made: a gap means that the ones between were never seen.
    pub number: u32,
    pub pixels: &'a [u8],
}

/// The side that looks at them. There can be one at a time.
pub struct Viewer {
    memory: Memory,
}

impl Viewer {
    pub fn open(name: &str) -> Result<Self> {
        let [memory, news] = names(name);
        // SAFETY: the names end in a zero.
        let (mapping, news) = unsafe {
            let mapping = Handle::new(OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, memory.as_ptr()))?;
            (mapping, Handle::new(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE | EVENT_MODIFY_STATE, 0, news.as_ptr()))?)
        };
        let memory = Memory::new(mapping, news)?;
        if memory.head().mark.load(Ordering::Acquire) != MARK {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(Self { memory })
    }

    /// Waits for a picture that has not been seen, for at most this long.
    pub fn next(&mut self, patience: Duration) -> Option<Picture<'_>> {
        let start = Instant::now();
        while self.memory.head().third.load(Ordering::Acquire) & NEW == 0 {
            // The event may still be set from a picture that was seen without waiting. Then this goes round again.
            let left = patience.saturating_sub(start.elapsed()).as_millis();
            // SAFETY: the event is open.
            let set = unsafe { WaitForSingleObject(self.memory.news.0, u32::try_from(left).unwrap_or(u32::MAX - 1)) };
            if set != WAIT_OBJECT_0 {
                return None;
            }
        }
        let head = self.memory.head();
        let seen = head.viewed.load(Ordering::Relaxed);
        let next = (head.third.swap(seen, Ordering::AcqRel) & !NEW) % 3;
        head.viewed.store(next, Ordering::Relaxed);
        let (width, height) = self.memory.size();
        let (start, size) = self.memory.picture(next);
        // SAFETY: this picture is ours until the next call, which cannot happen while this is borrowed.
        let pixels = unsafe { std::slice::from_raw_parts(start, size) };
        Some(Picture { width, height, number: head.numbers[next as usize].load(Ordering::Relaxed), pixels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(what: &str) -> String {
        format!("open-emulator-test-{what}-{}", std::process::id())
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
        assert_eq!(picture.pixels, [5; 24]);
        assert!(viewer.next(Duration::ZERO).is_none(), "seen already");

        // Another viewer goes on where the last one was.
        maker.place().fill(6);
        drop(viewer);
        maker.finish();
        let mut viewer = Viewer::open(&name).unwrap();
        assert_eq!(viewer.next(Duration::ZERO).unwrap().pixels, [6; 24]);
        drop((viewer, maker));
        assert!(Viewer::open(&name).is_err(), "gone with the last of the two");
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
            assert!(picture.pixels.iter().all(|byte| *byte == last as u8), "picture {last} is mixed with another");
        }
        making.join().unwrap();
    }
}
