//! Fences that survive a save.
//!
//! A program sets a fence to learn when everything before it is drawn. The library forgets them all in a save, and
//! most programs end when a fence is unknown. A fence from before a save is simply one that is done.

use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::gles::theirs;
use crate::numbers::{Numbers, Thing};

static FENCES: Mutex<Numbers> = Mutex::new(Numbers::new());

pub fn fences() -> MutexGuard<'static, Numbers> {
    FENCES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The numbers of OpenGL ES for questions about a fence, and the answers for one that is done.
const ANSWERS: [(u32, i32); 3] = [(0x9112, 0x9116), (0x9113, 0x9117), (0x9114, 0x9119)];
const WAS_DONE: u32 = 0x911A;

pub unsafe extern "C" fn set(condition: u32, flags: u32) -> u64 {
    // SAFETY: passed on to the caller, here and in all functions below: they get what the library's would get.
    match unsafe { (theirs().set_fence)(condition, flags) } {
        0 => 0,
        fence => fences().add(fence),
    }
}

/// Has the program wait.
pub unsafe extern "C" fn wait(number: u64, flags: u32, time: u64) -> u32 {
    let fence = fences().get(number);
    match fence {
        // SAFETY: as above.
        Thing::Known(fence) => unsafe { (theirs().wait)(fence, flags, time) },
        Thing::Old => WAS_DONE,
    }
}

/// Has the graphics card wait, and not the program.
pub unsafe extern "C" fn wait_later(number: u64, flags: u32, time: u64) {
    let fence = fences().get(number);
    if let Thing::Known(fence) = fence {
        // SAFETY: as above.
        unsafe { (theirs().wait_later)(fence, flags, time) };
    }
}

pub unsafe extern "C" fn delete(number: u64) {
    let fence = fences().remove(number);
    if let Some(fence) = fence {
        // SAFETY: as above.
        unsafe { (theirs().delete_fence)(fence) };
    }
}

pub unsafe extern "C" fn is_fence(number: u64) -> u8 {
    let fence = fences().get(number);
    match fence {
        // SAFETY: as above.
        Thing::Known(fence) => unsafe { (theirs().is_fence)(fence) },
        Thing::Old => 1,
    }
}

pub unsafe extern "C" fn ask(number: u64, question: u32, room: i32, size: *mut i32, answer: *mut i32) {
    let fence = fences().get(number);
    // SAFETY: as above. There is room for one answer, and for its size, unless the address is zero.
    unsafe {
        if let Thing::Known(fence) = fence {
            (theirs().ask_fence)(fence, question, room, size, answer);
            return;
        }
        if room > 0 && !answer.is_null() {
            answer.write(ANSWERS.iter().find(|known| known.0 == question).map_or(0, |known| known.1));
        }
        if !size.is_null() {
            size.write(1);
        }
    }
}
