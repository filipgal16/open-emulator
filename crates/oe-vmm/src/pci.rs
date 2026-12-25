//! The PCI bus: how the guest finds its devices.
//!
//! There is one bus with room for 32 devices. The guest asks about them through two ports, as it has
//! since 1992. We give every device its place in the address space before the guest starts, and the guest
//! keeps it.

use std::sync::{Arc, Mutex};

use crate::bus::{Device, Shared, lock};
use crate::record::{Kept, Record};

/// Where the two ports are, and how much room they take.
pub const PORTS: u16 = 0xCF8;
pub const PORTS_SIZE: u16 = 8;
pub const SLOTS: u8 = 32;

/// A device's description of itself: 256 bytes, some of which the guest may change.
pub struct Config {
    bytes: [u8; 256],
    writable: [u8; 256],
    /// Where the next capability goes, and where the last one's link is.
    next_capability: u8,
    last_link: u8,
}

/// The numbers a device is known by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub vendor: u16,
    pub device: u16,
    pub subsystem: u16,
    pub revision: u8,
    /// What kind of device it is: class, subclass and interface.
    pub class: u32,
}

const COMMAND: usize = 0x04;
const STATUS: usize = 0x06;
const FIRST_RANGE: usize = 0x10;
const CAPABILITIES: usize = 0x34;

impl Config {
    pub fn new(identity: Identity) -> Self {
        let mut config = Self { bytes: [0; 256], writable: [0; 256], next_capability: 0x40, last_link: CAPABILITIES as u8 };
        config.put(0x00, &identity.vendor.to_le_bytes());
        config.put(0x02, &identity.device.to_le_bytes());
        config.put(0x08, &[identity.revision]);
        config.put(0x09, &identity.class.to_le_bytes()[..3]);
        config.put(0x2C, &identity.vendor.to_le_bytes());
        config.put(0x2E, &identity.subsystem.to_le_bytes());
        // Memory access, bus mastering, and no wired interrupts.
        config.writable[COMMAND..COMMAND + 2].copy_from_slice(&0x0407u16.to_le_bytes());
        // A place for the guest to note an interrupt number. It means nothing to us.
        config.writable[0x3C] = 0xFF;
        config
    }

    fn put(&mut self, offset: usize, bytes: &[u8]) {
        self.bytes[offset..][..bytes.len()].copy_from_slice(bytes);
    }

    /// Gives the device a range of addresses. `size` is a power of two. The guest finds the size by
    /// writing all ones and reading back which bits stuck.
    pub fn range(&mut self, index: usize, address: u32, size: u32) {
        assert!(size.is_power_of_two() && address.is_multiple_of(size));
        let offset = FIRST_RANGE + 4 * index;
        self.put(offset, &address.to_le_bytes());
        self.writable[offset..offset + 4].copy_from_slice(&(!(size - 1)).to_le_bytes());
    }

    /// Gives the device a range that may lie above 4 GB. It takes the place of two others.
    pub fn wide_range(&mut self, index: usize, address: u64, size: u64) {
        assert!(size.is_power_of_two() && address.is_multiple_of(size));
        /// The address has 64 bits, and there is plain memory behind it.
        const WIDE_MEMORY: u64 = 0b1100;
        let offset = FIRST_RANGE + 4 * index;
        self.put(offset, &(address | WIDE_MEMORY).to_le_bytes());
        self.writable[offset..offset + 8].copy_from_slice(&(!(size - 1)).to_le_bytes());
    }

    /// Adds a capability: its number, then `body`. Returns where the body starts.
    pub fn capability(&mut self, number: u8, body: &[u8]) -> u8 {
        let at = self.next_capability;
        self.bytes[usize::from(self.last_link)] = at;
        self.put(usize::from(at), &[number, 0]);
        self.put(usize::from(at) + 2, body);
        self.last_link = at + 1;
        self.next_capability = (at + 2 + body.len() as u8).next_multiple_of(4);
        const HAS_CAPABILITIES: u8 = 1 << 4;
        self.bytes[STATUS] |= HAS_CAPABILITIES;
        at + 2
    }

    /// Keeps capabilities away from everything before `offset`.
    pub fn leave_room(&mut self, offset: u8) {
        self.next_capability = self.next_capability.max(offset);
    }

    /// Lets the guest change some bits.
    pub fn allow(&mut self, offset: u8, bits: &[u8]) {
        self.writable[usize::from(offset)..][..bits.len()].copy_from_slice(bits);
    }

    pub fn read(&self, offset: u8, data: &mut [u8]) {
        for (at, byte) in (usize::from(offset)..).zip(data) {
            *byte = self.bytes.get(at).copied().unwrap_or(0xFF);
        }
    }

    pub fn write(&mut self, offset: u8, data: &[u8]) {
        for (at, byte) in (usize::from(offset)..256).zip(data) {
            self.bytes[at] = self.bytes[at] & !self.writable[at] | byte & self.writable[at];
        }
    }

    pub fn word(&self, offset: u8) -> u16 {
        let at = usize::from(offset);
        u16::from_le_bytes([self.bytes[at], self.bytes[at + 1]])
    }
}

/// What the guest may change is among the bytes. The rest is as the device was made.
impl Kept for Config {
    fn keep(&mut self, record: &mut Record) {
        self.bytes.keep(record);
    }
}

/// A device on the bus, as the bus sees it.
pub trait Function: Send {
    fn read_config(&mut self, offset: u8, data: &mut [u8]);
    fn write_config(&mut self, offset: u8, data: &[u8]);
}

/// The bus itself, which is also its first device.
struct HostBridge(Config);

impl Function for HostBridge {
    fn read_config(&mut self, offset: u8, data: &mut [u8]) {
        self.0.read(offset, data);
    }

    fn write_config(&mut self, offset: u8, data: &[u8]) {
        self.0.write(offset, data);
    }
}

/// The two ports: one to say which device and which bytes, one to read or write them.
pub struct PciBus {
    selected: u32,
    bridge: Shared<HostBridge>,
    slots: [Option<Shared<dyn Function>>; SLOTS as usize],
}

impl Default for PciBus {
    fn default() -> Self {
        // Red Hat's number for a plain bridge, which no driver has special cases for.
        let bridge = Config::new(Identity { vendor: 0x1B36, device: 0x0008, subsystem: 0x1100, revision: 0, class: 0x06_0000 });
        let mut slots = [const { None }; SLOTS as usize];
        let bridge = Arc::new(Mutex::new(HostBridge(bridge)));
        slots[0] = Some(bridge.clone() as Shared<dyn Function>);
        Self { selected: 0, bridge, slots }
    }
}

impl PciBus {
    /// # Panics
    /// If the slot is taken: a mistake in this program.
    pub fn add(&mut self, slot: u8, function: Shared<dyn Function>) {
        let place = &mut self.slots[usize::from(slot)];
        assert!(place.is_none(), "two devices in slot {slot}");
        *place = Some(function);
    }

    /// The device and the offset that `selected` names, if there is such a device.
    fn target(&self, byte: u64) -> Option<(&Shared<dyn Function>, u8)> {
        const ENABLED: u32 = 1 << 31;
        let (bus, slot, function) = (self.selected >> 16 & 0xFF, self.selected >> 11 & 0x1F, self.selected >> 8 & 7);
        if self.selected & ENABLED == 0 || bus != 0 || function != 0 {
            return None;
        }
        Some((self.slots[slot as usize].as_ref()?, (self.selected & 0xFC) as u8 + byte as u8))
    }
}

/// Without the devices on it. They are on the other bus as well.
impl Kept for PciBus {
    fn keep(&mut self, record: &mut Record) {
        self.selected.keep(record);
        lock(&self.bridge).0.keep(record);
    }
}

impl Device for PciBus {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= 4 {
            match self.target(offset - 4) {
                Some((function, at)) => lock(function).read_config(at, data),
                None => data.fill(0xFF),
            }
        } else if offset == 0 && data.len() == 4 {
            data.copy_from_slice(&self.selected.to_le_bytes());
        } else {
            data.fill(0xFF);
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= 4 {
            if let Some((function, at)) = self.target(offset - 4) {
                lock(function).write_config(at, data);
            }
        } else if let (0, Ok(value)) = (offset, data.try_into()) {
            self.selected = u32::from_le_bytes(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bus: &mut PciBus, slot: u32, offset: u32) -> u32 {
        bus.write(0, &(1 << 31 | slot << 11 | offset).to_le_bytes());
        let mut data = [0; 4];
        bus.read(4, &mut data);
        u32::from_le_bytes(data)
    }

    #[test]
    fn the_guest_finds_devices_and_their_ranges() {
        let identity = Identity { vendor: 0x1AF4, device: 0x1042, subsystem: 2, revision: 1, class: 0x01_0000 };
        let mut config = Config::new(identity);
        config.range(0, 0xC000_0000, 0x8000);
        config.wide_range(1, 16 << 30, 16 << 30);
        assert_eq!(config.capability(0x09, &[0xAA; 14]), 0x42);
        config.capability(0x11, &[0xBB; 10]);
        let mut bus = PciBus::default();
        bus.add(3, Arc::new(Mutex::new(HostBridge(config))));

        assert_eq!(read(&mut bus, 0, 0), 0x0008_1B36);
        assert_eq!(read(&mut bus, 1, 0), 0xFFFF_FFFF, "an empty slot");
        assert_eq!(read(&mut bus, 3, 0), 0x1042_1AF4);
        assert_eq!(read(&mut bus, 3, 8), 0x0100_0001);
        // The guest measures the range, then puts the address back.
        read(&mut bus, 3, 0x10);
        bus.write(4, &u32::MAX.to_le_bytes());
        assert_eq!(read(&mut bus, 3, 0x10), 0xFFFF_8000);
        bus.write(4, &0xC000_0000u32.to_le_bytes());
        assert_eq!(read(&mut bus, 3, 0x10), 0xC000_0000);
        // The other range is larger than 4 GB: its size shows in the upper half only.
        assert_eq!((read(&mut bus, 3, 0x14), read(&mut bus, 3, 0x18)), (0xC, 4));
        for half in [0x14, 0x18] {
            read(&mut bus, 3, half);
            bus.write(4, &u32::MAX.to_le_bytes());
        }
        assert_eq!((read(&mut bus, 3, 0x14), read(&mut bus, 3, 0x18)), (0xC, 0xFFFF_FFFC));
        // The capabilities are linked, and the last one ends the list.
        assert_eq!(read(&mut bus, 3, 0x34) & 0xFF, 0x40);
        assert_eq!(read(&mut bus, 3, 0x40) & 0xFFFF, 0x5009);
        assert_eq!(read(&mut bus, 3, 0x50) & 0xFFFF, 0x0011);
        // What is not the guest's to change stays.
        read(&mut bus, 3, 0);
        bus.write(4, &[0; 4]);
        assert_eq!(read(&mut bus, 3, 0), 0x1042_1AF4);
    }
}
