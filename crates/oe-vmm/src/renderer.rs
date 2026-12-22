//! Google's `gfxstream` as the machine's renderer.

use std::path::Path;
use std::sync::Arc;

use oe_gfxstream::{Error, Library, Screen};
use oe_win::pictures::Maker;

use crate::goldfish::{self, Channel, Guest, Renderer};

#[derive(Clone)]
pub struct Gfxstream(Arc<Library>);

impl Gfxstream {
    /// Starts the graphics library of the emulator in `folder`, for a screen of this size.
    pub fn start(folder: &Path, (width, height): (u32, u32)) -> Result<Self, Error> {
        Library::start(folder, width, height).map(Self)
    }

    /// Puts every picture of Android's screen where another program can see it.
    pub fn show_on(&self, size: (u32, u32), density: u32, pictures: Maker) -> Result<(), Error> {
        self.0.show_on(size, density, Box::new(Shared(pictures)))
    }
}

impl Renderer for Gfxstream {
    fn connect(&self, guest: Arc<dyn Guest>) {
        let (borrow, give_back, advance) = (guest.clone(), guest.clone(), guest);
        self.0.connect(oe_gfxstream::Guest {
            borrow: Box::new(move |address| borrow.borrow(address)),
            give_back: Box::new(move |address| give_back.give_back(address)),
            advance: Box::new(move |timeline, steps| advance.advance(timeline, steps)),
        });
    }

    fn open_channel(&self) -> Option<Box<dyn Channel>> {
        match self.0.open_channel() {
            Ok(channel) => Some(Box::new(channel)),
            Err(error) => {
                eprintln!("open-vmm: {error}");
                None
            }
        }
    }

    fn begin_program(&self) -> u64 {
        self.0.begin_program().into()
    }

    fn end_program(&self, number: u64) {
        self.0.end_program(number as u32);
    }

    fn free_picture(&self, picture: u32) {
        self.0.free_picture(picture);
    }

    fn watch(&self, fence: u64, thread: u64, timeline: u64) {
        self.0.watch(fence, thread, timeline);
    }
}

struct Shared(Maker);

impl Screen for Shared {
    fn place(&mut self) -> &mut [u8] {
        self.0.place()
    }

    fn show(&mut self) {
        self.0.finish();
    }
}

impl goldfish::Channel for oe_gfxstream::Channel {
    fn memory(&self) -> (*mut u8, u64) {
        self.memory()
    }

    fn wake(&self) {
        self.wake();
    }
}
