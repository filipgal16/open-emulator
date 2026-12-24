//! Makes an ext4 file system, for the partition where Android keeps what the user has. It is empty but for a few
//! small files.
//!
//! Google's system images bring no such partition; their emulator makes one, and so do we. The features
//! are the ones every Linux of the last ten years knows. Android adds the rest itself when it first
//! mounts it: quotas, encryption, reserved space.
//!
//! The format is described in the kernel's `Documentation/filesystems/ext4`.

use std::io::{Result, Seek, SeekFrom, Write};

const BLOCK: u64 = 4096;
const GROUP_BLOCKS: u64 = 8 * BLOCK;
/// What one block group covers. A file system made here is a whole number of them.
pub const GROUP: u64 = GROUP_BLOCKS * BLOCK;
/// Enough for 16 KB of disk for each file, the usual ratio.
const GROUP_INODES: u64 = 8192;
const INODE: u64 = 256;
const TABLE_BLOCKS: u64 = GROUP_INODES * INODE / BLOCK;
/// 64 MB, what Linux takes for a disk of this kind.
const JOURNAL_BLOCKS: u64 = 16384;

const ROOT: u64 = 2;
const JOURNAL: u64 = 8;
const LOST_AND_FOUND: u64 = 11;
/// How many files there are always, counting the ten numbers that are reserved.
const USED_INODES: u64 = 11;
const LOST_AND_FOUND_BLOCKS: u64 = 4;

/// What makes one file system different from the next.
#[derive(Debug, Clone, Copy)]
pub struct Identity {
    pub uuid: [u8; 16],
    /// A secret for the order of names in folders.
    pub hash_seed: [u8; 16],
    /// Seconds since 1970.
    pub now: u32,
}

/// A file or folder that is there from the start.
#[derive(Debug, Clone)]
pub struct Entry<'a> {
    /// Like `/misc/adb`. The folder it is in has to come before it.
    pub path: &'a str,
    /// The permissions alone.
    pub mode: u16,
    pub user: u16,
    pub group: u16,
    /// None for a folder.
    pub content: Option<&'a [u8]>,
}

impl Entry<'_> {
    fn blocks(&self) -> u64 {
        self.content.map_or(1, |content| content.len() as u64).div_ceil(BLOCK).max(1)
    }

    /// The folder it is in, without the slash at the end, and its name.
    fn place(&self) -> (&str, &str) {
        self.path.rsplit_once('/').expect("a path begins with a slash")
    }
}

/// Bytes with values at fixed places.
struct Record(Vec<u8>);

impl Record {
    fn new(size: u64) -> Self {
        Self(vec![0; size as usize])
    }

    fn put(&mut self, offset: usize, bytes: &[u8]) {
        self.0[offset..][..bytes.len()].copy_from_slice(bytes);
    }

    fn u16(&mut self, offset: usize, value: u64) {
        self.put(offset, &(value as u16).to_le_bytes());
    }

    fn u32(&mut self, offset: usize, value: u64) {
        self.put(offset, &(value as u32).to_le_bytes());
    }
}

/// Whether a group begins with a copy of the superblock: 0, 1, and the powers of 3, 5 and 7.
fn has_superblock(group: u64) -> bool {
    let power_of = |base: u64| {
        let mut rest = group;
        while rest > 1 && rest.is_multiple_of(base) {
            rest /= base;
        }
        rest == 1
    };
    group <= 1 || power_of(3) || power_of(5) || power_of(7)
}

/// The shape of a file system of a given size.
struct Shape {
    groups: u64,
    /// The blocks that hold the list of groups.
    list_blocks: u64,
    /// The blocks and the number of what the caller has put in.
    entry_blocks: u64,
    entries: u64,
}

impl Shape {
    /// Where the bookkeeping of a group starts, after the superblock and the list of groups if it has
    /// a copy: a map of the used blocks, a map of the used files, the files themselves.
    fn maps(&self, group: u64) -> u64 {
        group * GROUP_BLOCKS + if has_superblock(group) { 1 + self.list_blocks } else { 0 }
    }

    /// The first block of a group that is free for content.
    fn content(&self, group: u64) -> u64 {
        self.maps(group) + 2 + TABLE_BLOCKS
    }

    /// How many blocks of a group are taken from the start.
    fn used(&self, group: u64) -> u64 {
        let first = if group == 0 { 1 + LOST_AND_FOUND_BLOCKS + JOURNAL_BLOCKS + self.entry_blocks } else { 0 };
        self.content(group) - group * GROUP_BLOCKS + first
    }

    /// How many files a group has.
    fn files(&self, group: u64) -> u64 {
        if group == 0 { USED_INODES + self.entries } else { 0 }
    }
}

/// Writes a file system of `size` bytes, a multiple of [`GROUP`], with a few things in it. `out` has to read as
/// zeros wherever this writes nothing, as a new file does.
///
/// # Panics
/// If `size` is no such number, or above 16 TB, or if the entries are more than a few or in no folder.
pub fn ext4(out: &mut (impl Write + Seek), size: u64, identity: &Identity, entries: &[Entry]) -> Result<()> {
    assert!(size != 0 && size.is_multiple_of(GROUP) && size <= 1 << 44, "{size} bytes make no file system");
    let groups = size / GROUP;
    let entry_blocks = entries.iter().map(Entry::blocks).sum();
    // They share the first blocks of the table with the reserved ones, and the first group with the journal.
    const FIRST_INODES: u64 = 2 * BLOCK / INODE;
    assert!(entries.len() as u64 <= FIRST_INODES - USED_INODES && entry_blocks <= 1024, "too much for a new file system");
    let shape = Shape { groups, list_blocks: (groups * 32).div_ceil(BLOCK), entry_blocks, entries: entries.len() as u64 };
    let mut write = |block: u64, data: &[u8]| -> Result<()> {
        out.seek(SeekFrom::Start(block * BLOCK))?;
        out.write_all(data)
    };

    let root = shape.content(0);
    let (lost_and_found, journal) = (root + 1, root + 1 + LOST_AND_FOUND_BLOCKS);
    const FOLDER: u64 = 0o040000;
    const FILE: u64 = 0o100000;
    let journal_inode = inode(FILE | 0o600, 1, journal, JOURNAL_BLOCKS * BLOCK, identity.now);
    let is_folder = |entry: &Entry| entry.content.is_none();
    // What is in a folder, by its path without the slash at the end.
    let inside = |folder: &str| {
        let numbered = entries.iter().zip(USED_INODES + 1..);
        numbered.filter(|(entry, _)| entry.place().0 == folder).map(|(entry, number)| (number, entry.place().1, is_folder(entry))).collect::<Vec<_>>()
    };
    let folders = |content: &[(u64, &str, bool)]| content.iter().filter(|(_, _, folder)| *folder).count() as u64;

    let mut list = Record::new(shape.list_blocks * BLOCK);
    for group in 0..groups {
        let (at, maps) = (group as usize * 32, shape.maps(group));
        list.u32(at, maps);
        list.u32(at + 4, maps + 1);
        list.u32(at + 8, maps + 2);
        list.u16(at + 12, GROUP_BLOCKS - shape.used(group));
        list.u16(at + 14, GROUP_INODES - shape.files(group));
        list.u16(at + 16, if group == 0 { 2 + entries.iter().filter(|entry| is_folder(entry)).count() as u64 } else { 0 });
        write(maps, &map(shape.used(group), GROUP_BLOCKS))?;
        write(maps + 1, &map(shape.files(group), GROUP_INODES))?;
    }

    let table = shape.maps(0) + 2;
    let mut first_inodes = Record::new(FIRST_INODES * INODE);
    let mut in_root = inside("");
    in_root.insert(0, (LOST_AND_FOUND, "lost+found", true));
    let mut place = |number: u64, inode: &Record| first_inodes.put(((number - 1) * INODE) as usize, &inode.0);
    place(ROOT, &inode(FOLDER | 0o755, 2 + folders(&in_root), root, BLOCK, identity.now));
    place(JOURNAL, &journal_inode);
    place(LOST_AND_FOUND, &inode(FOLDER | 0o700, 2, lost_and_found, LOST_AND_FOUND_BLOCKS * BLOCK, identity.now));
    let mut start = journal + JOURNAL_BLOCKS;
    for (entry, number) in entries.iter().zip(USED_INODES + 1..) {
        let (above, _) = entry.place();
        let parent = entries.iter().position(|other| other.path == above && is_folder(other)).map(|at| USED_INODES + 1 + at as u64);
        let parent = parent.filter(|parent| *parent < number).or(above.is_empty().then_some(ROOT)).expect("its folder comes first");
        let (kind, links, size) = match entry.content {
            Some(content) => (FILE, 1, content.len() as u64),
            None => (FOLDER, 2 + folders(&inside(entry.path)), BLOCK),
        };
        let mut inode = inode(kind | u64::from(entry.mode), links, start, size, identity.now);
        inode.u16(0x02, entry.user.into());
        inode.u16(0x18, entry.group.into());
        place(number, &inode);
        match entry.content {
            Some(content) => write(start, content)?,
            None => write(start, &folder(number, parent, &inside(entry.path)))?,
        }
        start += entry.blocks();
    }
    write(table, &first_inodes.0)?;
    write(root, &folder(ROOT, ROOT, &in_root))?;
    write(lost_and_found, &folder(LOST_AND_FOUND, ROOT, &[]))?;
    for block in 1..LOST_AND_FOUND_BLOCKS {
        let mut empty = Record::new(BLOCK);
        empty.u16(4, BLOCK);
        write(lost_and_found + block, &empty.0)?;
    }
    write(journal, &journal_head(identity))?;

    for group in (0..groups).filter(|group| has_superblock(*group)) {
        let superblock = superblock(&shape, group, &journal_inode, identity);
        // The first block of the disk belongs to boot loaders for its first 1024 bytes.
        let mut block = Record::new(BLOCK);
        block.put(if group == 0 { 1024 } else { 0 }, &superblock.0);
        write(group * GROUP_BLOCKS, &block.0)?;
        write(group * GROUP_BLOCKS + 1, &list.0)?;
    }
    Ok(())
}

/// One block of bits: the first `used` are taken, and so is everything beyond `size`, which does not
/// exist.
fn map(used: u64, size: u64) -> Vec<u8> {
    let mut bits = vec![0u8; BLOCK as usize];
    for bit in (0..used).chain(size..8 * BLOCK) {
        bits[bit as usize / 8] |= 1 << (bit % 8);
    }
    bits
}

/// A file or folder of `size` bytes, whose content is one stretch of blocks.
fn inode(mode: u64, links: u64, start: u64, size: u64, now: u32) -> Record {
    let blocks = size.div_ceil(BLOCK).max(1);
    let mut inode = Record::new(INODE);
    inode.u16(0x00, mode);
    inode.u32(0x04, size);
    for time in [0x08, 0x0C, 0x10, 0x90] {
        inode.u32(time, u64::from(now));
    }
    inode.u16(0x1A, links);
    inode.u32(0x1C, blocks * BLOCK / 512);
    const HAS_EXTENTS: u64 = 0x8_0000;
    inode.u32(0x20, HAS_EXTENTS);
    // The tree of extents, with its one leaf inside the inode.
    inode.u16(0x28, 0xF30A);
    inode.u16(0x2A, 1);
    inode.u16(0x2C, 4);
    inode.u16(0x38, blocks);
    inode.u32(0x3C, start);
    // The size of the fields that ext4 added to ext3.
    inode.u16(0x80, 32);
    inode
}

/// The first block of a folder: the number and the name of each thing in it, and whether that is a folder too.
fn folder(own: u64, parent: u64, content: &[(u64, &str, bool)]) -> Vec<u8> {
    let entries = [&[(own, ".", true), (parent, "..", true)], content].concat();
    let mut block = Record::new(BLOCK);
    let mut at = 0;
    for (index, (inode, name, is_folder)) in entries.iter().enumerate() {
        // The last entry takes the rest of the block.
        let size = if index + 1 == entries.len() { BLOCK as usize - at } else { (8 + name.len()).next_multiple_of(4) };
        block.u32(at, *inode);
        block.u16(at + 4, size as u64);
        block.put(at + 6, &[name.len() as u8, if *is_folder { 2 } else { 1 }]);
        block.put(at + 8, name.as_bytes());
        at += size;
    }
    block.0
}

/// The journal's own superblock. Its numbers have the most significant byte first.
fn journal_head(identity: &Identity) -> Vec<u8> {
    let mut head = Record::new(BLOCK);
    let fields = [(0x00, 0xC03B_3998), (0x04, 4), (0x0C, BLOCK as u32), (0x10, JOURNAL_BLOCKS as u32), (0x14, 1), (0x18, 1), (0x40, 1)];
    for (offset, value) in fields {
        head.put(offset, &u32::to_be_bytes(value));
    }
    head.put(0x30, &identity.uuid);
    head.0
}

fn superblock(shape: &Shape, group: u64, journal: &Record, identity: &Identity) -> Record {
    let blocks = shape.groups * GROUP_BLOCKS;
    let used: u64 = (0..shape.groups).map(|group| shape.used(group)).sum();
    let mut superblock = Record::new(1024);
    let mut wide = |offset, value| superblock.u32(offset, value);
    wide(0x00, shape.groups * GROUP_INODES);
    wide(0x04, blocks);
    wide(0x0C, blocks - used);
    wide(0x10, shape.groups * GROUP_INODES - shape.files(0));
    // Blocks of 1024 << 2 bytes, for data and for allocation.
    wide(0x18, 2);
    wide(0x1C, 2);
    wide(0x20, GROUP_BLOCKS);
    wide(0x24, GROUP_BLOCKS);
    wide(0x28, GROUP_INODES);
    wide(0x30, u64::from(identity.now));
    wide(0x40, u64::from(identity.now));
    wide(0x4C, 1);
    wide(0x54, USED_INODES);
    const HAS_JOURNAL: u64 = 0x4;
    const HAS_ATTRIBUTES: u64 = 0x8;
    const FOLDER_INDEX: u64 = 0x20;
    wide(0x5C, HAS_JOURNAL | HAS_ATTRIBUTES | FOLDER_INDEX);
    const FILE_TYPES: u64 = 0x2;
    const EXTENTS: u64 = 0x40;
    wide(0x60, FILE_TYPES | EXTENTS);
    const FEW_SUPERBLOCKS: u64 = 0x1;
    const LARGE_FILES: u64 = 0x2;
    const HUGE_FILES: u64 = 0x8;
    const MANY_FOLDERS: u64 = 0x20;
    const LARGER_INODES: u64 = 0x40;
    wide(0x64, FEW_SUPERBLOCKS | LARGE_FILES | HUGE_FILES | MANY_FOLDERS | LARGER_INODES);
    wide(0xE0, JOURNAL);
    wide(0x108, u64::from(identity.now));
    const SIGNED_HASH: u64 = 1;
    wide(0x160, SIGNED_HASH);
    // Never check just because it was mounted often.
    superblock.u16(0x36, 0xFFFF);
    superblock.u16(0x38, 0xEF53);
    // Clean, and carry on after errors.
    superblock.u16(0x3A, 1);
    superblock.u16(0x3C, 1);
    superblock.u16(0x58, INODE);
    superblock.u16(0x5A, group);
    superblock.u16(0x15C, 32);
    superblock.u16(0x15E, 32);
    superblock.put(0x68, &identity.uuid);
    superblock.put(0xEC, &identity.hash_seed);
    // The hash "half MD4", and a copy of where the journal lies: its extents and its size.
    superblock.put(0xFC, &[1, 1]);
    superblock.put(0x10C, &journal.0[0x28..0x64]);
    superblock.put(0x10C + 64, &journal.0[0x04..0x08]);
    superblock
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::ext4::{BufferDisk, Ext4Volume, OpenOptions, crc16};

    const IDENTITY: Identity = Identity { uuid: *b"0123456789abcdef", hash_seed: *b"fedcba9876543210", now: 1_700_000_000 };

    const ENTRIES: [Entry; 4] = [
        Entry { path: "/misc", mode: 0o1771, user: 1000, group: 9998, content: None },
        Entry { path: "/misc/keys", mode: 0o750, user: 1000, group: 2000, content: None },
        Entry { path: "/misc/keys/mine", mode: 0o640, user: 1000, group: 2000, content: Some(&[7; 5000]) },
        Entry { path: "/empty", mode: 0o644, user: 0, group: 0, content: Some(b"") },
    ];

    /// The other half of this crate that knows ext4 reads what is made here, once it does not see the features
    /// that it leaves to Linux.
    #[test]
    fn what_is_put_in_can_be_read() {
        let mut disk = Cursor::new(vec![0u8; GROUP as usize]);
        ext4(&mut disk, GROUP, &IDENTITY, &ENTRIES).unwrap();
        let mut disk = disk.into_inner();
        disk[1024 + 0x5C] &= !0x4;
        disk[1024 + 0x64] |= 0x10;
        let mut sum = crc16(0xFFFF, &IDENTITY.uuid);
        sum = crc16(crc16(sum, &0u32.to_le_bytes()), &disk[BLOCK as usize..][..0x1E]);
        disk[BLOCK as usize + 0x1E..][..2].copy_from_slice(&sum.to_le_bytes());
        let mut volume = Ext4Volume::open(BufferDisk::new(&mut disk), OpenOptions::default()).unwrap();
        assert_eq!(volume.read_file("/misc/keys/mine").unwrap(), [7; 5000]);
        assert_eq!(volume.read_file("/empty").unwrap(), b"");
        let names: Vec<_> = volume.read_dir("/misc").unwrap().into_iter().map(|entry| entry.name).collect();
        assert_eq!(names, [".", "..", "keys"]);
        // The journal lies in a reserved file, which the check does not look at.
        let problems = volume.verify().unwrap().problems;
        let others: Vec<_> = problems.iter().filter(|problem| !problem.contains("owned by nothing")).collect();
        assert!(others.is_empty(), "{others:?}");
    }

    #[test]
    fn copies_are_where_linux_looks_for_them() {
        let with_copy: Vec<u64> = (0..130).filter(|group| has_superblock(*group)).collect();
        assert_eq!(with_copy, [0, 1, 3, 5, 7, 9, 25, 27, 49, 81, 125]);
    }

    /// Android's own `e2fsck` is the judge that counts; `oe-vmm`'s Android test asks it. This checks the
    /// sums that can be checked without it.
    #[test]
    fn every_count_agrees_with_the_maps() {
        let mut disk = Cursor::new(vec![0u8; 4 * GROUP as usize]);
        ext4(&mut disk, 4 * GROUP, &IDENTITY, &ENTRIES).unwrap();
        let disk = disk.into_inner();
        assert_eq!(disk.len() as u64, 4 * GROUP, "nothing was written beyond the end");
        let number = |at: u64, size: usize| {
            let mut value = [0; 8];
            value[..size].copy_from_slice(&disk[at as usize..][..size]);
            u64::from_le_bytes(value)
        };
        let block = |number: u64| &disk[(number * BLOCK) as usize..][..BLOCK as usize];
        let free = |map: &[u8]| map.iter().map(|byte| u64::from(byte.count_zeros())).sum::<u64>();
        let (mut free_blocks, mut free_inodes) = (0, 0);
        for group in 0..4 {
            let entry = BLOCK + 32 * group;
            let blocks = free(block(number(entry, 4)));
            let inodes = free(block(number(entry + 4, 4)));
            assert_eq!((number(entry + 12, 2), number(entry + 14, 2)), (blocks, inodes), "group {group}");
            free_blocks += blocks;
            free_inodes += inodes;
        }
        assert_eq!((number(1024 + 0x0C, 4), number(1024 + 0x10, 4)), (free_blocks, free_inodes));
        assert_eq!(number(3 * GROUP + 0x38, 2), 0xEF53, "the third group has a copy");
        assert_eq!(number(3 * GROUP + 0x5A, 2), 3);
        assert_eq!(number(2 * GROUP + 0x38, 2), 0xFFFF, "the second begins with its map");
    }
}
