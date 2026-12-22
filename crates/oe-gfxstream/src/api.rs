//! The library's functions, as its header `virtio-gpu-gfxstream-renderer.h` declares them.

use std::ffi::{c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::Error;
use crate::hooks::Object;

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

#[repr(C)]
pub struct Blob {
    pub memory: u32,
    pub flags: u32,
    pub id: u64,
    pub size: u64,
}

#[repr(C)]
pub struct Command {
    pub context: u32,
    /// In bytes.
    pub size: u32,
    pub words: *mut u32,
    pub fence_count: u32,
    pub fences: *mut c_void,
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
    stream_renderer_context_create(u32, u32, *const c_char, u32) -> i32;
    stream_renderer_context_destroy(u32);
    stream_renderer_create_blob(u32, u32, *const Blob, *const c_void, u32, *const c_void) -> i32;
    stream_renderer_ctx_attach_resource(i32, i32);
    stream_renderer_ctx_detach_resource(i32, i32);
    stream_renderer_resource_map(u32, *mut *mut c_void, *mut u64) -> i32;
    stream_renderer_resource_unref(u32);
    stream_renderer_submit_cmd(*mut Command) -> i32;
    initLibrary(*mut *mut Object) -> *mut *mut Object;
}

fn open(file: &Path) -> Result<HMODULE, Error> {
    let name: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the name ends in a zero. The library stays loaded for good.
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() { Err(Error::Load(std::io::Error::last_os_error())) } else { Ok(module) }
}
