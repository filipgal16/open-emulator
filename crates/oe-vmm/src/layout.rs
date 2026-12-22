//! Where everything lies in the guest's address space.
//!
//! ```text
//! 0            the segment table, boot settings, page tables and command line (all below 640 KB)
//! 0xE0000      the ACPI tables
//! 1 MB         the kernel, then free memory
//! 3 GB         devices: nothing here is memory
//! 4 GB         the rest of the memory
//! after it     the area in which shared memory appears
//! ```

/// The descriptors of the segments the kernel starts with.
pub const SEGMENTS: u64 = 0x500;
/// The boot settings Linux calls `boot_params`.
pub const BOOT_PARAMS: u64 = 0x7000;
/// The page tables the kernel starts with: six pages.
pub const PAGE_TABLES: u64 = 0x9000;
pub const COMMAND_LINE: u64 = 0x20000;
pub const COMMAND_LINE_SIZE: u64 = 0x10000;
/// The end of the memory below 1 MB that the kernel may use.
pub const LOW_MEMORY_END: u64 = 0x9_FC00;
/// The ACPI tables, where a PC's firmware has them.
pub const ACPI: u64 = 0xE_0000;
pub const ACPI_SIZE: u64 = 0x2_0000;
/// Where a PC's processor finds its first instruction, in the same reserved stretch.
pub const FIRMWARE_START: u64 = 0xF_FFF0;
pub const HIGH_MEMORY: u64 = 0x10_0000;

/// Memory stops here to leave room for devices...
pub const DEVICES: u64 = 0xC000_0000;
/// How much of that room the devices on the PCI bus have.
pub const DEVICES_SIZE: u64 = IO_APIC - DEVICES;
/// ...and goes on here.
pub const ABOVE_DEVICES: u64 = 0x1_0000_0000;

/// The interrupt controller the devices are wired to.
pub const IO_APIC: u64 = 0xFEC0_0000;
pub const IO_APIC_SIZE: u64 = 0x1000;
/// The interrupt controller inside every processor.
pub const LOCAL_APIC: u64 = 0xFEE0_0000;

/// The registers of the pipe, the fences and the battery, and their wires.
pub const PIPE: u64 = 0xFEC1_0000;
pub const PIPE_INTERRUPT: u8 = 18;
pub const FENCES: u64 = 0xFEC1_2000;
pub const FENCES_INTERRUPT: u8 = 21;
pub const BATTERY: u64 = 0xFEC1_4000;
pub const BATTERY_INTERRUPT: u8 = 17;
/// The place of the shared memory on the PCI bus.
pub const SHARED_MEMORY_SLOT: u8 = 2;

pub const SERIAL_PORT: u16 = 0x3F8;
pub const SERIAL_INTERRUPT: u8 = 4;
/// Two ports to switch the machine off, one to restart it.
pub const POWER_PORT: u16 = 0x600;
