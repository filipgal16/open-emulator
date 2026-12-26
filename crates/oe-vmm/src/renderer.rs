//! Google's `gfxstream` as the machine's renderer.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use oe_gfxstream::{Canvas, Corners, Error, Library, Screen};
use oe_win::pictures::{self, Maker};

use crate::goldfish::{CHANNEL_SIZE, Channel, Guest, Renderer};
use crate::memory::Pages;

#[derive(Clone)]
pub struct Gfxstream(Arc<Library>);

impl Gfxstream {
    /// The graphics library of the emulator in `folder`.
    pub fn file(folder: &Path) -> PathBuf {
        Library::file(folder)
    }

    /// Starts it, for a screen of this size.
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

    fn open_channel(&self, memory: Arc<Pages>, saved: Option<&[u8]>) -> Option<Arc<dyn Channel>> {
        const _: () = assert!(CHANNEL_SIZE == oe_gfxstream::CHANNEL_SIZE);
        assert_eq!(memory.size(), CHANNEL_SIZE);
        // SAFETY: there is as much memory as is needed, and `Drawing` keeps it for longer than the channel.
        match unsafe { self.0.open_channel(memory.start(), saved) } {
            Ok(channel) => Some(Arc::new(Drawing { channel, _memory: memory })),
            Err(error) => {
                say!("{error}");
                None
            }
        }
    }

    fn begin_program(&self) -> u64 {
        self.0.begin_program()
    }

    fn end_program(&self, number: u64) {
        self.0.end_program(number);
    }

    fn free_picture(&self, picture: u32) {
        self.0.free_picture(picture);
    }

    fn watch(&self, fence: u64, thread: u64, timeline: u64) {
        self.0.watch(fence, thread, timeline);
    }

    fn trouble(&self) -> Option<&'static str> {
        self.0.trouble()
    }

    fn save(&self, textures: File) -> io::Result<Vec<u8>> {
        self.0.save(textures).map_err(io::Error::other)
    }

    fn load(&self, saved: &[u8], textures: File) -> io::Result<()> {
        self.0.load(saved, textures).map_err(io::Error::other)
    }

    fn resume(&self) {
        self.0.resume();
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

    fn canvas(&mut self) -> Box<dyn Canvas> {
        Box::new(OnCard(self.0.canvas()))
    }

    fn show_copy(&mut self, place: usize) -> bool {
        self.0.finish_texture(place)
    }
}

struct OnCard(pictures::Canvas);

impl Canvas for OnCard {
    fn offer(&self, card: u64) {
        if card == 0 {
            note!("pictures do not stay on the graphics card");
        }
        self.0.offer(card);
    }

    fn is_wanted(&self) -> bool {
        self.0.is_wanted()
    }

    fn open(&mut self) -> Option<[*mut c_void; 2]> {
        self.0.open().map_err(|error| note!("Direct3D 11 does not work: {error}")).ok()
    }

    fn corners(&self) -> Option<Corners> {
        self.0.corners().map_err(|error| note!("Direct3D 11 does not say what it sees: {error}")).ok()
    }

    fn copy(&mut self) -> Option<usize> {
        self.0.copy()
    }
}

/// A channel, and the memory it needs. They go in this order.
struct Drawing {
    channel: oe_gfxstream::Channel,
    _memory: Arc<Pages>,
}

impl Channel for Drawing {
    fn wake(&self) {
        self.channel.wake();
    }

    fn pause(&self) {
        self.channel.pause();
    }

    fn go_on(&self) {
        self.channel.go_on();
    }

    fn resume(&self) {
        self.channel.resume();
    }

    fn has_paused(&self, end: Instant) -> bool {
        self.channel.has_paused(end)
    }

    fn save(&self) -> Vec<u8> {
        self.channel.save()
    }
}
