//! Google's `gfxstream` behind a safe interface: it turns Android's drawing commands into the PC's.
//!
//! The library is a file of its own that is found while the program runs. For now it is the one that comes
//! with Google's emulator; later it will be our own build. Its plain C interface does nearly everything here.
//! What is only on its C++ side is reached by [`hooks`] and [`screen`].
#![cfg(windows)]

mod api;
mod hooks;
mod screen;

use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use api::{Api, Blob, Command, Message, Parameter, parameter};
pub use hooks::Guest;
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
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(path) => write!(f, "there is no graphics library at {}", path.display()),
            Self::Load(error) => write!(f, "the graphics library cannot be loaded: {error}"),
            Self::Unknown(what) => write!(f, "this version of the graphics library is not known: no {what}"),
            Self::Refused(what, number) => write!(f, "the graphics library refused to {what} ({number})"),
            Self::Twice => f.write_str("the graphics library is already in use"),
        }
    }
}

impl std::error::Error for Error {}

/// How the library is to work, one bit each: threads wait for each other's drawing, and OpenGL ES comes from
/// the PC's own OpenGL driver.
const FLAGS: u64 = 1 << 1 | 1 << 4;

/// What is switched on and off, against what the library would do for a guest with a `virtio` graphics card.
const FEATURES: &CStr = c"GlDma:enabled,GlDma2:enabled,GlAsyncSwap:enabled,RefCountPipe:enabled,\
HostComposition:enabled,GlDirectMem:disabled,VirtioGpuNativeSync:disabled,VirtioGpuNext:disabled,\
VirtioGpuFenceContexts:disabled";

/// The library, ready to draw. It never goes away again before the program ends.
pub struct Library {
    api: Api,
    hooks: hooks::Hooks,
    /// Its lists are not made for several threads, so only one calls it at a time.
    calls: Mutex<()>,
    last_number: AtomicU32,
}

impl Library {
    /// Starts the library of the emulator in `folder`, for a screen of this size.
    pub fn start(folder: &Path, width: u32, height: u32) -> Result<Arc<Self>, Error> {
        static STARTED: AtomicBool = AtomicBool::new(false);
        let libraries = folder.join("lib64");
        let file = libraries.join("libgfxstream_backend.dll");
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
        Ok(Arc::new(Self { api, hooks, calls: Mutex::new(()), last_number: AtomicU32::new(0) }))
    }

    /// Says where the guest's side is. Only the first time counts.
    pub fn connect(&self, guest: Guest) {
        hooks::connect(guest);
    }

    /// Has every picture that the guest shows handed to `screen`, which has this size.
    pub fn show_on(&self, size: (u32, u32), density: u32, screen: Box<dyn Screen>) -> Result<(), Error> {
        let _call = self.call();
        screen::start(&self.api, &self.hooks, size, density, screen)
    }

    fn call(&self) -> MutexGuard<'_, ()> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn new_number(&self) -> u32 {
        self.last_number.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Opens a channel for the drawing commands of one thread in the guest.
    pub fn open_channel(self: &Arc<Self>) -> Result<Channel, Error> {
        let number = self.new_number();
        let refused = |what, result| if result == 0 { Ok(()) } else { Err(Error::Refused(what, result)) };
        let _call = self.call();
        let api = &self.api;
        // SAFETY: the name lives through the call, and nobody else has the number.
        refused("open a channel", unsafe { (api.stream_renderer_context_create)(number, 5, c"guest".as_ptr(), 0) })?;
        // From here on, dropping it takes everything back.
        let mut channel = Channel { library: self.clone(), number, memory: std::ptr::null_mut(), size: 0 };
        let made = (|| {
            // Memory of the library's own, for both sides.
            const FROM_HOST: u32 = 2;
            const CAN_BE_MAPPED: u32 = 1;
            let blob = Blob { memory: FROM_HOST, flags: CAN_BE_MAPPED, id: 0, size: CHANNEL_SIZE };
            let none = std::ptr::null();
            // SAFETY: `blob` lives through the call; there is no list of pieces and no handle.
            let result = unsafe { (api.stream_renderer_create_blob)(number, number, &blob, none, 0, none) };
            refused("make memory for a channel", result)?;
            let mut memory = std::ptr::null_mut();
            // SAFETY: both numbers exist, and the two results are written to variables of the right types.
            let result = unsafe {
                (api.stream_renderer_ctx_attach_resource)(number as i32, number as i32);
                (api.stream_renderer_resource_map)(number, &mut memory, &mut channel.size)
            };
            channel.memory = memory.cast();
            refused("show a channel's memory", result)?;
            if channel.memory.is_null() || channel.size != CHANNEL_SIZE {
                return Err(Error::Unknown("memory for a channel"));
            }
            refused("listen to a channel", self.command(number, command::LISTEN))
        })();
        drop(_call);
        made.map(|()| channel)
    }

    /// Sends a command about a channel. The caller has the lock.
    fn command(&self, number: u32, what: u32) -> i32 {
        let mut words = [what, number];
        let mut command = Command {
            context: number,
            size: size_of_val(&words) as u32,
            words: words.as_mut_ptr(),
            fence_count: 0,
            fences: std::ptr::null_mut(),
        };
        // SAFETY: the command and its words live through the call.
        unsafe { (self.api.stream_renderer_submit_cmd)(&mut command) }
    }

    /// Gives a program in the guest its number.
    pub fn begin_program(&self) -> u32 {
        let number = self.new_number();
        let _call = self.call();
        // SAFETY: as in `open_channel`. If it fails, the number stands for nothing, and nothing is kept under it.
        unsafe { (self.api.stream_renderer_context_create)(number, 7, c"program".as_ptr(), 0) };
        number
    }

    /// Frees what a program in the guest has left behind.
    pub fn end_program(&self, number: u32) {
        let _call = self.call();
        // SAFETY: the library ignores numbers it does not know.
        unsafe { (self.api.stream_renderer_context_destroy)(number) };
    }

    /// Frees a picture that nobody in the guest uses any more.
    pub fn free_picture(&self, picture: u32) {
        self.hooks.free_picture(picture);
    }

    /// Watches for `fence`, a moment in the drawing of `thread`, and then moves `timeline` on by one.
    pub fn watch(&self, fence: u64, thread: u64, timeline: u64) {
        hooks::watch(fence, thread, timeline);
    }
}

/// What a channel's memory holds: three pages of rings, which say what is where, and a buffer of 1 MB.
const CHANNEL_SIZE: u64 = 3 * 4096 + (1 << 20);

/// What a command about a channel says.
mod command {
    pub const LISTEN: u32 = 0x1001;
    pub const WAKE: u32 = 0x1002;
}

/// A channel for drawing commands. Dropping it closes it.
pub struct Channel {
    library: Arc<Library>,
    number: u32,
    memory: *mut u8,
    size: u64,
}

// SAFETY: the memory is only handed on by address, and the library may be called from any thread.
unsafe impl Send for Channel {}

impl Channel {
    /// The memory the commands go through. It goes away with the channel.
    pub fn memory(&self) -> (*mut u8, u64) {
        (self.memory, self.size)
    }

    /// Wakes the library's thread, because there are new commands.
    pub fn wake(&self) {
        let _call = self.library.call();
        self.library.command(self.number, command::WAKE);
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let _call = self.library.call();
        let (api, number) = (&self.library.api, self.number);
        // SAFETY: the library ignores what it does not know, as after an opening that failed halfway.
        unsafe {
            (api.stream_renderer_ctx_detach_resource)(number as i32, number as i32);
            (api.stream_renderer_resource_unref)(number);
            (api.stream_renderer_context_destroy)(number);
        }
    }
}

/// Passes on what the library complains about.
unsafe extern "C" fn log(_: *mut c_void, message: *const Message) {
    const WARNING: u32 = 2;
    // SAFETY: the library hands over one message, whose text ends in a zero.
    unsafe {
        if (*message).kind <= WARNING && !(*message).text.is_null() {
            eprintln!("gfxstream: {}", CStr::from_ptr((*message).text).to_string_lossy().trim());
        }
    }
}
