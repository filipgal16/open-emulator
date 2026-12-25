//! Textures of the kinds that the library leaves out of a save.
//!
//! One kind has several samples for each dot, for smooth edges. What it shows is lost, but programs draw that anew
//! for every picture. The other shows what is in a buffer, and that is still there.

use crate::gles::{Theirs, theirs};
use crate::notes::{self, bound, note};

pub const WITH_SAMPLES: u32 = 0x9100;
const OF_BUFFER: u32 = 0x8C2A;
const FIRST_UNIT: u32 = 0x84C0;
const UNIT: u32 = 0x84E0;

// What is unsafe below is only to pass on what the caller vouches for.

/// The texture of a kind that is in use.
///
/// # Safety
/// The thread has a context.
pub unsafe fn in_use(target: u32) -> u32 {
    const QUESTIONS: [(u32, u32); 7] =
        [(0x0DE1, 0x8069), (0x806F, 0x806A), (0x8513, 0x8514), (0x8C1A, 0x8C1D), (0x9009, 0x900A), (WITH_SAMPLES, 0x9104), (OF_BUFFER, 0x8C2C)];
    QUESTIONS.iter().find(|question| question.0 == target).map_or(0, |question| unsafe { bound(question.1) })
}

/// Does something with another texture in use.
///
/// # Safety
/// As above.
pub unsafe fn with(theirs: &Theirs, target: u32, texture: u32, act: impl FnOnce()) {
    unsafe {
        let before = in_use(target);
        (theirs.bind_texture)(target, texture);
        act();
        (theirs.bind_texture)(target, before);
    }
}

pub unsafe extern "C" fn bind(target: u32, texture: u32) {
    unsafe {
        (theirs().bind_texture)(target, texture);
        if target == WITH_SAMPLES || target == OF_BUFFER {
            note([notes::UNIT, bound(UNIT) - FIRST_UNIT, target], [texture]);
        }
    }
}

pub unsafe extern "C" fn make_with_samples(target: u32, samples: i32, format: u32, width: i32, height: i32, is_fixed: u8) {
    unsafe {
        (theirs().make_with_samples)(target, samples, format, width, height, is_fixed);
        if target == WITH_SAMPLES {
            let said = [samples as u32, format, width as u32, height as u32, is_fixed.into()];
            note([notes::TEXTURE, in_use(target), target], said);
        }
    }
}

/// A size of zero stands for the whole buffer.
unsafe fn shows(format: u32, buffer: u32, start: isize, size: isize) {
    note([notes::TEXTURE, unsafe { in_use(OF_BUFFER) }, OF_BUFFER], [format, buffer, start as u32, size as u32]);
}

// Two extensions have the same functions.

pub unsafe extern "C" fn show_oes(target: u32, format: u32, buffer: u32) {
    unsafe {
        (theirs().show_oes)(target, format, buffer);
        shows(format, buffer, 0, 0);
    }
}

pub unsafe extern "C" fn show(target: u32, format: u32, buffer: u32) {
    unsafe {
        (theirs().show)(target, format, buffer);
        shows(format, buffer, 0, 0);
    }
}

pub unsafe extern "C" fn show_part_oes(target: u32, format: u32, buffer: u32, start: isize, size: isize) {
    unsafe {
        (theirs().show_part_oes)(target, format, buffer, start, size);
        shows(format, buffer, start, size);
    }
}

pub unsafe extern "C" fn show_part(target: u32, format: u32, buffer: u32, start: isize, size: isize) {
    unsafe {
        (theirs().show_part)(target, format, buffer, start, size);
        shows(format, buffer, start, size);
    }
}

pub unsafe extern "C" fn delete(count: i32, textures: *const u32) {
    unsafe {
        notes::forget(notes::TEXTURE, count, textures);
        notes::forget(notes::STENCIL_VIEW, count, textures);
        // They are no longer anywhere else either.
        [notes::UNIT, notes::IMAGE, notes::ATTACHMENT].iter().for_each(|kind| notes::forget_said(*kind, count, textures));
        (theirs().delete_textures)(count, textures);
    }
}

/// Makes a texture again.
///
/// # Safety
/// This was noted in the same context, or in one that it shares with.
pub unsafe fn make_again(theirs: &Theirs, texture: u32, target: u32, [a, b, c, d, e, _]: [u32; 6]) {
    unsafe {
        with(theirs, target, texture, || match (target, d) {
            (OF_BUFFER, 0) => (theirs.show)(target, a, b),
            (OF_BUFFER, _) => (theirs.show_part)(target, a, b, c as isize, d as isize),
            _ => (theirs.make_with_samples)(target, a as i32, b, c as i32, d as i32, e as u8),
        });
    }
}

/// Puts a texture into a unit again.
///
/// # Safety
/// This was noted in the same context.
pub unsafe fn bind_again(theirs: &Theirs, unit: u32, target: u32, texture: u32) {
    unsafe {
        let before = bound(UNIT);
        (theirs.activate)(FIRST_UNIT + unit);
        (theirs.bind_texture)(target, texture);
        (theirs.activate)(before);
    }
}
