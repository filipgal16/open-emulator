//! The guest's clock.
//!
//! Linux knows how to be a guest of KVM, and then takes the time from a page we fill in: "at this
//! reading of the processor's counter it was this time, and the counter runs this fast". After that,
//! reading the clock never leaves the guest. The layout is KVM's `pvclock` (its "clocksource 2").

use std::time::Duration;

use crate::memory::{GuestMemory, OutOfRange};
use crate::record::{Kept, Record};

/// The register through which a processor names the page for its clock; bit 0 switches it on.
pub const SYSTEM_TIME: u32 = 0x4B56_4D01;
/// The register through which the guest asks what time of day it was when the clock read zero.
pub const WALL_CLOCK: u32 = 0x4B56_4D00;

/// The counters of all processors run as one, so any of them may read any page.
const STABLE: u8 = 1;

/// By how much the speed of the counter may differ when a saved machine goes on: by one in this many. Windows
/// measures it anew whenever the PC starts.
const ACCURACY: u32 = 10_000;

/// A clock that read zero when the processors' counter read `start`.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    start: u64,
    multiplier: u32,
    shift: i8,
    /// The time of day at `start`, since 1970.
    wall: Duration,
}

impl Clock {
    /// # Panics
    /// If the counter does not run.
    pub fn new(start: u64, frequency: u64, wall: Duration) -> Self {
        let (multiplier, shift) = scale(frequency);
        Self { start, multiplier, shift, wall }
    }

    /// Answers a write to one of the clock's registers. `None` if it is not one of them.
    pub fn write(&self, memory: &GuestMemory, register: u32, value: u64) -> Option<Result<(), OutOfRange>> {
        match register {
            SYSTEM_TIME if value & 1 == 0 => Some(Ok(())),
            SYSTEM_TIME => Some(memory.write(value & !1, &self.page())),
            WALL_CLOCK => Some(memory.write(value, &self.wall_page())),
            _ => None,
        }
    }

    fn page(&self) -> [u8; 32] {
        let mut page = [0; 32];
        // The version, which is odd only while the rest changes. This page is written once.
        page[0..4].copy_from_slice(&2u32.to_le_bytes());
        page[8..16].copy_from_slice(&self.start.to_le_bytes());
        // 16..24 is the time at `start`: zero.
        page[24..28].copy_from_slice(&self.multiplier.to_le_bytes());
        page[28] = self.shift as u8;
        page[29] = STABLE;
        page
    }

    fn wall_page(&self) -> [u8; 12] {
        let mut page = [0; 12];
        page[0..4].copy_from_slice(&2u32.to_le_bytes());
        // Linux adds this to its clock; the field ends in 2106.
        page[4..8].copy_from_slice(&(self.wall.as_secs() as u32).to_le_bytes());
        page[8..12].copy_from_slice(&self.wall.subsec_nanos().to_le_bytes());
        page
    }
}

/// The guest's clock goes on from where it stood, as if no time had passed. Its pages are in its memory.
impl Kept for Clock {
    fn keep(&mut self, record: &mut Record) {
        let (multiplier, shift) = (self.multiplier, self.shift);
        let mut wall = (self.wall.as_secs(), self.wall.subsec_nanos());
        record.keep([&mut self.start, &mut self.multiplier, &mut self.shift, &mut wall]);
        self.wall = Duration::from_secs(wall.0) + Duration::from_nanos(wall.1.into());
        // The guest cannot be told of another speed. At 1, 2 and 4 GHz, nearly the same one has another shift.
        let speed = |multiplier: u32, shift: i8| f64::from(multiplier) * f64::from(shift).exp2();
        let (now, then) = (speed(multiplier, shift), speed(self.multiplier, self.shift));
        if (then - now).abs() > now / f64::from(ACCURACY) {
            record.damaged();
        }
    }
}

/// How the guest turns ticks into nanoseconds: shift them, multiply, and drop the low 32 bits.
fn scale(frequency: u64) -> (u32, i8) {
    assert!(frequency != 0, "the processor's counter does not run");
    const SECOND: u64 = 1_000_000_000;
    let (mut ticks, mut shift) = (frequency, 0i8);
    // Bring the frequency between one and two billion, so that the multiplier uses all of its 32 bits.
    while ticks > 2 * SECOND {
        ticks >>= 1;
        shift -= 1;
    }
    while ticks <= SECOND {
        ticks <<= 1;
        shift += 1;
    }
    // Taken from the full frequency, so that the bits shifted out above are not lost.
    let ticks = if shift < 0 { u128::from(frequency) } else { u128::from(frequency) << shift };
    let nanoseconds = if shift < 0 { u128::from(SECOND) << -i32::from(shift) } else { u128::from(SECOND) };
    (((nanoseconds << 32) / ticks) as u32, shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the guest makes of a number of ticks.
    fn nanoseconds(clock: &Clock, ticks: u64) -> u64 {
        let shifted = if clock.shift < 0 { ticks >> -clock.shift } else { ticks << clock.shift };
        ((u128::from(shifted) * u128::from(clock.multiplier)) >> 32) as u64
    }

    #[test]
    fn an_hour_takes_an_hour_at_any_speed() {
        for frequency in [800_000_000, 999_999_999, 1_000_000_000, 2_000_000_000, 3_194_001_724, 5_700_000_001] {
            let clock = Clock::new(0, frequency, Duration::ZERO);
            let hour = nanoseconds(&clock, frequency * 3600);
            assert!(hour.abs_diff(3_600_000_000_000) < 5_000, "{frequency} Hz: {hour} ns");
        }
    }

    #[test]
    fn the_guest_gets_its_pages() {
        let memory = GuestMemory::new(4096).unwrap();
        let clock = Clock::new(0x1122_3344, 3_000_000_000, Duration::new(1_800_000_000, 5));
        clock.write(&memory, SYSTEM_TIME, 0x100).unwrap().unwrap();
        assert_eq!(memory.read_u64(0x108), Ok(0), "switched off: nothing is written");
        clock.write(&memory, SYSTEM_TIME, 0x100 | 1).unwrap().unwrap();
        assert_eq!(memory.read_u64(0x108), Ok(0x1122_3344));
        assert_eq!(memory.read_array(0x11D), Ok([STABLE]));
        clock.write(&memory, WALL_CLOCK, 0x200).unwrap().unwrap();
        assert_eq!((memory.read_u32(0x204), memory.read_u32(0x208)), (Ok(1_800_000_000), Ok(5)));
        assert!(clock.write(&memory, SYSTEM_TIME, 0x1_0000 | 1).unwrap().is_err(), "outside memory");
        assert!(clock.write(&memory, 0x10, 0).is_none());
    }

    #[test]
    fn a_clock_goes_on_only_where_the_counter_is_as_fast() {
        const SPEEDS: [(u64, u64, bool); 6] = [
            (3_000_000_000, 3_000_100_000, true),
            (3_000_000_000, 2_999_900_000, true),
            (3_000_000_000, 3_001_000_000, false),
            (3_000_000_000, 1_500_000_000, false),
            (4_000_000_100, 3_999_999_900, true),
            (999_999_900, 1_000_000_100, true),
        ];
        for (then, frequency, fits) in SPEEDS {
            let mut before = Clock::new(5, then, Duration::new(1_800_000_000, 7));
            let mut after = Clock::new(9, frequency, Duration::ZERO);
            let mut record = crate::record::test::write(|record| before.keep(record));
            after.keep(&mut record);
            assert_eq!(record.check().is_ok(), fits, "{frequency} Hz");
            assert_eq!((after.start, after.multiplier, after.wall), (5, before.multiplier, before.wall));
        }
    }
}
