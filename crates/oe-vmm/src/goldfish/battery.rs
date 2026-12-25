//! The phone's battery: always full, and always plugged in. Without one, Android shows a question mark.

use crate::bus::Device;
use crate::record::{Kept, Record};

pub const SIZE: u64 = 0x1000;

pub struct Battery;

/// Nothing about it ever changes.
impl Kept for Battery {
    fn keep(&mut self, _: &mut Record) {}
}

impl Device for Battery {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        // What the numbers mean is up to Linux: status 4 is "full", and health 1 is "good".
        let value: u32 = match offset {
            0x08 => 1,          // plugged in
            0x0C => 4,          // status
            0x10 => 1,          // health
            0x14 => 1,          // there is a battery
            0x18 => 100,        // per cent
            0x1C => 4_200_000,  // microvolts
            0x20 => 250,        // tenths of a degree
            0x24 => 4_000_000,  // microampere-hours in it
            0x28 => 5_000_000,  // microvolts from the charger
            0x2C => 3_000_000,  // microamperes from the charger, at most
            0x38 => 4_000_000,  // microampere-hours when full
            _ => 0,
        };
        data.fill(0);
        let size = data.len().min(4);
        data[..size].copy_from_slice(&value.to_le_bytes()[..size]);
    }

    fn write(&mut self, _: u64, _: &[u8]) {}
}
