//! Textures that keep their levels over a save.
//!
//! A program can ask for a texture with just so many levels, and then draw into them. The library saves only as many
//! as it has seen data for, and forgets that there were never meant to be more: such a texture is black afterwards.
//! So we tell it both right when the texture is made.

use crate::gles::{Theirs, theirs};
use crate::{notes, textures};

const CUBE: u32 = 0x8513;
const SIDE_OF_CUBE: u32 = 0x8515;
const SPACE: u32 = 0x806F;
const LAST_LEVEL: u32 = 0x813D;
const FIXED_LEVELS: u32 = 0x82DF;
const STENCIL_VIEW: u32 = 0x90EA;
const BOUND_UPLOAD_BUFFER: u32 = 0x88EF;

/// A kind of data that can be uploaded to a texture with this format inside. There is none for packed formats, but
/// nobody can draw into those either.
fn data_for(inside: u32) -> Option<(u32, u32)> {
    match inside {
        // Depth, also with a stencil.
        0x81A5..=0x81A7 | 0x8CAC => Some((0x1902, 0x1405)),
        0x88F0 | 0x8CAD => Some((0x84F9, 0x84FA)),
        // Whole numbers.
        0x8231..=0x823C | 0x8D70..=0x8D8F | 0x906F => Some((0x8D99, 0x1401)),
        // Packed: ETC, ASTC, S3 and BPTC.
        0x9270..=0x9279 | 0x93B0..=0x93DD | 0x83F0..=0x83F3 | 0x8C4C..=0x8C4F | 0x8E8C..=0x8E8F => None,
        _ => Some((0x1908, 0x1401)),
    }
}

/// Uploads nothing at all to the last level.
///
/// # Safety
/// The texture has just been made, with this many levels.
unsafe fn count_levels(target: u32, levels: i32, inside: u32, is_flat: bool) {
    let Some((format, kind)) = data_for(inside).filter(|_| levels > 1) else { return };
    let mut buffer = 0;
    let level = levels - 1;
    // SAFETY: nobody reads from the address, but the library refuses zero, unless there is a buffer to upload from.
    unsafe {
        (theirs().get_integer)(BOUND_UPLOAD_BUFFER, &mut buffer);
        let data = if buffer == 0 { (&raw const buffer).cast() } else { std::ptr::null() };
        if is_flat {
            let target = if target == CUBE { SIDE_OF_CUBE } else { target };
            (theirs().upload)(target, level, 0, 0, 0, 0, format, kind, data);
        } else {
            (theirs().upload_layers)(target, level, 0, 0, 0, 0, 0, 0, format, kind, data);
        }
    }
}

/// How many levels there are down to a single dot.
fn all_levels(size: i32) -> i32 {
    (i32::BITS - size.leading_zeros()) as i32
}

/// Says that there are no more levels than these. That is so anyway, until the texture comes back from a save.
///
/// # Safety
/// As above.
unsafe fn end_levels(target: u32, levels: i32, size: i32) {
    if levels > 0 && levels < all_levels(size) {
        let mut last = 0;
        // SAFETY: there is room for the answer.
        unsafe {
            (theirs().ask_texture)(target, LAST_LEVEL, &mut last);
            if last >= levels {
                (theirs().set_texture)(target, LAST_LEVEL, levels - 1);
            }
        }
    }
}

pub unsafe extern "C" fn make(target: u32, levels: i32, inside: u32, width: i32, height: i32) {
    // SAFETY: passed on to the caller, here and below.
    unsafe {
        (theirs().make_levels)(target, levels, inside, width, height);
        count_levels(target, levels, inside, true);
        end_levels(target, levels, width.max(height));
    }
}

pub unsafe extern "C" fn make_layers(target: u32, levels: i32, inside: u32, width: i32, height: i32, depth: i32) {
    // SAFETY: as above.
    unsafe {
        (theirs().make_layers)(target, levels, inside, width, height, depth);
        count_levels(target, levels, inside, false);
        end_levels(target, levels, width.max(height).max(if target == SPACE { depth } else { 1 }));
    }
}

/// A program may also say itself where the levels end. Anything after the last one means nothing. The library forgets
/// whether a texture is to show its depth or its stencil.
pub unsafe extern "C" fn set(target: u32, what: u32, mut value: i32) {
    // SAFETY: as above. There is room for the answer.
    unsafe {
        if what == LAST_LEVEL {
            let mut levels = 0;
            (theirs().ask_texture)(target, FIXED_LEVELS, &mut levels);
            if levels > 0 {
                value = value.min(levels - 1);
            }
        }
        if what == STENCIL_VIEW {
            notes::note([notes::STENCIL_VIEW, textures::in_use(target), target], [value as u32]);
        }
        (theirs().set_texture)(target, what, value);
    }
}

/// # Safety
/// This was noted in the same context, or in one that it shares with.
pub unsafe fn show_stencil_again(theirs: &Theirs, texture: u32, target: u32, value: i32) {
    // SAFETY: as above.
    unsafe { textures::with(theirs, target, texture, || (theirs.set_texture)(target, STENCIL_VIEW, value)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_go_down_to_a_single_dot() {
        assert_eq!([1, 2, 3, 32, 33, 1000].map(all_levels), [1, 2, 2, 6, 6, 10]);
    }
}
