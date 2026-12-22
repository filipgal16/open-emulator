//! The guest's memory.
//!
//! The guest's processors change it while we read it. So no Rust reference ever points into it: data is
//! copied in and out, and the words that both sides use to signal each other are atomic.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use crate::layout;

pub const PAGE: u64 = 4096;

/// The guest named an address that has no memory behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfRange {
    pub address: u64,
    pub size: u64,
}

impl std::fmt::Display for OutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "there is no memory at 0x{:X}..0x{:X}", self.address, self.address.saturating_add(self.size))
    }
}

impl std::error::Error for OutOfRange {}

/// A stretch of guest addresses with memory behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub address: u64,
    pub size: u64,
    /// Where it lies in this process, counted from the start of the allocation.
    offset: u64,
}

/// Whole pages of this process that a guest may see and change. They start as zeros.
pub struct Pages {
    start: *mut u8,
    layout: Layout,
}

// SAFETY: nobody gets a reference into the pages, only the address of the first.
unsafe impl Send for Pages {}
// SAFETY: as above.
unsafe impl Sync for Pages {}

impl Pages {
    /// None if this PC does not have that much to give.
    ///
    /// # Panics
    /// If `size` is zero or not a number of whole pages.
    pub fn new(size: u64) -> Option<Self> {
        assert!(size != 0 && size.is_multiple_of(PAGE), "memory for a guest comes in whole pages");
        let layout = Layout::from_size_align(usize::try_from(size).ok()?, PAGE as usize).ok()?;
        // SAFETY: the size is not zero. Windows and Linux hand out pages only when they are touched.
        let start = unsafe { alloc_zeroed(layout) };
        (!start.is_null()).then_some(Self { start, layout })
    }

    pub fn start(&self) -> *mut u8 {
        self.start
    }

    pub fn size(&self) -> u64 {
        self.layout.size() as u64
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout, and nobody has it any more.
        unsafe { dealloc(self.start, self.layout) };
    }
}

/// The guest's memory. Clones are the same memory.
#[derive(Clone)]
pub struct GuestMemory {
    pages: Arc<Pages>,
    regions: Arc<[Region]>,
}

impl GuestMemory {
    /// `size` bytes of zeros, with a gap below 4 GB where the devices are.
    ///
    /// # Panics
    /// If `size` is zero or not a number of whole pages, or this PC does not have that much.
    pub fn new(size: u64) -> Self {
        let pages = Pages::new(size).expect("enough memory for the guest");
        let below = size.min(layout::DEVICES);
        let mut regions = vec![Region { address: 0, size: below, offset: 0 }];
        if size > below {
            regions.push(Region { address: layout::ABOVE_DEVICES, size: size - below, offset: below });
        }
        Self { pages: Arc::new(pages), regions: regions.into() }
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// Where the last address with memory ends.
    pub fn end(&self) -> u64 {
        self.regions.last().map_or(0, |region| region.address + region.size)
    }

    /// Where a region lies in this process, for the hypervisor.
    pub fn host(&self, region: &Region) -> *mut u8 {
        // SAFETY: regions lie within the pages.
        unsafe { self.pages.start.add(region.offset as usize) }
    }

    /// Where `size` bytes at a guest address lie in this process.
    fn locate(&self, address: u64, size: u64) -> Result<*mut u8, OutOfRange> {
        for region in self.regions.iter() {
            if let Some(into) = address.checked_sub(region.address)
                && into < region.size
                && size <= region.size - into
            {
                // SAFETY: checked just above to lie within the region.
                return Ok(unsafe { self.host(region).add(into as usize) });
            }
        }
        Err(OutOfRange { address, size })
    }

    /// Copies out of the guest.
    pub fn read(&self, address: u64, data: &mut [u8]) -> Result<(), OutOfRange> {
        let from = self.locate(address, data.len() as u64)?;
        // SAFETY: `locate` checked the range, and guest memory never overlaps Rust's.
        unsafe { std::ptr::copy_nonoverlapping(from, data.as_mut_ptr(), data.len()) };
        Ok(())
    }

    /// Copies into the guest.
    pub fn write(&self, address: u64, data: &[u8]) -> Result<(), OutOfRange> {
        let to = self.locate(address, data.len() as u64)?;
        // SAFETY: as above.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len()) };
        Ok(())
    }

    pub fn read_u16(&self, address: u64) -> Result<u16, OutOfRange> {
        self.read_array(address).map(u16::from_le_bytes)
    }

    pub fn read_u32(&self, address: u64) -> Result<u32, OutOfRange> {
        self.read_array(address).map(u32::from_le_bytes)
    }

    pub fn read_u64(&self, address: u64) -> Result<u64, OutOfRange> {
        self.read_array(address).map(u64::from_le_bytes)
    }

    pub fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], OutOfRange> {
        let mut data = [0; N];
        self.read(address, &mut data)?;
        Ok(data)
    }

    /// Reads a word the guest signals with: everything the guest wrote before it is visible after.
    pub fn load_u16(&self, address: u64) -> Result<u16, OutOfRange> {
        Ok(self.atomic_u16(address)?.load(Ordering::Acquire))
    }

    /// Writes a word the guest watches: everything written before it is visible to whoever sees it.
    pub fn store_u16(&self, address: u64, value: u16) -> Result<(), OutOfRange> {
        self.atomic_u16(address)?.store(value, Ordering::Release);
        Ok(())
    }

    fn atomic_u16(&self, address: u64) -> Result<&AtomicU16, OutOfRange> {
        let word = self.locate(address, 2)?;
        if !address.is_multiple_of(2) {
            return Err(OutOfRange { address, size: 2 });
        }
        // SAFETY: in range, aligned (regions start on whole pages), alive as long as `self`, and
        // atomics may be shared with anyone, the guest included.
        Ok(unsafe { AtomicU16::from_ptr(word.cast()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_comes_back_and_the_edges_hold() {
        let memory = GuestMemory::new(2 * PAGE);
        memory.write(PAGE - 2, &[1, 2, 3, 4]).unwrap();
        assert_eq!(memory.read_u32(PAGE - 2), Ok(0x0403_0201));
        assert_eq!(memory.load_u16(PAGE), Ok(0x0403));
        memory.write(2 * PAGE - 1, &[9]).unwrap();
        assert_eq!(memory.write(2 * PAGE - 1, &[9, 9]), Err(OutOfRange { address: 2 * PAGE - 1, size: 2 }));
        assert!(memory.read_u16(u64::MAX).is_err(), "an address that wraps around is no address");
        assert!(memory.load_u16(1).is_err(), "a signal word lies on an even address");
    }

    #[test]
    fn memory_makes_way_for_the_devices() {
        // Not touched, so this costs address space only.
        let memory = GuestMemory::new(layout::DEVICES + 4 * PAGE);
        let [low, high] = memory.regions() else { panic!("two regions") };
        assert_eq!((low.address, low.size), (0, layout::DEVICES));
        assert_eq!((high.address, high.size), (layout::ABOVE_DEVICES, 4 * PAGE));
        assert!(memory.write(layout::DEVICES, &[1]).is_err());
        memory.write(layout::ABOVE_DEVICES, &[7]).unwrap();
        assert_eq!(memory.read_array(layout::ABOVE_DEVICES), Ok([7]));
    }
}
