//! What a machine writes down so that it can go on another time.
//!
//! Every part of the machine has one function, [`keep`](Kept::keep), which names what that part has to remember, in
//! order. A [`Record`] either writes that down or puts back what was written, so the two cannot drift apart. It
//! holds nothing about its own layout: only the program that wrote a record can read it.
//!
//! The guest's memory is too much for a record. It goes to [a file of its own](crate::saved).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::memory::{PAGE, Pages};

/// Something that a [`Record`] can hold.
pub trait Kept {
    /// Writes it down, or puts back what was written.
    fn keep(&mut self, record: &mut Record);

    /// Does the same with many in a row.
    fn keep_all(all: &mut [Self], record: &mut Record)
    where
        Self: Sized,
    {
        all.iter_mut().for_each(|one| one.keep(record));
    }
}

/// A record while it is written, or while it is read.
#[derive(Default)]
pub struct Record {
    bytes: Vec<u8>,
    /// While it is read.
    reading: Option<Reading>,
}

#[derive(Default)]
struct Reading {
    /// How much has been read.
    done: usize,
    damaged: bool,
    /// Windows could not give what was needed to read it. The rest makes no sense then.
    is_short: bool,
}

/// A record that ends too early or too late, or says something that cannot be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Damaged;

impl std::fmt::Display for Damaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the saved machine is damaged")
    }
}

impl std::error::Error for Damaged {}

impl Record {
    /// A record that was written, to be read.
    pub fn written(bytes: Vec<u8>) -> Self {
        Self { bytes, reading: Some(Reading::default()) }
    }

    pub fn is_read(&self) -> bool {
        self.reading.is_some()
    }

    /// Says that what was read cannot be right.
    pub fn damaged(&mut self) {
        if let Some(reading) = &mut self.reading {
            reading.damaged = true;
        }
    }

    /// Says that Windows cannot give now what is needed to read this. Another time it may.
    pub fn short(&mut self) {
        self.damaged();
        if let Some(reading) = &mut self.reading {
            reading.is_short = true;
        }
    }

    /// Whether it could only not be read [now](Self::short).
    pub fn is_short(&self) -> bool {
        self.reading.as_ref().is_some_and(|reading| reading.is_short)
    }

    /// Keeps several things, one after the other.
    pub fn keep<const N: usize>(&mut self, parts: [&mut dyn Kept; N]) {
        for part in parts {
            part.keep(self);
        }
    }

    pub fn bytes(&mut self, data: &mut [u8]) {
        let Some(reading) = &mut self.reading else { return self.bytes.extend_from_slice(data) };
        match self.bytes.get(reading.done..reading.done + data.len()) {
            Some(bytes) => {
                data.copy_from_slice(bytes);
                reading.done += data.len();
            }
            None => reading.damaged = true,
        }
    }

    /// Keeps how many there are of something. Each of them takes at least one byte.
    fn count(&mut self, count: usize) -> usize {
        let mut count = count as u64;
        count.keep(self);
        let Some(reading) = &mut self.reading else { return count as usize };
        if count > (self.bytes.len() - reading.done) as u64 {
            reading.damaged = true;
        }
        if reading.damaged { 0 } else { count as usize }
    }

    /// Keeps `size` bytes of memory, whole pages, if they are there. Nobody may change them meanwhile.
    pub fn pages(&mut self, pages: &mut Option<Arc<Pages>>, size: u64) {
        let mut is_there = pages.is_some();
        is_there.keep(self);
        if self.is_read() {
            let makes_sense = is_there && size != 0 && size.is_multiple_of(PAGE);
            *pages = if makes_sense { Pages::new(size).map(Arc::new) } else { None };
            match pages {
                None if makes_sense => self.short(),
                None if is_there => self.damaged(),
                _ => {}
            }
        }
        let Some(pages) = pages else { return };
        for offset in (0..size).step_by(PAGE as usize) {
            let mut page = [0; PAGE as usize];
            if !self.is_read() {
                pages.read(offset, &mut page);
            }
            // Programs take more than they use.
            let mut is_used = page != [0; PAGE as usize];
            is_used.keep(self);
            if is_used {
                self.bytes(&mut page);
                if self.is_read() {
                    pages.write(offset, &page);
                }
            }
        }
    }

    /// Puts another one behind this one. Both are being written.
    pub fn add(&mut self, other: Record) {
        self.bytes.extend(other.bytes);
    }

    /// Ends the writing.
    pub fn finish(self) -> Vec<u8> {
        self.bytes
    }

    /// Ends the reading. Nothing may be left.
    pub fn check(self) -> Result<(), Damaged> {
        let whole = self.reading.is_some_and(|reading| !reading.damaged && reading.done == self.bytes.len());
        if whole { Ok(()) } else { Err(Damaged) }
    }
}

macro_rules! numbers {
    ($($number:ty)*) => {$(
        impl Kept for $number {
            fn keep(&mut self, record: &mut Record) {
                let mut bytes = self.to_le_bytes();
                record.bytes(&mut bytes);
                *self = Self::from_le_bytes(bytes);
            }
        }
    )*};
}

numbers!(i8 u16 u32 u64);

impl Kept for u8 {
    fn keep(&mut self, record: &mut Record) {
        record.bytes(std::slice::from_mut(self));
    }

    /// Many bytes in a row are nothing special.
    fn keep_all(all: &mut [Self], record: &mut Record) {
        record.bytes(all);
    }
}

impl Kept for usize {
    fn keep(&mut self, record: &mut Record) {
        let mut number = *self as u64;
        number.keep(record);
        *self = number as usize;
    }
}

impl Kept for bool {
    fn keep(&mut self, record: &mut Record) {
        let mut byte = u8::from(*self);
        byte.keep(record);
        *self = byte != 0;
    }
}

impl<T: Kept, const N: usize> Kept for [T; N] {
    fn keep(&mut self, record: &mut Record) {
        T::keep_all(self, record);
    }
}

impl<A: Kept, B: Kept> Kept for (A, B) {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.0, &mut self.1]);
    }
}

impl<A: Kept, B: Kept, C: Kept> Kept for (A, B, C) {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.0, &mut self.1, &mut self.2]);
    }
}

impl<T: Kept + Default> Kept for Option<T> {
    fn keep(&mut self, record: &mut Record) {
        let mut is_there = self.is_some();
        is_there.keep(record);
        if record.is_read() {
            *self = is_there.then(T::default);
        }
        if let Some(value) = self {
            value.keep(record);
        }
    }
}

impl<T: Kept + Default> Kept for Vec<T> {
    fn keep(&mut self, record: &mut Record) {
        let count = record.count(self.len());
        self.resize_with(count, T::default);
        T::keep_all(self, record);
    }
}

impl<T: Kept + Default> Kept for VecDeque<T> {
    fn keep(&mut self, record: &mut Record) {
        let count = record.count(self.len());
        self.resize_with(count, T::default);
        T::keep_all(self.make_contiguous(), record);
    }
}

impl<K: Kept + Default + Ord, V: Kept + Default> Kept for BTreeMap<K, V> {
    fn keep(&mut self, record: &mut Record) {
        let mut all: Vec<(K, V)> = std::mem::take(self).into_iter().collect();
        all.keep(record);
        self.extend(all);
    }
}

/// For the tests of everything that is kept.
#[cfg(test)]
pub mod test {
    use super::*;

    /// A record that is to be read, with what `keep` writes.
    pub fn write(keep: impl FnOnce(&mut Record)) -> Record {
        let mut record = Record::default();
        keep(&mut record);
        Record::written(record.finish())
    }

    /// Has `to` read what `from` writes.
    pub fn pass<T: Kept + ?Sized>(from: &mut T, to: &mut T) {
        let mut record = write(|record| from.keep(record));
        to.keep(&mut record);
        assert_eq!(record.check(), Ok(()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Things = (Vec<u16>, Option<[u8; 3]>, (VecDeque<bool>, (usize, i8), BTreeMap<u32, bool>));

    fn things() -> Things {
        (vec![1, 2, 3], Some([7, 8, 9]), ([true, false].into(), (1 << 40, -5), [(5, true), (6, false)].into()))
    }

    #[test]
    fn everything_comes_back() {
        let mut after = (vec![9; 10], None, Default::default());
        test::pass(&mut things(), &mut after);
        assert_eq!(after, things());
    }

    #[test]
    fn a_damaged_record_is_noticed() {
        let mut record = Record::default();
        things().keep(&mut record);
        let bytes = record.finish();
        let read = |bytes: Vec<u8>| {
            let mut record = Record::written(bytes);
            Things::default().keep(&mut record);
            record.check()
        };
        assert_eq!(read(bytes.clone()), Ok(()));
        for length in 0..bytes.len() {
            assert_eq!(read(bytes[..length].to_vec()), Err(Damaged), "{length} bytes");
        }
        assert_eq!(read([&bytes[..], &[0]].concat()), Err(Damaged), "one too many");
        // A list that is said to be longer than everything there is must not take memory first.
        assert_eq!(read([&u64::MAX.to_le_bytes()[..], &bytes].concat()), Err(Damaged));
    }

    #[test]
    fn pages_come_back() {
        const SIZE: u64 = 3 * PAGE;
        let with = |last: u8| {
            let pages = Arc::new(Pages::new(SIZE).unwrap());
            pages.write(SIZE - 1, &[last]);
            Some(pages)
        };
        let mut bytes = test::write(|record| {
            for mut pages in [with(1), None, with(2)] {
                record.pages(&mut pages, SIZE);
            }
        })
        .finish();
        assert!(bytes.len() as u64 <= 2 * PAGE + 10, "pages that were never used take no room");
        let read = |bytes: &[u8], size| {
            let mut record = Record::written(bytes.to_vec());
            let mut after = [None, with(5), None];
            after.iter_mut().for_each(|pages| record.pages(pages, size));
            let last = |pages: Arc<Pages>| {
                let mut last = [0];
                pages.read(SIZE - 1, &mut last);
                last[0]
            };
            record.check().map(|()| after.map(|pages| pages.map(last)))
        };
        assert_eq!(read(&bytes, SIZE), Ok([Some(1), None, Some(2)]));
        for size in [0, SIZE - 1, 1 << 60] {
            assert_eq!(read(&bytes, size), Err(Damaged));
        }
        // The last one is only more than there is now.
        let is_short = |size| {
            let mut record = Record::written(bytes.clone());
            record.pages(&mut None, size);
            record.is_short()
        };
        assert_eq!([0, SIZE - 1, SIZE, 1 << 60].map(is_short), [false, false, false, true]);
        bytes.pop();
        assert_eq!(read(&bytes, SIZE), Err(Damaged));
    }
}
