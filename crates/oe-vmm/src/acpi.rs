//! The ACPI tables: how the guest learns what this PC is made of.
//!
//! This is a "hardware-reduced" machine: ACPI's word for one without the timers, interrupt controllers
//! and power registers of a 1990s PC. Linux then does not look for them.

use crate::aml::{self, Signal};
use crate::layout::{self, ACPI};
use crate::goldfish::{battery, fences, pipe, shared};
use crate::memory::{GuestMemory, OutOfRange};
use crate::{pci, power};

/// Writes the tables and returns the address where the guest starts reading. `area` is where shared memory
/// appears, if the machine has the devices for drawing.
pub fn write(memory: &GuestMemory, processors: u32, area: Option<u64>) -> Result<u64, OutOfRange> {
    // The root pointer goes first; it is 36 bytes long.
    let mut next = ACPI + 64;
    let mut place = |table: Vec<u8>| -> Result<u64, OutOfRange> {
        let address = next;
        next = (address + table.len() as u64).next_multiple_of(16);
        assert!(next <= layout::FIRMWARE_START, "the ACPI tables have outgrown their place");
        memory.write(address, &table)?;
        Ok(address)
    };
    let devices = place(devices(area))?;
    let tables = [place(fixed(devices))?, place(interrupts(processors))?];
    let list = place(table(b"XSDT", 1, &tables.map(u64::to_le_bytes).concat()))?;
    memory.write(ACPI, &root(list))?;
    Ok(ACPI)
}

/// Makes all bytes of `data` add up to zero.
fn checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |sum, byte| sum.wrapping_sub(*byte))
}

/// Puts the common head in front of a table's content.
fn table(signature: &[u8; 4], revision: u8, content: &[u8]) -> Vec<u8> {
    let mut table = Vec::with_capacity(36 + content.len());
    table.extend_from_slice(signature);
    table.extend_from_slice(&(36 + content.len() as u32).to_le_bytes());
    table.extend_from_slice(&[revision, 0]);
    table.extend_from_slice(b"OPENEMOPEN-VMM");
    table.extend_from_slice(&1u32.to_le_bytes());
    table.extend_from_slice(b"OEMU");
    table.extend_from_slice(&1u32.to_le_bytes());
    table.extend_from_slice(content);
    table[9] = checksum(&table);
    table
}

/// The root pointer ("RSDP").
fn root(list: u64) -> [u8; 36] {
    let mut root = [0; 36];
    root[0..8].copy_from_slice(b"RSD PTR ");
    root[9..15].copy_from_slice(b"OPENEM");
    root[15] = 2;
    root[20..24].copy_from_slice(&36u32.to_le_bytes());
    root[24..32].copy_from_slice(&list.to_le_bytes());
    // One checksum for the first 20 bytes, which is all that ACPI 1.0 had, and one for everything.
    root[8] = checksum(&root[..20]);
    root[32] = checksum(&root);
    root
}

/// The fixed table ("FADT"): what kind of machine this is, and how to switch it off.
fn fixed(devices: u64) -> Vec<u8> {
    let mut content = [0u8; 276 - 36];
    // The offsets are those of the specification, which count the head.
    let mut put = |offset: usize, bytes: &[u8]| content[offset - 36..][..bytes.len()].copy_from_slice(bytes);
    const NO_VGA: u16 = 1 << 2;
    const NO_CMOS_CLOCK: u16 = 1 << 5;
    put(109, &(NO_VGA | NO_CMOS_CLOCK).to_le_bytes());
    const CACHE_FLUSH_WORKS: u32 = 1;
    const NO_FIXED_BUTTONS: u32 = 1 << 4 | 1 << 5;
    const HAS_RESTART_PORT: u32 = 1 << 10;
    const HARDWARE_REDUCED: u32 = 1 << 20;
    put(112, &(CACHE_FLUSH_WORKS | NO_FIXED_BUTTONS | HAS_RESTART_PORT | HARDWARE_REDUCED).to_le_bytes());
    let port = |number: u16| {
        let mut address = [0; 12];
        // Port space, eight bits wide, read as bytes.
        address[..4].copy_from_slice(&[1, 8, 0, 1]);
        address[4..].copy_from_slice(&u64::from(layout::POWER_PORT + number).to_le_bytes());
        address
    };
    put(116, &port(power::RESTART));
    put(128, &[power::RESTART_VALUE]);
    put(131, &[5]);
    put(140, &devices.to_le_bytes());
    put(244, &port(power::SLEEP));
    put(256, &port(power::STATUS));
    put(268, b"OPEN-VMM");
    table(b"FACP", 6, &content)
}

/// The interrupt table ("MADT"): the processors and the interrupt controller.
fn interrupts(processors: u32) -> Vec<u8> {
    let mut content = Vec::new();
    content.extend_from_slice(&(layout::LOCAL_APIC as u32).to_le_bytes());
    content.extend_from_slice(&0u32.to_le_bytes());
    for processor in 0..processors as u8 {
        content.extend_from_slice(&[0, 8, processor, processor]);
        const ENABLED: u32 = 1;
        content.extend_from_slice(&ENABLED.to_le_bytes());
    }
    content.extend_from_slice(&[1, 12, 0, 0]);
    content.extend_from_slice(&(layout::IO_APIC as u32).to_le_bytes());
    content.extend_from_slice(&0u32.to_le_bytes());
    table(b"APIC", 5, &content)
}

/// The device table ("DSDT").
fn devices(area: Option<u64>) -> Vec<u8> {
    let serial = aml::device(
        "COM1",
        &[
            aml::name("_HID", &aml::eisa_id("PNP0501")),
            aml::name("_UID", &aml::integer(0)),
            aml::name(
                "_CRS",
                &aml::resources(&[
                    aml::ports(layout::SERIAL_PORT, 8),
                    aml::interrupt(u32::from(layout::SERIAL_INTERRUPT), Signal::Pulse),
                ]),
            ),
        ]
        .concat(),
    );
    let mut handed_on = vec![
        aml::bus_zero(),
        aml::ports(pci::PORTS, pci::PORTS_SIZE as u8),
        aml::memory_window(layout::DEVICES, layout::DEVICES_SIZE),
    ];
    handed_on.extend(area.map(|start| aml::memory_window(start, shared::AREA_SIZE)));
    let bridge = aml::device(
        "PCI0",
        &[
            aml::name("_HID", &aml::eisa_id("PNP0A03")),
            aml::name("_UID", &aml::integer(0)),
            aml::name("_CRS", &aml::resources(&handed_on)),
        ]
        .concat(),
    );
    // Google's drivers find their devices by these names.
    let goldfish = |name, id, address: u64, size: u64, interrupt: u8| {
        let uses = [aml::registers(address as u32, size as u32), aml::interrupt(interrupt.into(), Signal::Level)];
        aml::device(name, &[aml::name("_HID", &aml::string(id)), aml::name("_CRS", &aml::resources(&uses))].concat())
    };
    let battery = goldfish("BATT", "GFSH0001", layout::BATTERY, battery::SIZE, layout::BATTERY_INTERRUPT);
    let mut devices = vec![serial, bridge, battery];
    if area.is_some() {
        devices.push(goldfish("PIPE", "GFSH0003", layout::PIPE, pipe::SIZE, layout::PIPE_INTERRUPT));
        devices.push(goldfish("SYNC", "GFSH0006", layout::FENCES, fences::SIZE, layout::FENCES_INTERRUPT));
    }
    let content = [
        aml::scope("_SB", &devices.concat()),
        // What to write to switch the machine off.
        aml::name("_S5", &aml::list(&[aml::integer(u64::from(power::OFF))])),
    ];
    table(b"DSDT", 2, &content.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guest_can_follow_the_tables() {
        let memory = GuestMemory::new(layout::HIGH_MEMORY).unwrap();
        let root = write(&memory, 4, Some(16 << 30)).unwrap();
        let sum = |address: u64, size: u32| {
            let mut data = vec![0; size as usize];
            memory.read(address, &mut data).unwrap();
            data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte))
        };
        assert_eq!((sum(root, 20), sum(root, 36)), (0, 0));
        let table = |address: u64| {
            let size = memory.read_u32(address + 4).unwrap();
            assert_eq!(sum(address, size), 0);
            (memory.read_array::<4>(address).unwrap(), size)
        };
        let list = memory.read_u64(root + 24).unwrap();
        assert_eq!(table(list), (*b"XSDT", 36 + 16));
        let fixed = memory.read_u64(list + 36).unwrap();
        assert_eq!(table(fixed), (*b"FACP", 276));
        assert_eq!(table(memory.read_u64(fixed + 140).unwrap()).0, *b"DSDT");
        let interrupts = memory.read_u64(list + 44).unwrap();
        assert_eq!(table(interrupts), (*b"APIC", 44 + 4 * 8 + 12));
    }
}
