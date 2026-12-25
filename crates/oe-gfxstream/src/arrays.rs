//! Vertex arrays that never lack anything.
//!
//! A program tells the graphics card once how its corners lie in memory, and in which buffers they and their order
//! stand: a vertex array. It has places for the buffers, and each attribute of a corner is read from one of them.
//! Where a place has no buffer, the driver reads from the address zero, and that is the end of the whole machine. A
//! phone would go on. So no place is ever without one: a small buffer of ours stands in.
//!
//! The library saves what an array is told in the usual way, but brings the buffer with the order back only for the
//! one that was in use. And it forgets what an array is told apart: with the functions that name the layout, the place
//! and the buffer one by one.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::api::opengl::{self, Driver};
use crate::gles::{Theirs, theirs};
use crate::notes::{self, bound};

/// Whether any program has told anything apart. Hardly any does.
static IS_APART: AtomicBool = AtomicBool::new(false);
/// Our own buffer, by the driver's name for it. All contexts share their buffers there.
static SPARE: Mutex<u32> = Mutex::new(0);

const CORNER_BUFFER: u32 = 0x8892;
const INDEX_BUFFER: u32 = 0x8893;
const BOUND_CORNER_BUFFER: u32 = 0x8894;
const BOUND_INDEX_BUFFER: u32 = 0x8895;
const BOUND_ARRAY: u32 = 0x85B5;
pub const MOST_ATTRIBUTES: u32 = 0x8869;
const MOST_PLACES: u32 = 0x82DA;
/// Questions: which buffer an attribute has, which one a place has, where it starts there, and how far it is from one
/// corner to the next.
const BUFFER: u32 = 0x889F;
const BUFFER_AT: u32 = 0x8F4F;
const START_AT: u32 = 0x82D7;
const STEP_AT: u32 = 0x82D8;

/// Something in an array was told apart.
pub fn is_apart() {
    IS_APART.store(true, Ordering::Relaxed);
}

/// Gives every place without a buffer ours, in the array in use. Nothing else about the place may change: where a
/// program tells the driver the same about an attribute as before, it does not look at the rest again.
///
/// Older drivers let a program without an array of its own have its corners in its own memory. Then the place starts
/// at an address, and is left alone. No memory lies below 64 KB.
///
/// # Safety
/// The thread has a context, of at least OpenGL ES 2.
unsafe fn make_whole() {
    let Some(driver) = opengl::driver() else { return };
    // SAFETY: passed on to the caller. There is room for each answer, and any value can be read from our buffer.
    unsafe {
        let ask = |question| {
            let mut answer = 0;
            (driver.get_integer)(question, &mut answer);
            answer as u32
        };
        let is_own = ask(BOUND_ARRAY) != 0;
        match (driver.ask_place, driver.bind_corners) {
            (Some(ask_place), Some(bind)) => {
                for place in 0..ask(MOST_PLACES) {
                    let ask = |question| {
                        let mut answer = -1;
                        ask_place(question, place, &mut answer);
                        answer
                    };
                    if ask(BUFFER_AT) == 0 && (is_own || (0..1 << 16).contains(&ask(START_AT))) {
                        /// Drivers refuse more.
                        const STEP_MOST: i32 = 2048;
                        bind(place, spare(driver), ask(START_AT) as isize, ask(STEP_AT).min(STEP_MOST));
                    }
                }
            }
            // Drivers from before OpenGL 4.3 know no places: each attribute has its own buffer.
            _ if !is_own => {}
            _ => {
                let before = ask(BOUND_CORNER_BUFFER);
                for attribute in 0..ask(MOST_ATTRIBUTES) {
                    let mut buffer = -1;
                    (driver.ask_attribute)(attribute, BUFFER, &mut buffer);
                    if buffer == 0 {
                        const FLOAT: u32 = 0x1406;
                        (driver.bind_buffer)(CORNER_BUFFER, spare(driver));
                        (driver.set_pointer)(attribute, 4, FLOAT, 0, 0, std::ptr::null());
                    }
                }
                (driver.bind_buffer)(CORNER_BUFFER, before);
            }
        }
    }
}

/// A buffer that holds nothing but zeros. It has enough for most of what is ever drawn at once, and behind its end the
/// graphics card finds zeros too.
unsafe fn spare(driver: &Driver) -> u32 {
    const COPY_BUFFER: u32 = 0x8F37;
    const NEVER_CHANGES: u32 = 0x88E4;
    const SIZE: usize = 1 << 20;
    let mut spare = SPARE.lock().unwrap_or_else(PoisonError::into_inner);
    if *spare == 0 {
        let mut before = 0;
        // SAFETY: there is room for both numbers, and everything is as it was before in the end.
        unsafe {
            // The question for the buffer that things are copied to has the same number as the place for it.
            (driver.get_integer)(COPY_BUFFER, &mut before);
            (driver.generate_buffers)(1, &mut *spare);
            (driver.bind_buffer)(COPY_BUFFER, *spare);
            (driver.fill_buffer)(COPY_BUFFER, SIZE as isize, vec![0u8; SIZE].as_ptr().cast(), NEVER_CHANGES);
            (driver.bind_buffer)(COPY_BUFFER, before as u32);
        }
        // Other contexts see it only then.
        opengl::finish();
    }
    *spare
}

/// Does something with another array in use.
unsafe fn with(theirs: &Theirs, array: u32, act: impl FnOnce()) {
    // SAFETY: passed on to the caller, here and in all functions below: they get what the library's would get.
    unsafe {
        let before = bound(BOUND_ARRAY);
        (theirs.bind_array)(array);
        act();
        (theirs.bind_array)(before);
    }
}

/// Sees to an array of a context that is new or was loaded. Number 0 is there from the start.
///
/// # Safety
/// The thread has this context, of at least OpenGL ES 2.
pub unsafe fn bring_back(theirs: &Theirs, array: u32) {
    // SAFETY: as above.
    unsafe {
        with(theirs, array, || {
            // The library still knows the buffer with the order. So it is enough to say it again.
            (theirs.bind_buffer)(INDEX_BUFFER, bound(BOUND_INDEX_BUFFER));
            make_whole();
        });
    }
}

pub unsafe extern "C" fn generate(count: i32, arrays: *mut u32) {
    let theirs = theirs();
    // SAFETY: as above.
    unsafe {
        (theirs.generate_arrays)(count, arrays);
        if count > 0 && !arrays.is_null() {
            for array in std::slice::from_raw_parts(arrays, count as usize) {
                notes::note([notes::ARRAY, *array, 0], []);
                with(theirs, *array, || make_whole());
            }
        }
    }
}

pub unsafe extern "C" fn delete(count: i32, arrays: *const u32) {
    // SAFETY: as above.
    unsafe {
        [notes::ARRAY].iter().chain(&notes::ABOUT_ARRAYS).for_each(|kind| notes::forget(*kind, count, arrays));
        (theirs().delete_arrays)(count, arrays);
    }
}

/// The array in use loses its buffers when they are deleted, while all others keep them.
pub unsafe extern "C" fn delete_buffers(count: i32, buffers: *const u32) {
    // SAFETY: as above.
    unsafe {
        (theirs().delete_buffers)(count, buffers);
        make_whole();
    }
}

/// Notes something about the array in use that is told apart.
unsafe fn note(kind: u32, which: u32, said: [u32; 5]) {
    is_apart();
    // SAFETY: as above.
    notes::note([kind, unsafe { bound(BOUND_ARRAY) }, which], said);
}

/// How the values of an attribute lie in memory.
pub unsafe extern "C" fn set_layout(attribute: u32, size: i32, kind: u32, is_share: u8, start: u32) {
    // SAFETY: as above.
    unsafe {
        note(notes::LAYOUT, attribute, [size as u32, kind, is_share.into(), start, 0]);
        (theirs().set_layout)(attribute, size, kind, is_share, start);
    }
}

/// The same for whole numbers.
pub unsafe extern "C" fn set_whole_layout(attribute: u32, size: i32, kind: u32, start: u32) {
    // SAFETY: as above.
    unsafe {
        note(notes::LAYOUT, attribute, [size as u32, kind, 0, start, 1]);
        (theirs().set_whole_layout)(attribute, size, kind, start);
    }
}

/// From which place an attribute gets its values.
pub unsafe extern "C" fn set_place(attribute: u32, place: u32) {
    // SAFETY: as above.
    unsafe {
        note(notes::PLACE, attribute, [place, 0, 0, 0, 0]);
        (theirs().set_place)(attribute, place);
    }
}

/// Which buffer a place has.
pub unsafe extern "C" fn bind_corners(place: u32, buffer: u32, start: isize, step: i32) {
    // SAFETY: as above.
    unsafe {
        note(notes::CORNERS, place, [buffer, start as u32, step as u32, 0, 0]);
        bind_corners_or_ours(theirs(), place, buffer, start, step);
    }
}

unsafe fn bind_corners_or_ours(theirs: &Theirs, place: u32, buffer: u32, start: isize, step: i32) {
    // SAFETY: as above.
    unsafe {
        (theirs.bind_corners)(place, buffer, start, step);
        if (theirs.is_buffer)(buffer) == 0 {
            make_whole();
        }
    }
}

/// Tells an array again what was noted about it.
///
/// # Safety
/// It was noted in the same context.
pub unsafe fn tell_again(theirs: &Theirs, array: u32, kind: u32, which: u32, [a, b, c, d, e, _]: [u32; 6]) {
    // SAFETY: as above.
    unsafe {
        with(theirs, array, || match kind {
            notes::LAYOUT if e == 0 => (theirs.set_layout)(which, a as i32, b, c as u8, d),
            notes::LAYOUT => (theirs.set_whole_layout)(which, a as i32, b, d),
            notes::PLACE => (theirs.set_place)(which, a),
            _ => bind_corners_or_ours(theirs, which, a, b as isize, c as i32),
        });
    }
}

/// An attribute was told something in the usual way, which counts now.
unsafe fn is_usual(attribute: u32, kinds: &[u32]) {
    if IS_APART.load(Ordering::Relaxed) {
        // SAFETY: as above.
        let array = unsafe { bound(BOUND_ARRAY) };
        kinds.iter().for_each(|kind| notes::drop_note([*kind, array, attribute]));
    }
}

pub unsafe extern "C" fn set(attribute: u32, size: i32, kind: u32, is_share: u8, step: i32, start: *const c_void) {
    // SAFETY: as above.
    unsafe {
        (theirs().set)(attribute, size, kind, is_share, step, start);
        is_usual(attribute, &notes::ABOUT_ARRAYS);
    }
}

pub unsafe extern "C" fn set_whole(attribute: u32, size: i32, kind: u32, step: i32, start: *const c_void) {
    // SAFETY: as above.
    unsafe {
        (theirs().set_whole)(attribute, size, kind, step, start);
        is_usual(attribute, &notes::ABOUT_ARRAYS);
    }
}

/// The values may also be in the memory of the program, which then sends them along.
pub unsafe extern "C" fn set_to(attribute: u32, size: i32, kind: u32, is_share: u8, step: i32, data: *const c_void, length: i32) {
    // SAFETY: as above.
    unsafe {
        (theirs().set_to)(attribute, size, kind, is_share, step, data, length);
        is_usual(attribute, &notes::ABOUT_ARRAYS);
    }
}

pub unsafe extern "C" fn set_whole_to(attribute: u32, size: i32, kind: u32, step: i32, data: *const c_void, length: i32) {
    // SAFETY: as above.
    unsafe {
        (theirs().set_whole_to)(attribute, size, kind, step, data, length);
        is_usual(attribute, &notes::ABOUT_ARRAYS);
    }
}

/// For how many instances a value counts. This also gives the attribute its own place back.
pub unsafe extern "C" fn set_pace(attribute: u32, instances: u32) {
    // SAFETY: as above.
    unsafe {
        (theirs().set_pace)(attribute, instances);
        is_usual(attribute, &[notes::PLACE]);
    }
}
