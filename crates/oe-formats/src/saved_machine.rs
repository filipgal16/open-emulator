//! The machine the emulator saves as it closes, put right before it is started again.
//!
//! A saved Android is a QEMU snapshot inside one of the device's qcow2 disks. With Windows' own
//! hypervisor, saving it can lose an interrupt: one that its processor has accepted and is about to
//! take at that very moment. The saved interrupt controller has it down as being handled, while the
//! processor has never heard of it, so it is being handled for good, and no interrupt that is less
//! urgent reaches that processor again. Whatever waits for one stands still: the disks, adb, the
//! clock. That is an Android that hangs when it is restored, wholly or in part, and the busier it
//! was when it was saved, the likelier it is.
//!
//! So every interrupt that is being handled is put back among the waiting ones, and its processor
//! takes it as if it had just come. One that really was being handled is then handled twice, which
//! is harmless: the second time there is nothing left to do.

use crate::bytes::{put_u32be, u16be, u32be, u64be};
use crate::{fail, ReadAt, Result, WriteAt};

/// Where a cluster is, in an entry of a qcow2 table. The other bits are flags.
const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;
const COMPRESSED: u64 = 1 << 62;
const ALL_ZERO: u64 = 1;
/// How much of a saved machine is looked at. Its processors come first, at about 4 KB each.
const FRONT: u64 = 1 << 20;

/// What QEMU writes before a device's part of the machine, and after it.
const SECTION: u8 = 0x04;
const SECTION_END: u8 = 0x7e;
/// Before something more about the device, which is there only now and then.
const SUBSECTION: u8 = 0x05;

/// In an `apic` section: the interrupts being handled and those waiting, a bit for each of 256.
const HANDLING: usize = 13;
const WAITING: usize = 77;
/// In a `cpu_common` section: what the processor has to look into, and the bit that stands for its
/// interrupt controller.
const REQUESTS: usize = 4;
const INTERRUPT: u32 = 2;

/// Puts back the interrupts that were lost when the emulator saved `snapshot`, and says how many
/// there were. `None` when the machine is not in this disk: each of the device's disks has the
/// snapshot, and one of them has the machine too.
///
/// Anything that is not laid out exactly as expected is an error, and is left as it is.
pub fn put_back_lost_interrupts<D: ReadAt + WriteAt + ?Sized>(disk: &mut D, snapshot: &str) -> Result<Option<usize>> {
    let Some(machine) = find_machine(disk, snapshot)? else { return Ok(None) };
    let controllers = sections(&machine.front, b"apic", 3, 181)?;
    let processors = sections(&machine.front, b"cpu_common", 1, 8)?;
    if controllers.is_empty() || controllers.len() != processors.len() {
        fail!("the saved machine has {} processors and {} interrupt controllers", processors.len(), controllers.len());
    }

    let mut mended = machine.front.clone();
    let mut lost = 0;
    for (controller, processor) in controllers.into_iter().zip(processors) {
        for word in (0..32).step_by(4) {
            let (handling, waiting) = (controller + HANDLING + word, controller + WAITING + word);
            let stuck = u32be(&mended, handling);
            if stuck == 0 {
                continue;
            }
            lost += stuck.count_ones() as usize;
            let (others, requests) = (u32be(&mended, waiting), u32be(&mended, processor + REQUESTS));
            put_u32be(&mut mended, handling, 0);
            put_u32be(&mut mended, waiting, others | stuck);
            put_u32be(&mut mended, processor + REQUESTS, requests | INTERRUPT);
        }
    }
    let size = machine.cluster_size;
    for ((was, is), &offset) in machine.front.chunks(size).zip(mended.chunks(size)).zip(&machine.clusters) {
        if was != is {
            disk.write_at(offset, is)?;
        }
    }
    Ok(Some(lost))
}

/// The first part of a saved machine, and where in the disk each cluster of it is.
struct Machine {
    front: Vec<u8>,
    clusters: Vec<u64>,
    cluster_size: usize,
}

fn find_machine<D: ReadAt + ?Sized>(disk: &mut D, snapshot: &str) -> Result<Option<Machine>> {
    let header = exactly(disk, 0, 72)?;
    if !header.starts_with(b"QFI\xfb") {
        fail!("not a qcow2 disk");
    }
    let cluster_bits = u32be(&header, 20);
    if !(9..=21).contains(&cluster_bits) {
        fail!("a qcow2 disk cannot have clusters of 2^{cluster_bits} bytes");
    }
    let cluster_size = 1u64 << cluster_bits;
    let disk_size = u64be(&header, 24);

    let (count, mut at) = (u32be(&header, 60), u64be(&header, 64));
    let mut found = None;
    for _ in 0..count {
        let entry = exactly(disk, at, 40)?;
        let (id, name, extra) = (usize::from(u16be(&entry, 12)), usize::from(u16be(&entry, 14)), u32be(&entry, 36) as usize);
        if extra > 1024 {
            fail!("the list of snapshots is damaged");
        }
        let rest = exactly(disk, at + 40, extra + id + name)?;
        // The second, longer field came later.
        let size = if extra >= 8 { u64be(&rest, 0) } else { u64::from(u32be(&entry, 32)) };
        if &rest[extra + id..] == snapshot.as_bytes() && size > 0 {
            found = Some((u64be(&entry, 0), u64::from(u32be(&entry, 8)), size));
            break;
        }
        at += (40 + rest.len()).next_multiple_of(8) as u64;
    }
    let Some((tables, table_count, machine_size)) = found else { return Ok(None) };

    // The machine is kept as if the disk went on after its end, from the next table on.
    let per_table = cluster_size / 8;
    let first = disk_size.div_ceil(cluster_size * per_table);
    let length = machine_size.min(FRONT);
    let (mut front, mut clusters) = (Vec::new(), Vec::new());
    for n in 0..length.div_ceil(cluster_size) {
        let table = first + n / per_table;
        if table >= table_count {
            fail!("the saved machine goes on past the snapshot's own tables");
        }
        let table = u64be(&exactly(disk, tables + table * 8, 8)?, 0) & OFFSET;
        if table == 0 {
            fail!("part of the saved machine is missing");
        }
        let entry = u64be(&exactly(disk, table + n % per_table * 8, 8)?, 0);
        if entry & OFFSET == 0 || entry & (COMPRESSED | ALL_ZERO) != 0 {
            fail!("part of the saved machine is missing or compressed");
        }
        let wanted = (length - n * cluster_size).min(cluster_size);
        front.extend(exactly(disk, entry & OFFSET, wanted as usize)?);
        clusters.push(entry & OFFSET);
    }
    if !front.starts_with(b"QEVM\0\0\0\x03") {
        fail!("the saved machine does not begin as one");
    }
    Ok(Some(Machine { front, clusters, cluster_size: cluster_size as usize }))
}

/// Where the content of each section called `name` starts, the first processor's first.
///
/// A section is its kind, its number, the length of its name, the name, whose it is, the version of
/// its layout, the content, and its end with the number once more.
fn sections(machine: &[u8], name: &[u8], version: u32, length: usize) -> Result<Vec<usize>> {
    let mut found = Vec::new();
    let title = [&[name.len() as u8], name].concat();
    let around = 5 + title.len() + 8;
    for at in 0..machine.len().saturating_sub(around + length + 5) {
        if machine[at] != SECTION || !machine[at + 5..].starts_with(&title) {
            continue;
        }
        let content = at + around;
        let end = content + length;
        let ends = machine[end] == SUBSECTION || machine[end] == SECTION_END && machine[end + 1..end + 5] == machine[at + 1..at + 5];
        if u32be(machine, content - 8) as usize != found.len() || u32be(machine, content - 4) != version || !ends {
            fail!("the saved machine's {} is laid out in a way this app does not know", String::from_utf8_lossy(name));
        }
        found.push(content);
    }
    Ok(found)
}

fn exactly<D: ReadAt + ?Sized>(disk: &mut D, offset: u64, length: usize) -> Result<Vec<u8>> {
    let data = disk.read_at(offset, length)?;
    if data.len() != length {
        fail!("the disk ends at {}, in the middle of what is read", offset + data.len() as u64);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{snapshot_disk, SavedProcessor};

    /// One whose second processor lost interrupt 34, with 40 waiting behind it, and whose third lost
    /// two, with nothing waiting.
    fn frozen() -> Vec<u8> {
        snapshot_disk(
            "default_boot",
            Some(&[
                SavedProcessor { handling: &[], waiting: &[253], requests: 2 },
                SavedProcessor { handling: &[34], waiting: &[40], requests: 0 },
                SavedProcessor { handling: &[33, 236], waiting: &[], requests: 0x100 },
            ]),
        )
    }

    #[test]
    fn a_lost_interrupt_waits_again_and_its_processor_is_told() {
        let mut disk = frozen();
        assert_eq!(put_back_lost_interrupts(&mut disk, "default_boot"), Ok(Some(3)));
        let mended = snapshot_disk(
            "default_boot",
            Some(&[
                SavedProcessor { handling: &[], waiting: &[253], requests: 2 },
                SavedProcessor { handling: &[], waiting: &[34, 40], requests: 2 },
                SavedProcessor { handling: &[], waiting: &[33, 236], requests: 0x102 },
            ]),
        );
        assert!(disk == mended, "that, and nothing else in the disk");
        assert_eq!(put_back_lost_interrupts(&mut disk, "default_boot"), Ok(Some(0)));
        assert!(disk == mended, "a machine with nothing lost is not written to");
    }

    #[test]
    fn a_disk_without_the_machine_is_passed_over() {
        assert_eq!(put_back_lost_interrupts(&mut frozen(), "another"), Ok(None));
        assert_eq!(put_back_lost_interrupts(&mut snapshot_disk("default_boot", None), "default_boot"), Ok(None));
    }

    #[test]
    fn what_is_not_as_expected_is_an_error_and_left_alone() {
        let find = |disk: &[u8], bytes: &[u8]| disk.windows(bytes.len()).position(|found| found == bytes).unwrap();
        let changed = |what: &str, change: &dyn Fn(&mut Vec<u8>)| {
            let mut disk = frozen();
            change(&mut disk);
            let before = disk.clone();
            assert!(put_back_lost_interrupts(&mut disk, "default_boot").is_err(), "{what}");
            assert!(disk == before, "{what}");
        };
        changed("another kind of file", &|disk| disk[0] = b'P');
        changed("cut short", &|disk| disk.truncate(disk.len() - 600));
        changed("another version of the controller's layout", &|disk| {
            let at = find(disk, b"\x04apic");
            disk[at + 12] = 4;
        });
        changed("not a saved machine", &|disk| {
            let at = find(disk, b"QEVM");
            disk[at] = b'?';
        });
        assert!(put_back_lost_interrupts(&mut snapshot_disk("default_boot", Some(&[])), "default_boot").is_err(), "no processors");
        assert!(put_back_lost_interrupts(&mut Vec::new(), "default_boot").is_err());
    }
}
