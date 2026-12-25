//! The library's functions, as its header `virtio-gpu-gfxstream-renderer.h` declares them.

use std::ffi::{CStr, c_char};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::core::w;

use crate::Error;
use crate::cpp::Object;
use crate::hooks::Table;

/// One setting for the start. The numbers are the header's `STREAM_RENDERER_PARAM_`.
#[repr(C)]
pub struct Parameter {
    pub key: u64,
    pub value: u64,
}

pub mod parameter {
    pub const USER_DATA: u64 = 1;
    pub const FLAGS: u64 = 2;
    pub const FENCE_DONE: u64 = 3;
    pub const WIDTH: u64 = 4;
    pub const HEIGHT: u64 = 5;
    pub const LOG: u64 = 6;
    pub const FEATURES: u64 = 11;
}

#[repr(C)]
pub struct Message {
    /// 1 for an error, 2 for a warning, 3 and 4 for less.
    pub kind: u32,
    pub text: *const c_char,
}

macro_rules! functions {
    ($($name:ident($($argument:ty),*) $(-> $result:ty)?;)*) => {
        #[allow(non_snake_case)]
        pub struct Api {
            pub module: usize,
            $(pub $name: unsafe extern "C" fn($($argument),*) $(-> $result)?,)*
        }

        impl Api {
            /// Loads the library and finds its functions.
            pub fn load(file: &Path) -> Result<Self, Error> {
                let module = open(file)?;
                Ok(Self {
                    module: module as usize,
                    $($name: {
                        // SAFETY: the module is loaded and the name ends in a zero.
                        let address = unsafe { GetProcAddress(module, concat!(stringify!($name), "\0").as_ptr()) };
                        let address = address.ok_or(Error::Unknown(stringify!($name)))?;
                        // SAFETY: the signature is the one the library's header declares for this name.
                        unsafe {
                            std::mem::transmute::<
                                unsafe extern "system" fn() -> isize,
                                unsafe extern "C" fn($($argument),*) $(-> $result)?,
                            >(address)
                        }
                    },)*
                })
            }
        }
    };
}

functions! {
    stream_renderer_init(*const Parameter, u64) -> i32;
    initLibrary(*mut *mut Object<Table>) -> *mut *mut Object<Table>;
}

fn open(file: &Path) -> Result<HMODULE, Error> {
    let name: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the name ends in a zero. The library stays loaded for good.
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() { Err(Error::Load(std::io::Error::last_os_error())) } else { Ok(module) }
}

/// Windows' own OpenGL, through which the library draws.
pub mod opengl {
    use std::ffi::c_void;

    use super::*;

    type Finish = unsafe extern "system" fn();

    /// Sends off everything that this thread wants drawn, and waits for it. Without anything to draw on, it does
    /// nothing.
    pub fn finish() {
        static FINISH: OnceLock<Option<Finish>> = OnceLock::new();
        let finish = FINISH.get_or_init(|| {
            // SAFETY: both names end in a zero, and the library loaded this for good.
            let address = unsafe { GetProcAddress(GetModuleHandleW(w!("opengl32.dll")), c"glFinish".as_ptr().cast()) };
            // SAFETY: the signature is the one that every OpenGL header declares.
            address.map(|address| unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, Finish>(address) })
        });
        if let Some(finish) = finish {
            // SAFETY: any thread may call it at any time.
            unsafe { finish() };
        }
    }

    /// What we ask of the graphics card's driver itself, past the library.
    pub struct Driver {
        /// Gives an attribute one value for all corners.
        pub set_attribute: unsafe extern "system" fn(u32, *const [f32; 4]),
        pub ask_attribute: unsafe extern "system" fn(u32, u32, *mut i32),
        /// Has an attribute read from the buffer in use.
        pub set_pointer: unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void),
        pub get_integer: unsafe extern "system" fn(u32, *mut i32),
        pub get_error: unsafe extern "system" fn() -> u32,
        pub generate_buffers: unsafe extern "system" fn(i32, *mut u32),
        pub bind_buffer: unsafe extern "system" fn(u32, u32),
        pub fill_buffer: unsafe extern "system" fn(u32, isize, *const c_void, u32),
        /// These ask about one of the places that attributes read from, and give it a buffer. Older drivers have no
        /// such places.
        pub ask_place: Option<unsafe extern "system" fn(u32, u32, *mut i32)>,
        pub bind_corners: Option<unsafe extern "system" fn(u32, u32, isize, i32)>,
    }

    /// The driver's functions, for a thread that has a context: only then does Windows give them out.
    pub fn driver() -> Option<&'static Driver> {
        static DRIVER: OnceLock<Driver> = OnceLock::new();
        if DRIVER.get().is_none() {
            // SAFETY: the names end in a zero. The signatures are the ones that every OpenGL header declares. Some
            // drivers have small numbers instead of an address for what they do not know.
            let driver = unsafe {
                let windows = GetModuleHandleW(w!("opengl32.dll"));
                let get_integer = GetProcAddress(windows, c"glGetIntegerv".as_ptr().cast())?;
                let get_error = GetProcAddress(windows, c"glGetError".as_ptr().cast())?;
                let find = GetProcAddress(windows, c"wglGetProcAddress".as_ptr().cast())?;
                let find: unsafe extern "system" fn(*const c_char) -> isize = std::mem::transmute(find);
                let find = |name: &CStr| Some(find(name.as_ptr())).filter(|address| !(-1..=3).contains(address));
                Driver {
                    set_attribute: std::mem::transmute::<isize, unsafe extern "system" fn(u32, *const [f32; 4])>(find(c"glVertexAttrib4fv")?),
                    ask_attribute: std::mem::transmute::<isize, unsafe extern "system" fn(u32, u32, *mut i32)>(find(c"glGetVertexAttribiv")?),
                    set_pointer: std::mem::transmute::<isize, unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void)>(find(c"glVertexAttribPointer")?),
                    get_integer: std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(u32, *mut i32)>(get_integer),
                    get_error: std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn() -> u32>(get_error),
                    generate_buffers: std::mem::transmute::<isize, unsafe extern "system" fn(i32, *mut u32)>(find(c"glGenBuffers")?),
                    bind_buffer: std::mem::transmute::<isize, unsafe extern "system" fn(u32, u32)>(find(c"glBindBuffer")?),
                    fill_buffer: std::mem::transmute::<isize, unsafe extern "system" fn(u32, isize, *const c_void, u32)>(find(c"glBufferData")?),
                    ask_place: find(c"glGetIntegeri_v")
                        .map(|address| std::mem::transmute::<isize, unsafe extern "system" fn(u32, u32, *mut i32)>(address)),
                    bind_corners: find(c"glBindVertexBuffer")
                        .map(|address| std::mem::transmute::<isize, unsafe extern "system" fn(u32, u32, isize, i32)>(address)),
                }
            };
            return Some(DRIVER.get_or_init(|| driver));
        }
        DRIVER.get()
    }
}
