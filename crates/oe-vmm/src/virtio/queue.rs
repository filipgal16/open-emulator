//! A queue: two rings in the guest's memory. In one the guest hands us pieces of its memory to read or to
//! fill, in the other we hand them back.
//!
//! The layout is the standard's "split virtqueue" (section 2.7), with indirect descriptors and event
//! indices.

use std::sync::atomic::{Ordering, fence};

use crate::memory::{GuestMemory, OutOfRange};
use crate::record::{Kept, Record};
use crate::virtio::pci::Line;

/// Where the guest put a queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Place {
    pub size: u16,
    pub descriptors: u64,
    pub available: u64,
    pub used: u64,
}

impl Kept for Place {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.size, &mut self.descriptors, &mut self.available, &mut self.used]);
    }
}

// The flags of a descriptor.
const NEXT: u16 = 1;
const WRITABLE: u16 = 2;
const INDIRECT: u16 = 4;

/// The most pieces one request may have. Linux stays far below; a guest that links its descriptors in a
/// circle must not keep us busy for ever.
const PIECES_MOST: usize = 4096;

pub struct Queue {
    place: Place,
    memory: GuestMemory,
    line: Line,
    /// Both sides say from which entry on they want to be told, instead of "always" or "never".
    event_index: bool,
    enabled: bool,
    next_available: u16,
    next_used: u16,
    /// Where `next_used` was when we last thought about an interrupt.
    told: u16,
    /// What the guest had not taken at the last [`Queue::remind`] begins here.
    left: Option<u16>,
}

/// One request: pieces of memory to read, then pieces to fill.
pub struct Chain {
    head: u16,
    memory: GuestMemory,
    readable: Pieces,
    writable: Pieces,
    written: u32,
}

/// Pieces of guest memory that are used up from the front.
#[derive(Default)]
struct Pieces {
    list: Vec<(u64, u32)>,
    first: usize,
}

impl Pieces {
    fn left(&self) -> usize {
        self.list[self.first..].iter().map(|piece| piece.1 as usize).sum()
    }

    /// The next piece of at most `most` bytes.
    fn take(&mut self, most: usize) -> Option<(u64, usize)> {
        while let Some(piece) = self.list.get_mut(self.first) {
            if piece.1 == 0 {
                self.first += 1;
                continue;
            }
            let size = most.min(piece.1 as usize);
            let address = piece.0;
            piece.0 += size as u64;
            piece.1 -= size as u32;
            return Some((address, size));
        }
        None
    }
}

impl Chain {
    /// How many bytes are left to read.
    pub fn readable(&self) -> usize {
        self.readable.left()
    }

    /// How many bytes are left to fill.
    pub fn writable(&self) -> usize {
        self.writable.left()
    }

    /// Copies the next bytes out, as many as there are, and says how many.
    pub fn read(&mut self, data: &mut [u8]) -> Result<usize, OutOfRange> {
        let mut done = 0;
        while done < data.len()
            && let Some((address, size)) = self.readable.take(data.len() - done)
        {
            self.memory.read(address, &mut data[done..done + size])?;
            done += size;
        }
        Ok(done)
    }

    /// Passes over bytes that were to be filled.
    pub fn skip(&mut self, mut count: usize) {
        while count > 0
            && let Some((_, size)) = self.writable.take(count)
        {
            count -= size;
        }
    }

    /// Copies bytes in, as many as fit, and says how many.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, OutOfRange> {
        let mut done = 0;
        while done < data.len()
            && let Some((address, size)) = self.writable.take(data.len() - done)
        {
            self.memory.write(address, &data[done..done + size])?;
            done += size;
        }
        self.written += done as u32;
        Ok(done)
    }
}

impl Queue {
    pub fn new(place: Place, memory: GuestMemory, line: Line, event_index: bool) -> Self {
        Self { place, memory, line, event_index, enabled: true, next_available: 0, next_used: 0, told: 0, left: None }
    }

    /// Says whether the guest uses this queue at all. One it does not use never has requests.
    pub fn enabled(self, enabled: bool) -> Self {
        Self { enabled, ..self }
    }

    /// How many requests were handed back, which is all that has to be known to go on: all requests after those are
    /// taken again.
    pub fn done(&self) -> u16 {
        self.next_used
    }

    /// Goes on after so many requests.
    pub fn after(self, done: u16) -> Self {
        Self { next_available: done, next_used: done, told: done, ..self }
    }

    /// Tells the guest to look at the queue, whether it wants to know or not.
    pub fn alert(&self) {
        self.line.raise();
    }

    /// Tells the guest again if it has taken nothing since the last call, although there was something, and says whether
    /// that was so. If one interrupt got lost, the guest would never ask for another. This is for a guest that always
    /// wants to be told.
    pub fn remind(&mut self) -> bool {
        let taken = if self.event_index { self.asks_from().ok() } else { None };
        let left = taken.filter(|taken| *taken != self.next_used);
        let again = left.is_some() && left == self.left;
        self.left = left;
        if again {
            self.alert();
        }
        again
    }

    /// How many requests can be with us at once.
    pub fn size(&self) -> u16 {
        self.place.size
    }

    /// The next request, if there is one. After `None`, the guest rings the bell for the next.
    pub fn pop(&mut self) -> Option<Chain> {
        if !self.enabled {
            return None;
        }
        // Addresses outside memory end up here as "nothing there": the guest broke its own queue.
        self.try_pop().ok().flatten()
    }

    fn try_pop(&mut self) -> Result<Option<Chain>, OutOfRange> {
        let mut offered = self.memory.load_u16(self.place.available + 2)?;
        if offered == self.next_available {
            if !self.event_index {
                return Ok(None);
            }
            // Ask for the bell at the next request, then look again: it may have come just before.
            self.memory.store_u16(self.used_entry(self.place.size), self.next_available)?;
            fence(Ordering::SeqCst);
            offered = self.memory.load_u16(self.place.available + 2)?;
            if offered == self.next_available {
                return Ok(None);
            }
        }
        // More requests than the queue holds cannot wait: the guest broke its own queue.
        if offered.wrapping_sub(self.next_available) > self.place.size {
            return Ok(None);
        }
        let slot = u64::from(self.next_available % self.place.size);
        let head = self.memory.read_u16(self.place.available + 4 + 2 * slot)?;
        self.next_available = self.next_available.wrapping_add(1);
        let (readable, writable) = self.collect(head).unwrap_or_default();
        Ok(Some(Chain { head, memory: self.memory.clone(), readable, writable, written: 0 }))
    }

    /// Follows the descriptors from `head`. A chain that breaks the rules has no pieces at all.
    fn collect(&self, head: u16) -> Result<(Pieces, Pieces), OutOfRange> {
        let (mut readable, mut writable) = (Pieces::default(), Pieces::default());
        let (mut table, mut length, mut index) = (self.place.descriptors, u32::from(self.place.size), head);
        let mut indirect = false;
        for _ in 0..PIECES_MOST {
            if u32::from(index) >= length {
                break;
            }
            let descriptor: [u8; 16] = self.memory.read_array(table + 16 * u64::from(index))?;
            let field = |at: usize| u16::from_le_bytes([descriptor[at], descriptor[at + 1]]);
            let address = u64::from_le_bytes(descriptor[..8].try_into().expect("eight bytes"));
            let size = u32::from_le_bytes(descriptor[8..12].try_into().expect("four bytes"));
            let (flags, next) = (field(12), field(14));
            if flags & INDIRECT != 0 {
                if indirect || flags & NEXT != 0 {
                    break;
                }
                // The descriptor names a table with the real ones.
                (table, length, index, indirect) = (address, size / 16, 0, true);
                continue;
            }
            let pieces = if flags & WRITABLE != 0 { &mut writable } else { &mut readable };
            pieces.list.push((address, size));
            if flags & NEXT == 0 {
                return Ok((readable, writable));
            }
            index = next;
        }
        Ok(Default::default())
    }

    /// Where entry `index` of the used ring is. The one past the end is the word in which we say when to
    /// ring.
    fn used_entry(&self, index: u16) -> u64 {
        self.place.used + 4 + 8 * u64::from(index)
    }

    /// Hands a request back.
    pub fn push(&mut self, chain: Chain) {
        self.push_all([chain]);
    }

    /// Hands several back at once: the guest sees either none of them or all.
    pub fn push_all(&mut self, chains: impl IntoIterator<Item = Chain>) {
        for chain in chains {
            self.enter(&chain);
        }
        let _ = self.memory.store_u16(self.place.used + 2, self.next_used);
    }

    fn enter(&mut self, chain: &Chain) {
        let entry = [u32::from(chain.head), chain.written].map(u32::to_le_bytes).concat();
        let at = self.used_entry(self.next_used % self.place.size);
        self.next_used = self.next_used.wrapping_add(1);
        // It fails only if the queue itself lies outside memory, and then nobody waits for it.
        let _ = self.memory.write(at, &entry);
    }

    /// Tells the guest about what was handed back, if it wants to know.
    pub fn signal(&mut self) {
        if self.next_used != self.told && self.wants_interrupt().unwrap_or(false) {
            self.line.raise();
        }
        self.told = self.next_used;
    }

    fn wants_interrupt(&self) -> Result<bool, OutOfRange> {
        fence(Ordering::SeqCst);
        if self.event_index {
            // Whether that entry is among those handed back since we last looked.
            Ok(self.next_used.wrapping_sub(self.asks_from()?).wrapping_sub(1) < self.next_used.wrapping_sub(self.told))
        } else {
            const NEVER: u16 = 1;
            Ok(self.memory.load_u16(self.place.available)? & NEVER == 0)
        }
    }

    /// The entry from which on the guest wants to be told. It has taken those before it.
    fn asks_from(&self) -> Result<u16, OutOfRange> {
        self.memory.load_u16(self.place.available + 4 + 2 * u64::from(self.place.size))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::virtio::pci::tests::Counter;

    /// The guest's side of a queue of eight entries at the start of memory.
    pub(crate) struct Driver {
        pub memory: GuestMemory,
        pub interrupts: Arc<Counter>,
        next: u16,
        seen: u16,
    }

    const PLACE: Place = Place { size: 8, descriptors: 0, available: 0x100, used: 0x200 };
    /// Where the pieces go: 4 KB for each descriptor.
    pub(crate) const PIECES: u64 = 0x1_0000;

    pub(crate) fn queue(event_index: bool) -> (Queue, Driver) {
        let memory = GuestMemory::new(1 << 20).unwrap();
        let interrupts = Arc::new(Counter::default());
        let line = Line::for_test(interrupts.clone());
        (Queue::new(PLACE, memory.clone(), line, event_index), Driver { memory, interrupts, next: 0, seen: 0 })
    }

    impl Driver {
        /// Offers a request: pieces with content to read, then sizes of pieces to fill.
        pub fn offer(&mut self, readable: &[&[u8]], writable: &[u32]) {
            let head = self.next % 8;
            let count = readable.len() + writable.len();
            for index in 0..count {
                let address = PIECES + 4096 * index as u64;
                let (size, mut flags) = match readable.get(index) {
                    Some(content) => {
                        self.memory.write(address, content).unwrap();
                        (content.len() as u32, 0)
                    }
                    None => (writable[index - readable.len()], WRITABLE),
                };
                flags |= if index + 1 < count { NEXT } else { 0 };
                self.describe(((head as usize + index) % 8) as u64, address, size, flags, (head + index as u16 + 1) % 8);
            }
            self.memory.write(PLACE.available + 4 + 2 * u64::from(self.next % 8), &head.to_le_bytes()).unwrap();
            self.next += 1;
            self.memory.store_u16(PLACE.available + 2, self.next).unwrap();
        }

        /// The queue in a machine that goes on from a saved one.
        pub fn again(&self, queue: &Queue) -> Queue {
            Queue::new(PLACE, self.memory.clone(), Line::for_test(self.interrupts.clone()), queue.event_index).after(queue.done())
        }

        pub fn describe(&self, index: u64, address: u64, size: u32, flags: u16, next: u16) {
            let descriptor =
                [&address.to_le_bytes()[..], &size.to_le_bytes(), &flags.to_le_bytes(), &next.to_le_bytes()].concat();
            self.memory.write(PLACE.descriptors + 16 * index, &descriptor).unwrap();
        }

        /// The size the device says it wrote, for the next request it handed back.
        pub fn finished(&mut self) -> Option<u32> {
            if self.memory.load_u16(PLACE.used + 2).unwrap() == self.seen {
                return None;
            }
            let entry = PLACE.used + 4 + 8 * u64::from(self.seen % 8);
            self.seen += 1;
            Some(self.memory.read_u32(entry + 4).unwrap())
        }

        /// What the device wrote into piece `index`.
        pub fn piece(&self, index: u64, size: usize) -> Vec<u8> {
            let mut data = vec![0; size];
            self.memory.read(PIECES + 4096 * index, &mut data).unwrap();
            data
        }
    }

    #[test]
    fn a_request_goes_round() {
        let (mut queue, mut driver) = queue(false);
        assert!(queue.pop().is_none());
        driver.offer(&[b"hel", b"lo"], &[2, 10]);
        let mut chain = queue.pop().unwrap();
        assert_eq!((chain.readable(), chain.writable()), (5, 12));
        let mut data = [0; 8];
        assert_eq!(chain.read(&mut data), Ok(5));
        assert_eq!(&data[..5], b"hello");
        assert_eq!(chain.write(b"abcd"), Ok(4));
        queue.push(chain);
        queue.signal();
        assert_eq!((driver.finished(), driver.finished()), (Some(4), None));
        assert_eq!((driver.piece(2, 2), driver.piece(3, 2)), (b"ab".to_vec(), b"cd".to_vec()));
        assert_eq!(driver.interrupts.count(), 1);
        queue.signal();
        assert_eq!(driver.interrupts.count(), 1, "nothing new to tell");
    }

    #[test]
    fn interrupts_come_when_the_guest_asked_for_them() {
        let (mut queue, mut driver) = queue(true);
        let mut round = |requests: usize, ask_from: u16| {
            driver.memory.store_u16(PLACE.available + 4 + 2 * 8, ask_from).unwrap();
            for _ in 0..requests {
                driver.offer(&[b"x"], &[]);
                let chain = queue.pop().unwrap();
                queue.push(chain);
            }
            assert!(queue.pop().is_none());
            queue.signal();
            // The device has asked for the bell at the request after these.
            assert_eq!(driver.memory.load_u16(PLACE.used + 4 + 8 * 8), Ok(driver.next));
            driver.interrupts.count()
        };
        assert_eq!(round(3, 0), 1, "asked from the first one on");
        assert_eq!(round(2, 0), 1, "that was then");
        assert_eq!(round(1, 5), 2, "asked for the sixth");
        assert_eq!(round(2, 9), 2, "asked for the tenth, and this was the eighth");
    }

    #[test]
    fn a_guest_that_missed_an_interrupt_is_told_again() {
        let (mut queue, mut driver) = queue(true);
        let takes = |driver: &Driver, count: u16| driver.memory.store_u16(PLACE.available + 4 + 2 * 8, count).unwrap();
        let mut give = |queue: &mut Queue| {
            driver.offer(&[b"x"], &[]);
            let chain = queue.pop().unwrap();
            queue.push(chain);
            queue.signal();
        };
        assert!(!queue.remind());
        give(&mut queue);
        assert!(!queue.remind(), "it has had no time yet");
        give(&mut queue);
        assert!(queue.remind(), "it took neither");
        takes(&driver, 1);
        assert!(!queue.remind(), "it is slow, but at it");
        takes(&driver, 2);
        assert!(!queue.remind() && !queue.remind(), "it has everything");
        // The first of the two interrupts from above, and the one that was to be repeated.
        assert_eq!(driver.interrupts.count(), 2);
    }

    #[test]
    fn a_table_of_descriptors_counts_as_one() {
        let (mut queue, mut driver) = queue(false);
        driver.offer(&[b"placeholder"], &[]);
        let entry = |address: u64, size: u32, flags: u16, next: u16| {
            [&address.to_le_bytes()[..], &size.to_le_bytes(), &flags.to_le_bytes(), &next.to_le_bytes()].concat()
        };
        driver.memory.write(0x8000, &[entry(PIECES, 4, NEXT, 1), entry(PIECES + 4096, 6, WRITABLE, 0)].concat()).unwrap();
        driver.describe(0, 0x8000, 32, INDIRECT, 0);
        let chain = queue.pop().unwrap();
        assert_eq!((chain.readable(), chain.writable()), (4, 6));
    }

    #[test]
    fn a_guest_cannot_have_more_requests_waiting_than_the_queue_holds() {
        for event_index in [false, true] {
            let (mut queue, mut driver) = queue(event_index);
            driver.offer(&[b"x"], &[]);
            driver.memory.store_u16(PLACE.available + 2, 9).unwrap();
            assert!(queue.pop().is_none());
            driver.memory.store_u16(PLACE.available + 2, 8).unwrap();
            assert!(queue.pop().is_some());
        }
    }

    #[test]
    fn a_broken_guest_gets_nothing_and_breaks_nothing() {
        let (mut queue, mut driver) = queue(false);
        // A circle.
        driver.offer(&[b"x"], &[]);
        driver.describe(0, PIECES, 1, NEXT, 0);
        // A descriptor that does not exist.
        driver.offer(&[b"x"], &[]);
        driver.describe(1, PIECES, 1, NEXT, 99);
        for _ in 0..2 {
            let chain = queue.pop().unwrap();
            assert_eq!((chain.readable(), chain.writable()), (0, 0));
            queue.push(chain);
        }
        // Memory that does not exist.
        driver.offer(&[b"x"], &[]);
        driver.describe(2, 1 << 40, 1, 0, 0);
        assert!(queue.pop().unwrap().read(&mut [0]).is_err());
    }
}
