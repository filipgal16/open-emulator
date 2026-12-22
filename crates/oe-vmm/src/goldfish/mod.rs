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

use std::sync::Arc;

/// Draws what the guest asks for. Any thread may call it.
pub trait Renderer: Send + Sync {
    /// Says where the guest's side is. Called once, before the guest runs.
    fn connect(&self, guest: Arc<dyn Guest>);
    /// Opens a channel for drawing commands. Every thread in the guest that draws has one.
    fn open_channel(&self) -> Option<Box<dyn Channel>>;
    /// Gives a program in the guest its number. What the program makes is kept under it.
    fn begin_program(&self) -> u64;
    /// The program has ended, and what it made can go.
    fn end_program(&self, number: u64);
    /// Nobody in the guest uses this picture any more.
    fn free_picture(&self, picture: u32);
    /// Watches for `fence`, a moment in the drawing of `thread`. When it has come, `timeline`
    /// [advances](Guest::advance) by one.
    fn watch(&self, fence: u64, thread: u64, timeline: u64);
}

/// A channel for drawing commands. Dropping it closes it.
pub trait Channel: Send {
    /// The memory the commands go through: where it lies in this process, and its size in whole pages.
    fn memory(&self) -> (*mut u8, u64);
    /// The guest has written something while the renderer slept.
    fn wake(&self);
}

/// The guest's side, for the renderer's threads.
pub trait Guest: Send + Sync {
    /// Finds pixels in shared memory by the guest's address. They stay until they are
    /// [given back](Guest::give_back), even if the guest frees them meanwhile.
    fn borrow(&self, address: u64) -> *mut u8;
    fn give_back(&self, address: u64);
    /// Moves one of Android's timelines on: what it waited for has happened.
    fn advance(&self, timeline: u64, steps: u32);
}

/// The guest's side as the devices make it up.
pub struct Sides {
    pub area: Arc<shared::Area>,
    pub timelines: Arc<fences::Timelines>,
}

impl Guest for Sides {
    fn borrow(&self, address: u64) -> *mut u8 {
        self.area.borrow(address)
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

    use super::{Arc, Channel, Guest, Renderer};
    use crate::memory::Pages;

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

    struct Blank(Pages, Notes);

    impl Channel for Blank {
        fn memory(&self) -> (*mut u8, u64) {
            (self.0.start(), self.0.size())
        }

        fn wake(&self) {
            self.1.note("wake".to_string());
        }
    }

    impl Drop for Blank {
        fn drop(&mut self) {
            self.1.note("closed".to_string());
        }
    }

    impl Renderer for Notes {
        fn connect(&self, _: Arc<dyn Guest>) {}

        fn open_channel(&self) -> Option<Box<dyn Channel>> {
            self.note("open".to_string());
            Some(Box::new(Blank(Pages::new(259 * 4096)?, Notes(self.0.clone()))))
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
    }
}
