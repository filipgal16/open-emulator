//! The devices of Google's own that its Android images expect.
//!
//! The first Android emulator called its virtual phone "goldfish", and they still go by it. Android draws
//! through three of them:
//!
//! - [`shared`]: memory that the guest and this program both see. Drawing commands go through it.
//! - [`pipe`]: named channels to [services](crate::services) on our side. Drawing needs two small ones.
//! - [`fences`]: tells Android when the graphics card is done with something.
//!
//! Who draws is a [`Renderer`]. On Windows that is Google's `gfxstream`. The fourth is the [`battery`].

pub mod battery;
pub mod fences;
pub mod pipe;
pub mod shared;

use std::fs::File;
use std::io::Result;
use std::sync::Arc;
use std::time::Instant;

use crate::memory::{GuestMemory, PAGE, Pages};

/// How much memory a channel for drawing commands has: the pages of rings, which say what is where, and the buffer.
pub const CHANNEL_SIZE: u64 = RINGS_SIZE + (1 << 20);
const RINGS_SIZE: u64 = 3 * PAGE;

/// Draws what the guest asks for. Any thread may call it.
pub trait Renderer: Send + Sync {
    /// Says where the guest's side is. Called once, before the guest runs.
    fn connect(&self, guest: Arc<dyn Guest>);
    /// Opens a channel for drawing commands, with [`CHANNEL_SIZE`] bytes of memory that the guest sees too. Every
    /// thread in the guest that draws has one. `saved` is what [`Channel::save`] has returned, if the channel goes on
    /// from there. Its memory has to be as it was then.
    fn open_channel(&self, memory: Arc<Pages>, saved: Option<&[u8]>) -> Option<Arc<dyn Channel>>;
    /// Gives a program in the guest its number. What the program makes is kept under it.
    fn begin_program(&self) -> u64;
    /// The program has ended, and what it made can go.
    fn end_program(&self, number: u64);
    /// Nobody in the guest uses this picture any more.
    fn free_picture(&self, picture: u32);
    /// Watches for `fence`, a moment in the drawing of `thread`. When it has come, `timeline`
    /// [advances](Guest::advance) by one.
    fn watch(&self, fence: u64, thread: u64, timeline: u64);
    /// Why nothing can be saved, if that is known before.
    fn trouble(&self) -> Option<&'static str> {
        None
    }
    /// Writes down everything that was drawn: the textures to a file, and the rest is returned. All channels have to
    /// have been [saved](Channel::save): until then, something may still be drawn.
    fn save(&self, textures: File) -> Result<Vec<u8>>;
    /// Gets back what was saved, before any channel is opened. Then come the channels that were saved, and then
    /// [`resume`](Renderer::resume). Nobody may change the file any more.
    fn load(&self, saved: &[u8], textures: File) -> Result<()>;
    fn resume(&self);
}

/// A channel for drawing commands. Dropping it closes it.
pub trait Channel: Send + Sync {
    /// The guest has written something while the renderer slept.
    fn wake(&self);
    /// Has the channel pause once it has done everything that the guest has sent. The guest has to run on meanwhile,
    /// because it may be in the middle of something.
    fn pause(&self);
    /// Takes that back.
    fn go_on(&self);
    /// Has it go on after it was loaded, before the guest does and after [the renderer](Renderer::resume) does.
    fn resume(&self);
    /// Whether it has paused, or does so before `end`.
    fn has_paused(&self, end: Instant) -> bool;
    /// What the renderer knows about it. It has to have paused, and the guest has to stand still. There is no way back:
    /// after this it can only be closed.
    fn save(&self) -> Vec<u8>;
}

/// The guest's side, for the renderer's threads.
pub trait Guest: Send + Sync {
    /// Finds pixels by the guest's address, in shared memory or in the guest's own, where programs put small
    /// things for the renderer, such as letters. They stay until they are [given back](Guest::give_back), even
    /// if the guest frees them meanwhile.
    fn borrow(&self, address: u64) -> *mut u8;
    fn give_back(&self, address: u64);
    /// Moves one of Android's timelines on: what it waited for has happened.
    fn advance(&self, timeline: u64, steps: u32);
}

/// The guest's side as the devices make it up.
pub struct Sides {
    pub memory: GuestMemory,
    pub area: Arc<shared::Area>,
    pub timelines: Arc<fences::Timelines>,
}

impl Guest for Sides {
    fn borrow(&self, address: u64) -> *mut u8 {
        self.memory.find(address).unwrap_or_else(|| self.area.borrow(address))
    }

    fn give_back(&self, address: u64) {
        self.area.give_back(address);
    }

    fn advance(&self, timeline: u64, steps: u32) {
        self.timelines.advance(timeline, steps);
    }
}

/// A renderer that draws nothing and writes down what it is asked.
#[cfg(test)]
pub mod test {
    use std::sync::Mutex;

    use super::shared::{Area, Stage};
    use super::{Arc, CHANNEL_SIZE, Channel, File, Guest, Instant, Pages, Renderer, Result, Sides, fences::Timelines};
    use crate::memory::GuestMemory;

    #[derive(Default)]
    pub struct Notes(Arc<Mutex<Vec<String>>>);

    impl Notes {
        fn note(&self, text: String) {
            self.0.lock().unwrap().push(text);
        }

        pub fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    struct Blank(Notes);

    impl Channel for Blank {
        fn resume(&self) {}

        fn go_on(&self) {}

        fn wake(&self) {
            self.0.note("wake".to_string());
        }

        fn pause(&self) {
            self.0.note("pause".to_string());
        }

        fn has_paused(&self, _: Instant) -> bool {
            true
        }

        fn save(&self) -> Vec<u8> {
            b"a thread".to_vec()
        }
    }

    impl Drop for Blank {
        fn drop(&mut self) {
            self.0.note("closed".to_string());
        }
    }

    impl Renderer for Notes {
        fn connect(&self, _: Arc<dyn Guest>) {}

        fn open_channel(&self, memory: Arc<Pages>, saved: Option<&[u8]>) -> Option<Arc<dyn Channel>> {
            assert_eq!(memory.size(), CHANNEL_SIZE);
            self.note(saved.map_or("open".to_string(), |saved| format!("open {}", String::from_utf8_lossy(saved))));
            Some(Arc::new(Blank(Notes(self.0.clone()))))
        }

        fn begin_program(&self) -> u64 {
            self.note("begin".to_string());
            7
        }

        fn end_program(&self, number: u64) {
            self.note(format!("end {number}"));
        }

        fn free_picture(&self, picture: u32) {
            self.note(format!("free {picture}"));
        }

        fn watch(&self, fence: u64, thread: u64, timeline: u64) {
            self.note(format!("watch {fence} {thread} {timeline}"));
        }

        fn save(&self, _: File) -> Result<Vec<u8>> {
            self.note("save".to_string());
            Ok(b"pictures".to_vec())
        }

        fn load(&self, saved: &[u8], _: File) -> Result<()> {
            self.note(format!("load {}", String::from_utf8_lossy(saved)));
            Ok(())
        }

        fn resume(&self) {
            self.note("resume".to_string());
        }
    }

    /// Shows nothing to anybody.
    struct Dark;

    impl Stage for Dark {
        unsafe fn show(&self, _: *mut u8, _: u64, _: u64) -> bool {
            false
        }

        fn hide(&self, _: u64, _: u64) {}
    }

    #[test]
    fn the_renderer_reads_what_lies_in_the_guests_own_memory() {
        let memory = GuestMemory::new(1 << 20).unwrap();
        memory.write(0x5000, b"letters").unwrap();
        let area = Arc::new(Area::new(1 << 34, Arc::new(Dark)));
        let sides = Sides { memory: memory.clone(), area, timelines: Arc::new(Timelines::new(Box::new(|_| {}))) };
        // SAFETY: there is memory at the first address, and the area answers the second with zeros.
        let (letters, nothing) = unsafe { (std::slice::from_raw_parts(sides.borrow(0x5000), 7), *sides.borrow(1 << 20)) };
        assert_eq!((letters, nothing), (&b"letters"[..], 0));
        sides.give_back(0x5000);
    }
}
