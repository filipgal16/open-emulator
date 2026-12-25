//! The table of the library's class `Renderer`. An object of it has the channels, whatever programs have made,
//! and the screen, and it can save all of that.

use std::ffi::c_void;

use crate::channel::Info;
use crate::cpp::{Known, Object, Other, Shared, Text};
use crate::saving::{Loader, Saver, Stream};

pub type Renderer = Known<Table>;

type This = *mut Object<Table>;

/// A channel, as the library knows it.
pub type Consumer = *mut c_void;

/// Called with an address that was given along, and then with things about the picture, which we do not need.
pub type Posted = unsafe extern "C" fn(*mut c_void, u32, i32, i32, i32, i32, i32, *mut u8);
pub type Read = unsafe extern "C" fn(*mut u8, u32, u32);
pub type Flush = unsafe extern "C" fn(i32);

/// The order is that of the library's `Renderer.h`.
#[repr(C)]
pub struct Table {
    pipe_channel: Other,
    /// With what was saved of the channel, or nothing.
    pub open_channel: unsafe extern "C" fn(This, *const Info, *mut Stream) -> Consumer,
    /// Waits until the channel's thread has ended.
    pub close_channel: unsafe extern "C" fn(This, Consumer),
    /// Says that the channel's thread is going to be told to pause.
    pub pause_channel: unsafe extern "C" fn(This, Consumer),
    /// Waits until the thread has paused.
    pub save_channel: unsafe extern "C" fn(This, Consumer, *mut Stream),
    /// Waits as well, and has it go on.
    pub resume_channel: unsafe extern "C" fn(This, Consumer),
    /// Has the thread of a channel that was loaded wait for `resume`.
    pub hold_channel: unsafe extern "C" fn(This, Consumer),
    more_of_channels: Other,
    /// Puts the names of the graphics card's maker, of the card, and of its driver into the first three.
    pub card: unsafe extern "C" fn(This, *mut [Text; 8]) -> *mut [Text; 8],
    card_for_vulkan: Other,
    pub call_with_pictures: unsafe extern "C" fn(This, Posted, *const c_void, bool, u32),
    listeners: [Other; 2],
    pub reads_ahead: unsafe extern "C" fn(This) -> bool,
    pub reader: unsafe extern "C" fn(This) -> Read,
    pub flusher: unsafe extern "C" fn(This) -> Flush,
    window: [Other; 10],
    pub set_display: unsafe extern "C" fn(This, u32, i32, i32, u32, u32, u32, bool) -> i32,
    display_picture: Other,
    pub begin_program: unsafe extern "C" fn(This, u64),
    /// Frees what the program has made, on a thread of the library's.
    pub end_program: unsafe extern "C" fn(This, u64),
    end: [Other; 4],
    /// Waits until everything that has ended is freed.
    pub pause: unsafe extern "C" fn(This) -> bool,
    pub resume: unsafe extern "C" fn(This),
    pub save: unsafe extern "C" fn(This, *mut Stream, *const Shared<Saver>) -> bool,
    pub load: unsafe extern "C" fn(This, *mut Stream, *const Shared<Loader>) -> bool,
    screenshots: [Other; 2],
    pub before_loading: unsafe extern "C" fn(This),
    pub after_loading: unsafe extern "C" fn(This),
    displays: [Other; 3],
    /// The addresses of the functions of EGL.
    pub egl: unsafe extern "C" fn(This) -> *mut usize,
    /// The addresses of the functions of OpenGL ES 2 and 3.
    pub gles: unsafe extern "C" fn(This) -> *mut usize,
    skips: [Other; 2],
}
