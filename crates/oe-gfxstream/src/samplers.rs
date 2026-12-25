//! Samplers that survive a save.
//!
//! A sampler tells how a texture is read. The library saves only what was said to it number by number, and forgets
//! what came as a list. But nearly all lists have a single number.

use crate::gles::theirs;

/// The one thing that takes four.
const BORDER_COLOUR: u32 = 0x1004;

pub unsafe extern "C" fn set_from(sampler: u32, what: u32, value: *const i32) {
    // SAFETY: passed on to the caller, here and below.
    unsafe {
        match what {
            BORDER_COLOUR => (theirs().set_sampler_from)(sampler, what, value),
            _ => (theirs().set_sampler)(sampler, what, *value),
        }
    }
}

pub unsafe extern "C" fn set_to_from(sampler: u32, what: u32, value: *const f32) {
    // SAFETY: as above.
    unsafe {
        match what {
            BORDER_COLOUR => (theirs().set_sampler_to_from)(sampler, what, value),
            _ => (theirs().set_sampler_to)(sampler, what, *value),
        }
    }
}
