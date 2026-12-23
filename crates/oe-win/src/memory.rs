//! Memory that ends where nothing is.
//!
//! Some code is handed an address without being told how much is there. What lies behind the memory is kept
//! empty, so that running past the end stops the program instead of reaching its other memory.

use std::ptr::{NonNull, null};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

/// Zeroed memory, followed by addresses with nothing behind them. Dropping it gives both back.
pub struct Fenced {
    start: NonNull<u8>,
}

// SAFETY: it is only an address; nothing here reads or writes through it.
unsafe impl Send for Fenced {}
// SAFETY: as above.
unsafe impl Sync for Fenced {}

impl Fenced {
    /// `size` bytes of zeros, then `beyond` addresses that must not be touched. None if Windows does not have
    /// that much to give.
    pub fn new(size: usize, beyond: usize) -> Option<Self> {
        let whole = size.checked_add(beyond)?;
        // SAFETY: Windows picks unused addresses, so nothing of ours changes. Reserving them takes no memory.
        let start = unsafe { VirtualAlloc(null(), whole, MEM_RESERVE, PAGE_NOACCESS) };
        let fenced = Self { start: NonNull::new(start.cast())? };
        // SAFETY: the first `size` bytes of the addresses reserved just now.
        let memory = unsafe { VirtualAlloc(start, size, MEM_COMMIT, PAGE_READWRITE) };
        (!memory.is_null()).then_some(fenced)
    }

    pub fn start(&self) -> *mut u8 {
        self.start.as_ptr()
    }
}

impl Drop for Fenced {
    fn drop(&mut self) {
        // SAFETY: reserved by us, given back only here, and nobody has it any more.
        unsafe { VirtualFree(self.start.as_ptr().cast(), 0, MEM_RELEASE) };
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};

    use super::*;

    #[test]
    fn nothing_lies_behind_the_memory() {
        const SIZE: usize = 1 << 16;
        const BEYOND: usize = 1 << 32;
        let fenced = Fenced::new(SIZE, BEYOND).unwrap();
        // What Windows says about an address: where its reservation begins, and whether there is memory.
        let about = |offset: usize| {
            let mut found = MEMORY_BASIC_INFORMATION::default();
            let address = fenced.start().wrapping_add(offset);
            // SAFETY: only asks about the address, and writes the answer to a variable of the right size.
            let written = unsafe { VirtualQuery(address.cast(), &mut found, size_of_val(&found)) };
            assert_eq!(written, size_of_val(&found));
            (found.AllocationBase as usize, found.State)
        };
        let start = fenced.start() as usize;
        assert_eq!(about(SIZE - 1), (start, MEM_COMMIT));
        assert_eq!(about(SIZE), (start, MEM_RESERVE));
        assert_eq!(about(SIZE + BEYOND - 1), (start, MEM_RESERVE));
        // SAFETY: the last byte of the memory.
        assert_eq!(unsafe { *fenced.start().add(SIZE - 1) }, 0);
    }
}
