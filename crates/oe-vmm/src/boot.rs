//! Starts a Linux kernel without firmware: does what a boot loader does, and jumps in.
//!
//! The format is described in the kernel's own `Documentation/arch/x86/boot.rst`. Offsets into the
//! kernel file and into the settings page ("boot_params") are the same for the header they share.

use crate::layout::{self, ACPI, ACPI_SIZE, HIGH_MEMORY, LOW_MEMORY_END};
use crate::memory::{GuestMemory, OutOfRange, PAGE};

/// Why a kernel cannot be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The file is not a Linux kernel for a PC.
    NotAKernel,
    /// The kernel cannot be entered in 64-bit mode, or is older than protocol 2.12 (2012).
    TooOld,
    /// The command line is longer than the kernel accepts.
    CommandLineTooLong { most: usize },
    /// The kernel and its start files need more memory than the machine has.
    NotEnoughMemory,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAKernel => f.write_str("this file is not a Linux kernel for a PC"),
            Self::TooOld => f.write_str("this kernel has no 64-bit entry"),
            Self::CommandLineTooLong { most } => write!(f, "the kernel's command line may have at most {most} characters"),
            Self::NotEnoughMemory => f.write_str("the kernel does not fit into the machine's memory"),
        }
    }
}

impl std::error::Error for Error {}

impl From<OutOfRange> for Error {
    fn from(_: OutOfRange) -> Self {
        Self::NotEnoughMemory
    }
}

/// What to start.
#[derive(Debug, Clone, Copy)]
pub struct Linux<'a> {
    /// The kernel file ("bzImage").
    pub kernel: &'a [u8],
    /// The files the kernel starts with ("initramfs"); may be empty.
    pub ramdisk: &'a [u8],
    pub command_line: &'a str,
}

const SEGMENTS: [u64; 5] = [
    0,
    0,
    0x00AF_9B00_0000_FFFF, // code, 64-bit
    0x00CF_9300_0000_FFFF, // data
    0x008F_8B00_0000_FFFF, // task
];
pub const SEGMENTS_SIZE: u16 = size_of::<[u64; 5]>() as u16;

// Offsets into the kernel file and the settings page.
const SETUP_SECTORS: usize = 0x1F1;
const SIGNATURE: usize = 0x202;
const PROTOCOL: usize = 0x206;
const RAMDISK_ADDRESS_MOST: usize = 0x22C;
const COMMAND_LINE_MOST: usize = 0x238;
const PREFERRED_ADDRESS: usize = 0x258;
const NEEDED_MEMORY: usize = 0x260;

impl Linux<'_> {
    /// Puts everything into memory and returns the address to start at.
    pub fn load(&self, memory: &GuestMemory, acpi_root: u64) -> Result<u64, Error> {
        let kernel = self.kernel;
        let field = |offset: usize, size: usize| -> Result<u64, Error> {
            let mut value = [0; 8];
            value[..size].copy_from_slice(kernel.get(offset..offset + size).ok_or(Error::NotAKernel)?);
            Ok(u64::from_le_bytes(value))
        };
        if field(SIGNATURE, 4)? != u64::from(u32::from_le_bytes(*b"HdrS")) {
            return Err(Error::NotAKernel);
        }
        const HAS_64_BIT_ENTRY: u64 = 1;
        if field(PROTOCOL, 2)? < 0x20C || field(0x236, 2)? & HAS_64_BIT_ENTRY == 0 {
            return Err(Error::TooOld);
        }

        // The file begins with code for 16-bit firmware, which is skipped.
        let sectors = match field(SETUP_SECTORS, 1)? as usize {
            0 => 4,
            sectors => sectors,
        };
        let image = kernel.get((sectors + 1) * 512..).ok_or(Error::NotAKernel)?;
        let address = field(PREFERRED_ADDRESS, 8)?;
        memory.write(address, image)?;
        // The kernel unpacks itself in place, and needs this much room for it.
        let kernel_end = address + field(NEEDED_MEMORY, 4)?.max(image.len() as u64);

        let low = memory.regions()[0].size;
        let mut ramdisk = 0;
        if !self.ramdisk.is_empty() {
            // As high as possible, out of the kernel's way.
            let top = low.min(field(RAMDISK_ADDRESS_MOST, 4)? + 1);
            ramdisk = top.checked_sub(self.ramdisk.len() as u64).ok_or(Error::NotEnoughMemory)? / PAGE * PAGE;
            if ramdisk < kernel_end {
                return Err(Error::NotEnoughMemory);
            }
            memory.write(ramdisk, self.ramdisk)?;
        } else if low < kernel_end {
            return Err(Error::NotEnoughMemory);
        }

        let most = (field(COMMAND_LINE_MOST, 4)?).min(layout::COMMAND_LINE_SIZE - 1) as usize;
        if self.command_line.len() > most {
            return Err(Error::CommandLineTooLong { most });
        }
        memory.write(layout::COMMAND_LINE, self.command_line.as_bytes())?;
        memory.write(layout::COMMAND_LINE + self.command_line.len() as u64, &[0])?;

        // The settings page: the header as the file has it, then our answers.
        let mut settings = [0u8; PAGE as usize];
        let header_end = SIGNATURE + field(0x201, 1)? as usize;
        settings[SETUP_SECTORS..header_end].copy_from_slice(kernel.get(SETUP_SECTORS..header_end).ok_or(Error::NotAKernel)?);
        let mut put = |offset: usize, bytes: &[u8]| settings[offset..][..bytes.len()].copy_from_slice(bytes);
        put(0x070, &acpi_root.to_le_bytes());
        // No screen mode to set, and a boot loader without a number of its own.
        put(0x1FA, &0xFFFFu16.to_le_bytes());
        put(0x210, &[0xFF]);
        put(0x218, &(ramdisk as u32).to_le_bytes());
        put(0x21C, &(self.ramdisk.len() as u32).to_le_bytes());
        put(0x228, &(layout::COMMAND_LINE as u32).to_le_bytes());
        let map = memory_map(memory);
        put(0x1E8, &[map.len() as u8]);
        for (index, (start, size, kind)) in map.iter().enumerate() {
            let entry = [&start.to_le_bytes()[..], &size.to_le_bytes(), &kind.to_le_bytes()].concat();
            put(0x2D0 + index * 20, &entry);
        }
        memory.write(layout::BOOT_PARAMS, &settings)?;

        write_tables(memory)?;
        // The 64-bit entry lies this far into the image.
        Ok(address + 0x200)
    }
}

/// The map of memory: start, size and kind (1: free to use, 2: hands off).
fn memory_map(memory: &GuestMemory) -> Vec<(u64, u64, u32)> {
    const FREE: u32 = 1;
    const RESERVED: u32 = 2;
    let mut map = vec![(0, LOW_MEMORY_END, FREE), (ACPI, ACPI_SIZE, RESERVED)];
    for region in memory.regions() {
        let start = region.address.max(HIGH_MEMORY);
        map.push((start, region.address + region.size - start, FREE));
    }
    map
}

/// The segments and page tables that hold until the kernel has made its own. The page tables show the
/// first 4 GB at their own addresses.
fn write_tables(memory: &GuestMemory) -> Result<(), OutOfRange> {
    memory.write(layout::SEGMENTS, &SEGMENTS.map(u64::to_le_bytes).concat())?;
    const PRESENT_WRITABLE: u64 = 0b11;
    const LARGE: u64 = 1 << 7;
    let (top, third, second) = (layout::PAGE_TABLES, layout::PAGE_TABLES + PAGE, layout::PAGE_TABLES + 2 * PAGE);
    memory.write(top, &(third | PRESENT_WRITABLE).to_le_bytes())?;
    for gigabyte in 0..4 {
        memory.write(third + gigabyte * 8, &((second + gigabyte * PAGE) | PRESENT_WRITABLE).to_le_bytes())?;
    }
    for entry in 0..4 * 512 {
        memory.write(second + entry * 8, &(entry << 21 | PRESENT_WRITABLE | LARGE).to_le_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with a kernel's header and a recognisable body.
    fn kernel() -> Vec<u8> {
        let mut file = vec![0u8; 2 * 512 + 0x300];
        let mut put = |offset: usize, bytes: &[u8]| file[offset..][..bytes.len()].copy_from_slice(bytes);
        put(SETUP_SECTORS, &[1]);
        put(0x201, &[0x66]);
        put(SIGNATURE, b"HdrS");
        put(PROTOCOL, &0x20Fu16.to_le_bytes());
        put(RAMDISK_ADDRESS_MOST, &0x7FFF_FFFFu32.to_le_bytes());
        put(0x236, &1u16.to_le_bytes());
        put(COMMAND_LINE_MOST, &2047u32.to_le_bytes());
        put(PREFERRED_ADDRESS, &0x20_0000u64.to_le_bytes());
        put(NEEDED_MEMORY, &0x1000u32.to_le_bytes());
        put(2 * 512 + 0x200, b"entry");
        file
    }

    #[test]
    fn everything_lands_where_the_kernel_looks() {
        let memory = GuestMemory::new(4 << 20).unwrap();
        let kernel = kernel();
        let linux = Linux { kernel: &kernel, ramdisk: b"files", command_line: "console=ttyS0" };
        let entry = linux.load(&memory, ACPI).unwrap();
        assert_eq!(memory.read_array(entry), Ok(*b"entry"));
        let settings = |offset: u64| memory.read_u32(layout::BOOT_PARAMS + offset).unwrap();
        assert_eq!(settings(0x70), ACPI as u32);
        assert_eq!((settings(0x218), settings(0x21C)), ((4 << 20) - 4096, 5));
        assert_eq!(memory.read_array(u64::from(settings(0x218))), Ok(*b"files"));
        assert_eq!(memory.read_array(u64::from(settings(0x228))), Ok(*b"console=ttyS0\0"));
        assert_eq!(settings(0x1E8) & 0xFF, 3, "low memory, the ACPI tables, and the rest");
        let map = |entry: u64, field: u64| memory.read_u64(layout::BOOT_PARAMS + 0x2D0 + entry * 20 + field).unwrap();
        assert_eq!((map(2, 0), map(2, 8)), (HIGH_MEMORY, (4 << 20) - HIGH_MEMORY));
    }

    #[test]
    fn what_cannot_start_is_refused() {
        let memory = GuestMemory::new(4 << 20).unwrap();
        let kernel = kernel();
        let load = |kernel: &[u8], ramdisk: &[u8], command_line: &str| Linux { kernel, ramdisk, command_line }.load(&memory, 0);
        assert_eq!(load(b"MZ", b"", ""), Err(Error::NotAKernel));
        assert_eq!(load(&kernel[..0x250], b"", ""), Err(Error::NotAKernel), "cut off");
        assert_eq!(load(&kernel, b"", &"x".repeat(2048)), Err(Error::CommandLineTooLong { most: 2047 }));
        assert_eq!(load(&kernel, &vec![0; 2 << 20], ""), Err(Error::NotEnoughMemory), "it would cover the kernel");
        let mut old = kernel.clone();
        old[0x236] = 0;
        assert_eq!(load(&old, b"", ""), Err(Error::TooOld));
    }
}
