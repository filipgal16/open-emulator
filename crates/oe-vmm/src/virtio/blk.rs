//! The disk (section 5.2 of the standard).

use std::sync::Arc;

use crate::disk::{Image, SECTOR};
use crate::record::{Kept, Record};
use crate::virtio::queue::{Chain, Queue};
use crate::virtio::{Device, Kind, Settings};

const READ_ONLY: u64 = 1 << 5;
const PIECES_LIMIT: u64 = 1 << 2;
const BLOCK_SIZE: u64 = 1 << 6;
const FLUSH: u64 = 1 << 9;

const QUEUE: u16 = 256;
/// How many pieces a request may have, next to its head and its status.
const PIECES: u32 = QUEUE as u32 - 2;
/// How much is copied at a time.
const CHUNK: usize = 1 << 20;

// What a request asks for...
const READ: u32 = 0;
const WRITE: u32 = 1;
const SYNC: u32 = 4;
const NAME: u32 = 8;
// ...and the answers.
const DONE: u8 = 0;
const FAILED: u8 = 1;
const UNKNOWN: u8 = 2;

pub struct Disk {
    image: Image,
    /// What Linux shows as the disk's serial number.
    name: String,
    buffer: Vec<u8>,
}

impl Disk {
    pub fn new(image: Image, name: &str) -> Self {
        Self { image, name: name.to_string(), buffer: vec![0; CHUNK] }
    }

    /// Does one request and says how it went.
    fn serve(&mut self, chain: &mut Chain) -> u8 {
        let mut head = [0; 16];
        if chain.read(&mut head) != Ok(16) {
            return FAILED;
        }
        let kind = u32::from_le_bytes(head[..4].try_into().expect("four bytes"));
        let sector = u64::from_le_bytes(head[8..].try_into().expect("eight bytes"));
        let Some(offset) = sector.checked_mul(SECTOR) else { return FAILED };
        let done = match kind {
            READ => self.read(chain, offset),
            WRITE => self.write(chain, offset),
            SYNC => self.image.flush().is_ok(),
            NAME => {
                let mut name = [0; 20];
                let size = self.name.len().min(20);
                name[..size].copy_from_slice(&self.name.as_bytes()[..size]);
                chain.write(&name).is_ok()
            }
            _ => return UNKNOWN,
        };
        if done { DONE } else { FAILED }
    }

    fn read(&mut self, chain: &mut Chain, mut offset: u64) -> bool {
        // The last byte is for the status.
        while let left @ 1.. = chain.writable().saturating_sub(1) {
            let data = &mut self.buffer[..left.min(CHUNK)];
            if self.image.read(offset, data).is_err() || chain.write(data).is_err() {
                return false;
            }
            offset += data.len() as u64;
        }
        true
    }

    fn write(&mut self, chain: &mut Chain, mut offset: u64) -> bool {
        while let left @ 1.. = chain.readable() {
            let data = &mut self.buffer[..left.min(CHUNK)];
            if chain.read(data).is_err() || self.image.write(offset, data).is_err() {
                return false;
            }
            offset += data.len() as u64;
        }
        true
    }
}

/// It is done with every request at once.
impl Kept for Disk {
    fn keep(&mut self, _: &mut Record) {}
}

impl Device for Disk {
    fn kind(&self) -> Kind {
        Kind::Disk
    }

    fn features(&self) -> u64 {
        PIECES_LIMIT | BLOCK_SIZE | FLUSH | if self.image.is_read_only() { READ_ONLY } else { 0 }
    }

    fn queues(&self) -> Vec<u16> {
        vec![QUEUE]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        let mut settings = vec![0; 60];
        settings[..8].copy_from_slice(&(self.image.size() / SECTOR).to_le_bytes());
        settings[12..16].copy_from_slice(&PIECES.to_le_bytes());
        settings[20..24].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        Arc::new(settings)
    }

    fn work(&mut self, queues: &mut [Queue]) {
        let queue = &mut queues[0];
        while let Some(mut chain) = queue.pop() {
            let status = self.serve(&mut chain);
            chain.skip(chain.writable().saturating_sub(1));
            // It fails if there is no memory at the place the guest named; then nobody reads it either.
            let _ = chain.write(&[status]);
            queue.push(chain);
            queue.signal();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk;
    use crate::virtio::queue::tests::queue;

    fn head(kind: u32, sector: u64) -> Vec<u8> {
        [&kind.to_le_bytes()[..], &[0; 4], &sector.to_le_bytes()].concat()
    }

    #[test]
    fn requests_reach_the_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("disk.img");
        disk::create(&path, 8 * 512).unwrap();
        let mut disk = Disk::new(Image::writable(&path).unwrap(), "userdata");
        assert_eq!(disk.features() & READ_ONLY, 0);
        let mut size = [0; 8];
        disk.settings().read(0, &mut size);
        assert_eq!(u64::from_le_bytes(size), 8);

        let (queue, mut driver) = queue(false);
        let mut queues = [queue];
        driver.offer(&[&head(WRITE, 7), &[9; 512]], &[1]);
        disk.work(&mut queues);
        assert_eq!((driver.piece(2, 1), driver.finished()), (vec![DONE], Some(1)));
        driver.offer(&[&head(READ, 7)], &[512, 1]);
        disk.work(&mut queues);
        assert_eq!((driver.piece(1, 512), driver.piece(2, 1)), (vec![9; 512], vec![DONE]));
        driver.offer(&[&head(NAME, 0)], &[20, 1]);
        disk.work(&mut queues);
        assert_eq!((&driver.piece(1, 9)[..], driver.piece(2, 1)), (&b"userdata\0"[..], vec![DONE]));
        // Beyond the end, and something else altogether.
        driver.offer(&[&head(READ, 8)], &[512, 1]);
        disk.work(&mut queues);
        assert_eq!(driver.piece(2, 1), [FAILED]);
        driver.offer(&[&head(77, 0)], &[1]);
        disk.work(&mut queues);
        assert_eq!(driver.piece(1, 1), [UNKNOWN]);
        assert_eq!(driver.interrupts.count(), 5);

        let mut disk = Disk::new(Image::read_only(&path).unwrap(), "system");
        assert_ne!(disk.features() & READ_ONLY, 0);
        driver.offer(&[&head(WRITE, 0), &[1; 512]], &[1]);
        disk.work(&mut queues);
        assert_eq!(driver.piece(2, 1), [FAILED]);
    }
}
