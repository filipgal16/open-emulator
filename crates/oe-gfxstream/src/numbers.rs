//! Numbers of our own for things that the library forgets in a save.
//!
//! The guest gets ours and never sees the library's. So a number from before the save can be told from a wrong one,
//! and is never given to anything new.

use std::collections::{BTreeMap, BTreeSet};

pub struct Numbers {
    /// The one that was given out last.
    last: u64,
    /// The library's number for each of ours.
    known: BTreeMap<u64, u64>,
    /// Those of ours from before a save that nobody has deleted since.
    old: BTreeSet<u64>,
}

/// What a number stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Thing {
    Known(u64),
    /// From before a save.
    Old,
}

impl Numbers {
    /// OpenGL has only this much room for some numbers.
    const MOST: u64 = u32::MAX as u64;

    pub const fn new() -> Self {
        Self { last: 0, known: BTreeMap::new(), old: BTreeSet::new() }
    }

    /// What has to be saved.
    pub fn write(&self) -> Vec<u8> {
        let count = self.known.len() + self.old.len();
        let numbers = self.known.keys().chain(&self.old);
        [self.last, count as u64].iter().chain(numbers).flat_map(|number| number.to_le_bytes()).collect()
    }

    /// Goes on from there, and returns what comes behind it.
    pub fn read<'a>(&mut self, saved: &'a [u8]) -> Option<&'a [u8]> {
        let (last, saved) = saved.split_first_chunk()?;
        let (count, saved) = saved.split_first_chunk()?;
        let size = usize::try_from(u64::from_le_bytes(*count)).ok()?.checked_mul(8)?;
        let (old, saved) = saved.split_at_checked(size)?;
        let old = old.chunks_exact(8).map(|number| u64::from_le_bytes(number.try_into().expect("eight bytes")));
        *self = Self { last: u64::from_le_bytes(*last), known: BTreeMap::new(), old: old.collect() };
        Some(saved)
    }

    pub fn add(&mut self, theirs: u64) -> u64 {
        loop {
            self.last = self.last % Self::MOST + 1;
            if !self.known.contains_key(&self.last) && !self.old.contains(&self.last) {
                self.known.insert(self.last, theirs);
                return self.last;
            }
        }
    }

    /// For a number that nobody gave out the library gets a zero, and complains as it should.
    pub fn get(&self, number: u64) -> Thing {
        match self.known.get(&number) {
            Some(theirs) => Thing::Known(*theirs),
            None if self.old.contains(&number) => Thing::Old,
            None => Thing::Known(0),
        }
    }

    /// Gives an old number something new to stand for.
    pub fn renew(&mut self, number: u64, theirs: u64) {
        self.old.remove(&number);
        self.known.insert(number, theirs);
    }

    pub fn remove(&mut self, number: u64) -> Option<u64> {
        self.old.remove(&number);
        self.known.remove(&number)
    }

    /// Our number for one of the library's.
    pub fn find(&self, theirs: u64) -> Option<u64> {
        self.known.iter().find(|known| *known.1 == theirs).map(|known| *known.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_from_before_a_save_stay_old() {
        let mut numbers = Numbers::new();
        assert_eq!([10, 20, 30].map(|theirs| numbers.add(theirs)), [1, 2, 3]);
        assert_eq!((numbers.get(2), numbers.find(20)), (Thing::Known(20), Some(2)));
        assert_eq!((numbers.remove(3), numbers.get(3)), (Some(30), Thing::Known(0)));

        let saved = [numbers.write(), b"more".to_vec()].concat();
        assert_eq!(numbers.read(&saved), Some(&b"more"[..]));
        assert_eq!(numbers.add(40), 4, "a number is never used twice");
        assert_eq!([1, 2, 4].map(|number| numbers.get(number)), [Thing::Old, Thing::Old, Thing::Known(40)]);
        assert_eq!([0, 3, 5].map(|number| numbers.get(number)), [Thing::Known(0); 3], "nobody has these numbers");

        numbers.renew(1, 50);
        assert_eq!((numbers.get(1), numbers.remove(1), numbers.get(1)), (Thing::Known(50), Some(50), Thing::Known(0)));
        assert_eq!((numbers.remove(2), numbers.get(2)), (None, Thing::Known(0)), "it was deleted");
        assert_eq!(numbers.read(&saved[..30]), None);
    }

    #[test]
    fn numbers_start_again_at_the_end() {
        let mut numbers = Numbers::new();
        assert_eq!(numbers.add(10), 1);
        numbers.last = Numbers::MOST - 1;
        assert_eq!((numbers.add(20), numbers.add(30)), (Numbers::MOST, 2), "the first is still in use");
    }
}
