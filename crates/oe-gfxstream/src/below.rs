//! Our place between the library and the graphics card's driver.
//!
//! The library keeps the addresses of all the driver's functions that it uses. We put ours in the place of a few.
//!
//! A program may draw from a buffer that it has not put anything into. That is a mistake, but a phone goes on. A driver
//! for Windows may read from the address zero then, and that is the end of the whole machine. So every buffer gets a
//! little room when it is made, and keeps some if the program wants it to have none. The library does not know about
//! it. That a program reads behind the end does no harm.
//!
//! It copies the finished pictures of the screen out of the card's memory. That is not always [needed](crate::card).
//!
//! The library asks only once what the driver can do. If anything has gone wrong before, it takes the answer for
//! "nothing", and when it loads what was saved, something always may. So we forget about that first.

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::api::opengl;
use crate::{Error, card};
use crate::cpp::{is_named, mentions};

type Generate = unsafe extern "system" fn(i32, *mut u32);
type Fill = unsafe extern "system" fn(u32, isize, *const c_void, u32);
type GetInteger = unsafe extern "system" fn(u32, *mut i32);
type ReadPixels = unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut c_void);

/// The driver's own functions.
struct Driver {
    generate_buffers: Generate,
    fill_buffer: Fill,
    get_integer: GetInteger,
    read_pixels: ReadPixels,
}

/// Where the library keeps them. With each goes one of its functions for OpenGL ES that uses it: the place in the
/// table, and the name as its code has it.
const PLACES: [(usize, usize, &str); 4] = [
    (0x153ECE0, 204, "glTestHostDriverPerformance"),
    (0x153EC10, 204, "glTestHostDriverPerformance"),
    (0x153ED10, 195, "translator::gles2::glGetRenderbufferParameteriv"),
    (0x153ED90, 55, "translator::gles2::glReadPixels"),
];

const COPY_BUFFER: u32 = 0x8F37;
const NEVER_CHANGES: u32 = 0x88E4;
/// Asks how many things the driver can do beyond the usual ones.
const EXTENSIONS: u32 = 0x821D;

static ROOM: [u8; 64] = [0; 64];
static DRIVER: OnceLock<Driver> = OnceLock::new();

/// Puts our functions in the place of the driver's.
///
/// # Safety
/// The table is the library's for OpenGL ES 2 and 3, and `module` is the library. No channel is open.
pub unsafe fn slip_in(gles: *const usize, module: usize) -> Result<(), Error> {
    let places = PLACES.map(|(place, ..)| (module + place) as *mut usize);
    // SAFETY: as the caller promises. A library that has functions of these names, which use these places, is the one
    // we know.
    unsafe {
        let is_known = PLACES.iter().zip(places).all(|((_, user, name), place)| {
            let user = gles.add(*user).read();
            is_named(user, name, module) && mentions(user, place as usize, module) && place.read() != 0
        });
        if !is_known {
            return Err(Error::Unknown("place for the driver's functions"));
        }
        let [generate, fill, get, read] = places.map(|place| place.read());
        DRIVER.get_or_init(|| Driver {
            generate_buffers: std::mem::transmute::<usize, Generate>(generate),
            fill_buffer: std::mem::transmute::<usize, Fill>(fill),
            get_integer: std::mem::transmute::<usize, GetInteger>(get),
            read_pixels: std::mem::transmute::<usize, ReadPixels>(read),
        });
        let ours = [generate_buffers as *const (), fill_buffer as *const (), get_integer as *const (), read_pixels as *const ()];
        places.iter().zip(ours).for_each(|(place, ours)| place.write(ours as usize));
    }
    Ok(())
}

fn driver() -> &'static Driver {
    DRIVER.get().expect("the driver's own functions are kept first")
}

// What is unsafe below is only to pass on what the caller vouches for.

unsafe extern "system" fn generate_buffers(count: i32, buffers: *mut u32) {
    unsafe {
        (driver().generate_buffers)(count, buffers);
        let Some(others) = opengl::driver() else { return };
        if count > 0 && !buffers.is_null() {
            // The question for the buffer that things are copied to has the same number as the place for it.
            let mut before = 0;
            (driver().get_integer)(COPY_BUFFER, &mut before);
            for buffer in std::slice::from_raw_parts(buffers, count as usize) {
                (others.bind_buffer)(COPY_BUFFER, *buffer);
                fill_buffer(COPY_BUFFER, 0, std::ptr::null(), NEVER_CHANGES);
            }
            (others.bind_buffer)(COPY_BUFFER, before as u32);
        }
    }
}

unsafe extern "system" fn fill_buffer(target: u32, size: isize, data: *const c_void, usage: u32) {
    let (size, data) = if size == 0 { (ROOM.len() as isize, ROOM.as_ptr().cast()) } else { (size, data) };
    unsafe {
        (driver().fill_buffer)(target, size, data, usage);
        card::note_buffer(target, size, driver().get_integer);
    }
}

unsafe extern "system" fn read_pixels(x: i32, y: i32, width: i32, height: i32, format: u32, kind: u32, to: *mut c_void) {
    // Into a buffer, `to` is how far into it.
    unsafe {
        if !(to.is_null() && card::keep([x, y, width, height], format)) {
            (driver().read_pixels)(x, y, width, height, format, kind, to);
        }
    }
}

unsafe extern "system" fn get_integer(question: u32, answer: *mut i32) {
    unsafe {
        if question == EXTENSIONS
            && let Some(others) = opengl::driver()
        {
            const MANY: usize = 100;
            (0..MANY).any(|_| (others.get_error)() == 0);
        }
        (driver().get_integer)(question, answer);
    }
}
