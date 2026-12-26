//! Google's `gfxstream` behind a safe interface: it turns Android's drawing commands into the PC's.
//!
//! The library is a file of its own that is found while the program runs. For now it is the one that comes
//! with Google's emulator; later it will be our own build. Its plain C interface only starts it here. Channels,
//! programs, the screen, and saving it all are on its C++ side, reached by [`hooks`] and [`renderer`].
#![cfg(windows)]

mod api;
mod arrays;
mod below;
mod card;
mod channel;
mod cpp;
mod fences;
mod gles;
mod hooks;
mod levels;
mod notes;
mod numbers;
mod queries;
mod renderer;
mod samplers;
mod saving;
mod screen;
mod textures;

use std::ffi::{CStr, c_void};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use api::{Api, Message, Parameter, parameter};
pub use card::{Canvas, Corners};
pub use channel::{CHANNEL_SIZE, Channel};
use cpp::Text;
pub use hooks::Guest;
use renderer::Renderer;
pub use screen::Screen;

/// Why the library cannot draw.
#[derive(Debug)]
pub enum Error {
    Missing(PathBuf),
    /// Windows could not load it.
    Load(std::io::Error),
    /// It lacks something that every version we know has.
    Unknown(&'static str),
    /// It refused, with this number.
    Refused(&'static str, i32),
    /// There can only be one in a program.
    Twice,
    /// What was drawn could not be written down or read back.
    File(std::io::Error),
    /// It was drawn with the first of these graphics cards, and here is the second.
    OtherCard(String, String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(path) => write!(f, "there is no graphics library at {}", path.display()),
            Self::Load(error) => write!(f, "the graphics library cannot be loaded: {error}"),
            Self::Unknown(what) => write!(f, "this version of the graphics library is not known: no {what}"),
            Self::Refused(what, number) => write!(f, "the graphics library refused to {what} ({number})"),
            Self::Twice => f.write_str("the graphics library is already in use"),
            Self::File(error) => write!(f, "what was drawn cannot be kept: {error}"),
            Self::OtherCard(old, new) => write!(f, "the graphics card or its driver has changed from {old} to {new}"),
        }
    }
}

impl std::error::Error for Error {}

/// How the library is to work, one bit each: threads wait for each other's drawing, and OpenGL ES comes from
/// the PC's own OpenGL driver.
const FLAGS: u64 = 1 << 1 | 1 << 4;

/// What is switched on and off, against what the library would do for a guest with a `virtio` graphics card.
///
/// With `GlDma2` a program that reads something back from the graphics card gets what was there before, because
/// Android does not wait. It would not even draw faster. Without `YuvCache` Android's own video decoders write past the
/// end of their memory and crash.
const FEATURES: &CStr = c"GlDma:enabled,GlDma2:disabled,GlAsyncSwap:enabled,RefCountPipe:enabled,YuvCache:enabled,\
HostComposition:enabled,GlDirectMem:disabled,VirtioGpuNativeSync:disabled,VirtioGpuNext:disabled,\
VirtioGpuFenceContexts:disabled";

/// The library, ready to draw. It never goes away again before the program ends.
pub struct Library {
    hooks: hooks::Hooks,
    renderer: Renderer,
    last_program: AtomicU64,
}

impl Library {
    /// The library's file in the folder of Google's emulator.
    pub fn file(folder: &Path) -> PathBuf {
        folder.join("lib64").join("libgfxstream_backend.dll")
    }

    /// Starts the library of the emulator in `folder`, for a screen of this size.
    pub fn start(folder: &Path, width: u32, height: u32) -> Result<Arc<Self>, Error> {
        static STARTED: AtomicBool = AtomicBool::new(false);
        let libraries = folder.join("lib64");
        let file = Self::file(folder);
        if !file.exists() {
            return Err(Error::Missing(file));
        }
        if STARTED.swap(true, Ordering::Relaxed) {
            return Err(Error::Twice);
        }
        // It looks for its helpers there, and crashes if it does not find them.
        let mut path = std::env::join_paths([&libraries, &libraries.join("vulkan")]).map_err(|_| Error::Missing(libraries))?;
        if let Some(old) = std::env::var_os("PATH") {
            path.push(";");
            path.push(old);
        }
        // SAFETY: on Windows every thread may do this at any time.
        unsafe { std::env::set_var("PATH", path) };
        let api = Api::load(&file)?;

        unsafe extern "C" fn fence_done(_: *mut c_void, _: *mut c_void) {}
        let parameters = [
            (parameter::USER_DATA, 0),
            (parameter::FLAGS, FLAGS),
            (parameter::FENCE_DONE, fence_done as *const () as u64),
            (parameter::WIDTH, width.into()),
            (parameter::HEIGHT, height.into()),
            (parameter::LOG, log as *const () as u64),
            (parameter::FEATURES, FEATURES.as_ptr() as u64),
        ]
        .map(|(key, value)| Parameter { key, value });
        // SAFETY: the parameters are what the library's header asks for, and live through the call.
        match unsafe { (api.stream_renderer_init)(parameters.as_ptr(), parameters.len() as u64) } {
            0 => {}
            number => return Err(Error::Refused("start", number)),
        }
        let hooks = hooks::Hooks::new(&api)?;
        let renderer = hooks.renderer(&api, width, height)?;
        // SAFETY: the tables are what they are said to be, and there is no channel yet.
        unsafe {
            let gles = (renderer.table.gles)(renderer.this);
            below::slip_in(gles, api.module)?;
            gles::slip_in((renderer.table.egl)(renderer.this), gles, api.module)?;
        }
        Ok(Arc::new(Self { hooks, renderer, last_program: AtomicU64::new(0) }))
    }

    /// Says where the guest's side is. Only the first time counts.
    pub fn connect(&self, guest: Guest) {
        hooks::connect(guest);
    }

    /// Has every picture that the guest shows handed to `screen`, which has this size.
    pub fn show_on(&self, size: (u32, u32), density: u32, screen: Box<dyn Screen>) -> Result<(), Error> {
        screen::start(self.renderer, size, density, screen)
    }

    /// Opens a channel for the drawing commands of one thread in the guest, or one that was
    /// [saved](Channel::save).
    ///
    /// # Safety
    /// There are [`CHANNEL_SIZE`] bytes at `memory`, on a whole page: zeros, or what was there when the channel
    /// was saved. They stay until the channel is dropped, and only the guest and the channel use them.
    pub unsafe fn open_channel(self: &Arc<Self>, memory: *mut u8, saved: Option<&[u8]>) -> Result<Channel, Error> {
        // SAFETY: passed on to the caller.
        unsafe { Channel::open(self.clone(), memory, saved) }
    }

    /// Gives a program in the guest its number.
    pub fn begin_program(&self) -> u64 {
        let number = self.last_program.fetch_add(1, Ordering::Relaxed) + 1;
        // SAFETY: nobody else has the number.
        unsafe { (self.renderer.table.begin_program)(self.renderer.this, number) };
        number
    }

    /// Frees what a program in the guest has left behind.
    pub fn end_program(&self, number: u64) {
        // SAFETY: the library ignores numbers it does not know.
        unsafe { (self.renderer.table.end_program)(self.renderer.this, number) };
    }

    /// Frees a picture that nobody in the guest uses any more.
    pub fn free_picture(&self, picture: u32) {
        self.hooks.free_picture(picture);
    }

    /// Watches for `fence`, a moment in the drawing of `thread`, and then moves `timeline` on by one.
    pub fn watch(&self, fence: u64, thread: u64, timeline: u64) {
        hooks::watch(fence, thread, timeline);
    }

    /// The graphics card and its driver.
    fn card(&self) -> String {
        let mut names = [Text::EMPTY; 8];
        // SAFETY: there is more room than it needs. The names are never freed, which is little for the once or twice
        // that this is called.
        unsafe {
            (self.renderer.table.card)(self.renderer.this, &mut names);
            names[..3].iter().map(|name| name.read()).collect::<Vec<_>>().join(", ")
        }
    }

    /// Why nothing can be saved, if that is known before.
    pub fn trouble(&self) -> Option<&'static str> {
        saving::trouble()
    }

    /// Writes down everything that programs have made: the textures to a file of their own, the rest to what is
    /// returned. Every channel has to have been [saved](Channel::save): until then, its thread might still draw.
    pub fn save(&self, textures: File) -> Result<Vec<u8>, Error> {
        let card = self.card();
        let mut saved = [&(card.len() as u32).to_le_bytes(), card.as_bytes()].concat();
        saved.extend(self.last_program.load(Ordering::Relaxed).to_le_bytes());
        saved.extend(fences::fences().write());
        saved.extend(queries::queries().write());
        saved.extend(saving::save(self.renderer, textures)?);
        Ok(saved)
    }

    /// Gets back what was saved. Then come the channels, and then [`resume`](Self::resume). The file of the
    /// textures must never change again.
    pub fn load(&self, saved: &[u8], textures: File) -> Result<(), Error> {
        let parts = || {
            let (size, saved) = saved.split_first_chunk()?;
            let (card, saved) = saved.split_at_checked(u32::from_le_bytes(*size) as usize)?;
            let (last_program, saved) = saved.split_first_chunk()?;
            Some((card, u64::from_le_bytes(*last_program), saved))
        };
        let damaged = || Error::Unknown("saved pictures");
        let (old, last_program, saved) = parts().ok_or_else(damaged)?;
        // Programs remember what the card can do, and how it wants things.
        let card = self.card();
        if old != card.as_bytes() {
            return Err(Error::OtherCard(String::from_utf8_lossy(old).into_owned(), card));
        }
        self.last_program.store(last_program, Ordering::Relaxed);
        let saved = fences::fences().read(saved).ok_or_else(damaged)?;
        let saved = queries::queries().read(saved).ok_or_else(damaged)?;
        saving::load(self.renderer, saved, textures)
    }

    /// Has everything go on that was loaded. Then the channels [do](Channel::resume).
    pub fn resume(&self) {
        saving::resume(self.renderer);
    }
}

/// Passes on what the library complains about.
unsafe extern "C" fn log(_: *mut c_void, message: *const Message) {
    const WARNING: u32 = 2;
    // SAFETY: the library hands over one message, whose text ends in a zero.
    unsafe {
        if (*message).kind <= WARNING && !(*message).text.is_null() {
            let text = CStr::from_ptr((*message).text).to_string_lossy();
            // `eprintln!` would end the machine if there is no room for the line.
            let _ = writeln!(std::io::stderr(), "gfxstream: {}", text.trim());
        }
    }
}
