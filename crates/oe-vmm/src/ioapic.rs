//! The interrupt controller that devices without interrupt messages are wired to (Intel's 82093AA,
//! "I/O APIC"). It turns a change on one of its 24 wires into a message for a processor.

use std::sync::Arc;

use crate::bus::{Device, Shared, lock};
use crate::record::{Kept, Record};

pub const PINS: usize = 24;

/// An interrupt on its way to a processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message {
    pub vector: u8,
    pub destination: u32,
    /// The destination is a set of processors, not the number of one.
    pub logical: bool,
    /// It lasts until the device is served.
    pub level: bool,
    /// How the processor takes it: 0 fixed, 1 lowest priority, 4 non-maskable.
    pub delivery: u8,
}

impl Message {
    /// An interrupt that a device on the PCI bus sends as a write to an address the guest gave it.
    pub fn from_memory_write(address: u32, data: u32) -> Self {
        Self {
            vector: data as u8,
            destination: address >> 12 & 0xFF,
            logical: address & 1 << 2 != 0,
            level: false,
            delivery: (data >> 8 & 7) as u8,
        }
    }
}

/// Takes interrupts to the processors.
pub trait Processors: Send + Sync {
    fn interrupt(&self, message: Message);
}

// The bits of an entry of the redirection table.
const SERVING: u64 = 1 << 14;
const LEVEL: u64 = 1 << 15;
const MASKED: u64 = 1 << 16;
/// The bits the guest cannot write: "on its way" and "being served".
const READ_ONLY: u64 = 1 << 12 | SERVING;

pub struct IoApic {
    selected: u8,
    id: u32,
    entries: [u64; PINS],
    /// The wires that are up.
    up: u32,
    processors: Arc<dyn Processors>,
}

impl IoApic {
    pub fn new(processors: Arc<dyn Processors>) -> Self {
        Self { selected: 0, id: 0, entries: [MASKED; PINS], up: 0, processors }
    }

    /// Raises or lowers a wire.
    pub fn set(&mut self, pin: u8, up: bool) {
        let bit = 1 << pin;
        let was_up = self.up & bit != 0;
        self.up = if up { self.up | bit } else { self.up & !bit };
        let entry = self.entries[usize::from(pin)];
        if up && (entry & LEVEL != 0 || !was_up) {
            self.send(pin);
        }
    }

    /// Sends the interrupt of a wire, unless it is masked or still being served.
    fn send(&mut self, pin: u8) {
        let entry = &mut self.entries[usize::from(pin)];
        if *entry & (MASKED | SERVING) != 0 {
            return;
        }
        let level = *entry & LEVEL != 0;
        if level {
            *entry |= SERVING;
        }
        self.processors.interrupt(Message {
            vector: *entry as u8,
            destination: (*entry >> 56) as u32,
            logical: *entry & 1 << 11 != 0,
            level,
            delivery: (*entry >> 8 & 7) as u8,
        });
    }

    /// A processor is done with a level interrupt. If the wire is still up, it comes again.
    pub fn end_of_interrupt(&mut self, vector: u8) {
        for pin in 0..PINS as u8 {
            let entry = &mut self.entries[usize::from(pin)];
            if *entry & SERVING != 0 && *entry as u8 == vector {
                *entry &= !SERVING;
                if self.up & 1 << pin != 0 {
                    self.send(pin);
                }
            }
        }
    }

    fn register(&self) -> u32 {
        match self.selected {
            0x00 => self.id << 24,
            // The number of the last wire, and the version.
            0x01 => (PINS as u32 - 1) << 16 | 0x11,
            0x10.. => match self.entries.get(usize::from(self.selected - 0x10) / 2) {
                Some(entry) if self.selected & 1 == 0 => *entry as u32,
                Some(entry) => (*entry >> 32) as u32,
                None => 0,
            },
            _ => 0,
        }
    }

    fn set_register(&mut self, value: u32) {
        match self.selected {
            0x00 => self.id = value >> 24 & 0xF,
            0x10.. => {
                let pin = (self.selected - 0x10) / 2;
                let Some(entry) = self.entries.get_mut(usize::from(pin)) else { return };
                if self.selected & 1 == 0 {
                    *entry = *entry & (!0xFFFF_FFFF | READ_ONLY) | u64::from(value) & !READ_ONLY;
                } else {
                    *entry = *entry & 0xFFFF_FFFF | u64::from(value) << 32;
                }
                if *entry & LEVEL == 0 {
                    *entry &= !SERVING;
                } else if self.up & 1 << pin != 0 {
                    // Unmasked while the wire was up.
                    self.send(pin);
                }
            }
            _ => {}
        }
    }
}

impl Kept for IoApic {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.selected, &mut self.id, &mut self.entries, &mut self.up]);
    }
}

impl Device for IoApic {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            0x00 => u32::from(self.selected),
            0x10 => self.register(),
            _ => 0,
        };
        data.fill(0);
        let size = data.len().min(4);
        data[..size].copy_from_slice(&value.to_le_bytes()[..size]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let mut value = [0; 4];
        let size = data.len().min(4);
        value[..size].copy_from_slice(&data[..size]);
        match offset {
            0x00 => self.selected = value[0],
            0x10 => self.set_register(u32::from_le_bytes(value)),
            _ => {}
        }
    }

    /// Whether a processor was still serving a level interrupt is forgotten, and a wire that is up sends it again: one
    /// too many does no harm, one too few would leave a device waiting for ever.
    fn resume(&mut self) {
        for pin in 0..PINS as u8 {
            let entry = &mut self.entries[usize::from(pin)];
            *entry &= !SERVING;
            if *entry & LEVEL != 0 && self.up & 1 << pin != 0 {
                self.send(pin);
            }
        }
    }
}

/// One wire into the controller.
#[derive(Clone)]
pub struct Wire {
    controller: Shared<IoApic>,
    pin: u8,
}

impl Wire {
    pub fn new(controller: Shared<IoApic>, pin: u8) -> Self {
        assert!(usize::from(pin) < PINS);
        Self { controller, pin }
    }

    pub fn set(&self, up: bool) {
        lock(&self.controller).set(self.pin, up);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Sent(Mutex<Vec<Message>>);

    impl Processors for Sent {
        fn interrupt(&self, message: Message) {
            self.0.lock().unwrap().push(message);
        }
    }

    impl Sent {
        fn take(&self) -> Vec<u8> {
            self.0.lock().unwrap().drain(..).map(|message| message.vector).collect()
        }
    }

    fn program(controller: &mut IoApic, pin: u8, entry: u64) {
        for (register, value) in [(0x11 + 2 * pin, (entry >> 32) as u32), (0x10 + 2 * pin, entry as u32)] {
            controller.write(0, &[register]);
            controller.write(0x10, &value.to_le_bytes());
        }
    }

    #[test]
    fn an_edge_comes_once() {
        let sent = Arc::new(Sent::default());
        let mut controller = IoApic::new(sent.clone());
        controller.set(4, true);
        controller.set(4, false);
        assert!(sent.take().is_empty(), "masked from the start");
        program(&mut controller, 4, 2 << 56 | 0x34);
        controller.set(4, true);
        controller.set(4, true);
        let expected = Message { vector: 0x34, destination: 2, logical: false, level: false, delivery: 0 };
        assert_eq!(*sent.0.lock().unwrap(), [expected]);
        sent.take();
        controller.set(4, false);
        controller.set(4, true);
        assert_eq!(sent.take(), [0x34]);
    }

    #[test]
    fn a_level_lasts_until_the_wire_is_down() {
        let sent = Arc::new(Sent::default());
        let mut controller = IoApic::new(sent.clone());
        program(&mut controller, 9, LEVEL | MASKED | 0x41);
        controller.set(9, true);
        assert!(sent.take().is_empty());
        program(&mut controller, 9, LEVEL | 0x41);
        assert_eq!(sent.take(), [0x41], "unmasked while the wire was up");
        controller.set(9, true);
        assert!(sent.take().is_empty(), "still being served");
        controller.end_of_interrupt(0x41);
        assert_eq!(sent.take(), [0x41], "served, but the wire is still up");
        controller.set(9, false);
        controller.end_of_interrupt(0x41);
        assert!(sent.take().is_empty());
    }

    #[test]
    fn a_level_comes_again_after_the_machine_was_saved() {
        let sent = Arc::new(Sent::default());
        let (mut before, mut after) = (IoApic::new(sent.clone()), IoApic::new(sent.clone()));
        program(&mut before, 4, 0x34);
        program(&mut before, 9, LEVEL | 0x41);
        before.set(4, true);
        before.set(9, true);
        assert_eq!(sent.take(), [0x34, 0x41]);
        crate::record::test::pass(&mut before, &mut after);
        after.resume();
        assert_eq!(sent.take(), [0x41], "the other one was only a moment");
        after.set(9, false);
        after.end_of_interrupt(0x41);
        after.set(9, true);
        assert_eq!(sent.take(), [0x41]);
    }

    #[test]
    fn the_registers_read_back() {
        let mut controller = IoApic::new(Arc::new(Sent::default()));
        program(&mut controller, 23, 0x0500_0000_0001_0099);
        let mut read = |register: u8| {
            controller.write(0, &[register]);
            let mut data = [0; 4];
            controller.read(0x10, &mut data);
            u32::from_le_bytes(data)
        };
        assert_eq!((read(0x3E), read(0x3F)), (0x1_0099, 0x0500_0000));
        assert_eq!(read(0x01), 0x0017_0011);
        assert_eq!((read(0x40), read(0xFF)), (0, 0), "past the last wire");
    }
}
