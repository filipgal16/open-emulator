//! Finds the device behind a port or an address.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::record::{Kept, Record};

/// Something the guest reads and writes. `offset` counts from the start of the device's own range.
pub trait Device: Kept + Send {
    fn read(&mut self, offset: u64, data: &mut [u8]);
    fn write(&mut self, offset: u64, data: &[u8]);
    /// The whole machine has been loaded, and is about to go on. From here on others hear from the device again.
    fn resume(&mut self) {}
}

pub type Shared<D> = Arc<Mutex<D>>;

/// Locks a device. If its last user panicked, its state is still the best there is.
pub fn lock<D: ?Sized>(device: &Mutex<D>) -> MutexGuard<'_, D> {
    device.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Range {
    start: u64,
    size: u64,
    device: Shared<dyn Device>,
}

/// The devices of one address space. It is put together before the machine starts and then stays as it
/// is, so looking something up needs no lock.
#[derive(Default)]
pub struct Bus {
    ranges: Vec<Range>,
}

impl Bus {
    /// # Panics
    /// If two devices claim the same address: a mistake in this program, not in the guest.
    pub fn add(&mut self, start: u64, size: u64, device: Shared<dyn Device>) {
        let at = self.ranges.partition_point(|range| range.start < start);
        assert!(
            self.ranges.get(at).is_none_or(|next| start + size <= next.start)
                && at.checked_sub(1).is_none_or(|before| self.ranges[before].start + self.ranges[before].size <= start),
            "two devices at 0x{start:X}"
        );
        self.ranges.insert(at, Range { start, size, device });
    }

    fn find(&self, address: u64, size: usize) -> Option<(&Mutex<dyn Device>, u64)> {
        let range = &self.ranges[self.ranges.partition_point(|range| range.start <= address).checked_sub(1)?];
        let offset = address - range.start;
        (offset + size as u64 <= range.size).then_some((&*range.device, offset))
    }

    /// Reads from whatever is there. Nothing there reads as all ones, as on a PC.
    pub fn read(&self, address: u64, data: &mut [u8]) {
        match self.find(address, data.len()) {
            Some((device, offset)) => lock(device).read(offset, data),
            None => {
                trace!("read of {} bytes at 0x{address:X}", data.len());
                data.fill(0xFF);
            }
        }
    }

    pub fn write(&self, address: u64, data: &[u8]) {
        if let Some((device, offset)) = self.find(address, data.len()) {
            lock(device).write(offset, data);
        } else {
            trace!("write of {data:02X?} at 0x{address:X}");
        }
    }

    /// See [`Device::resume`].
    pub fn resume(&self) {
        self.ranges.iter().for_each(|range| lock(&*range.device).resume());
    }
}

/// All its devices.
impl Kept for Bus {
    fn keep(&mut self, record: &mut Record) {
        self.ranges.iter().for_each(|range| lock(&*range.device).keep(record));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::test;

    /// Answers with the offset it was read at, and remembers what was written.
    #[derive(Default)]
    struct Echo(Vec<(u64, u8)>);

    impl Kept for Echo {
        fn keep(&mut self, record: &mut Record) {
            self.0.keep(record);
        }
    }

    impl Device for Echo {
        fn read(&mut self, offset: u64, data: &mut [u8]) {
            data.fill(offset as u8);
        }
        fn write(&mut self, offset: u64, data: &[u8]) {
            self.0.push((offset, data[0]));
        }
    }

    #[test]
    fn each_access_reaches_its_device() {
        let (first, second) = (Shared::<Echo>::default(), Shared::<Echo>::default());
        let mut bus = Bus::default();
        bus.add(0x20, 8, second.clone());
        bus.add(0x10, 8, first.clone());
        bus.write(0x17, &[1]);
        bus.write(0x20, &[2]);
        bus.write(0x18, &[3]);
        assert_eq!((&lock(&first).0, &lock(&second).0), (&vec![(7, 1)], &vec![(0, 2)]));
        let read = |address, size| {
            let mut data = vec![0; size];
            bus.read(address, &mut data);
            data
        };
        assert_eq!(read(0x13, 1), [3]);
        assert_eq!(read(0x0, 2), [0xFF, 0xFF], "nothing there");
        assert_eq!(read(0x16, 4), [0xFF; 4], "half outside");
    }

    #[test]
    fn all_devices_are_kept() {
        let make = || {
            let (first, second) = (Shared::<Echo>::default(), Shared::<Echo>::default());
            let mut bus = Bus::default();
            bus.add(0x10, 8, first.clone());
            bus.add(0x20, 8, second.clone());
            (bus, first, second)
        };
        let ((mut before, ..), (mut after, first, second)) = (make(), make());
        before.write(0x11, &[5]);
        before.write(0x22, &[6]);
        test::pass(&mut before, &mut after);
        assert_eq!((&lock(&first).0, &lock(&second).0), (&vec![(1, 5)], &vec![(2, 6)]));
    }

    #[test]
    #[should_panic(expected = "two devices at 0x14")]
    fn overlapping_devices_are_a_mistake() {
        let mut bus = Bus::default();
        bus.add(0x10, 8, Shared::<Echo>::default());
        bus.add(0x14, 8, Shared::<Echo>::default());
    }
}
