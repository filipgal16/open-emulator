//! The files behind the machine's disks.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

use oe_formats::fileio;

/// The unit in which disks count, whatever their real blocks are.
pub const SECTOR: u64 = 512;

/// A disk that is a file, byte for byte.
pub struct Image {
    file: File,
    size: u64,
    read_only: bool,
}

impl Image {
    /// Opens a disk the guest may only read.
    pub fn read_only(path: &Path) -> Result<Self> {
        Self::from(File::open(path)?, true)
    }

    /// Opens a disk the guest may change. Nobody else can open it for writing in the meantime: two
    /// machines on one disk would destroy it.
    pub fn writable(path: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const SHARE_READ: u32 = 1;
            options.share_mode(SHARE_READ);
        }
        let file = options.open(path)?;
        #[cfg(not(windows))]
        file.try_lock()?;
        Self::from(file, false)
    }

    fn from(file: File, read_only: bool) -> Result<Self> {
        let size = file.metadata()?.len() / SECTOR * SECTOR;
        Ok(Self { file, size, read_only })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn check(&self, offset: u64, size: usize) -> Result<()> {
        match offset.checked_add(size as u64) {
            Some(end) if end <= self.size => Ok(()),
            _ => Err(Error::new(ErrorKind::InvalidInput, "beyond the end of the disk")),
        }
    }

    pub fn read(&self, offset: u64, mut data: &mut [u8]) -> Result<()> {
        self.check(offset, data.len())?;
        let mut at = offset;
        while !data.is_empty() {
            match fileio::read_at(&self.file, data, at)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                count => {
                    data = &mut data[count..];
                    at += count as u64;
                }
            }
        }
        Ok(())
    }

    pub fn write(&self, offset: u64, mut data: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.check(offset, data.len())?;
        let mut at = offset;
        while !data.is_empty() {
            match fileio::write_at(&self.file, data, at)? {
                0 => return Err(ErrorKind::WriteZero.into()),
                count => {
                    data = &data[count..];
                    at += count as u64;
                }
            }
        }
        Ok(())
    }

    /// Gives up the content of a stretch, and its space on the real disk with it.
    pub fn discard(&self, offset: u64, size: u64) -> Result<()> {
        if self.read_only {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.check(offset, usize::try_from(size).map_err(Error::other)?)?;
        // Elsewhere the old content stays, which is allowed too.
        #[cfg(windows)]
        oe_win::system::clear(&self.file, offset, offset + size)?;
        Ok(())
    }

    /// Returns when everything written so far would survive a power cut.
    pub fn flush(&self) -> Result<()> {
        if self.read_only { Ok(()) } else { self.file.sync_data() }
    }
}

/// Makes a new disk full of zeros, which takes space on the real disk only as it is filled, if that can have files with
/// holes. External ones often cannot.
///
/// Fails if the file exists.
pub fn create(path: &Path, size: u64) -> Result<File> {
    let file = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
    // On other systems every file may have holes.
    #[cfg(windows)]
    if oe_win::system::make_sparse(&file).is_err() {
        let free = path.parent().and_then(oe_win::system::free_space);
        if free.is_some_and(|free| free < size) {
            let gb = size.div_ceil(1 << 30);
            return Err(Error::new(ErrorKind::StorageFull, format!("this drive needs {gb} GB of free space for it, because it takes files only whole")));
        }
    }
    let whole = file.set_len(size);
    // Four gigabytes less one byte are the most that a file on a FAT32 drive can have.
    if size > u64::from(u32::MAX) && whole.is_err() {
        whole.map_err(|error| Error::new(error.kind(), format!("{error} Can this drive have files of more than 4 GB? One with FAT32 cannot.")))?;
        return Ok(file);
    }
    whole?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disks_keep_what_is_written_and_nothing_beyond() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("disk.img");
        // Far larger than what may be left on the real disk of a build machine.
        create(&path, 1 << 40).unwrap();
        assert!(create(&path, 512).is_err(), "it exists");
        let disk = Image::writable(&path).unwrap();
        let far = (1 << 40) - 512;
        disk.write(far, &[7; 512]).unwrap();
        disk.flush().unwrap();
        let mut data = [1; 512];
        disk.read(far, &mut data).unwrap();
        assert_eq!(data, [7; 512]);
        disk.read(512, &mut data).unwrap();
        assert_eq!(data, [0; 512]);
        disk.discard(far - 512, 1024).unwrap();
        disk.read(far, &mut data).unwrap();
        // Windows has given the space back. Others may keep what was there.
        assert_eq!(data, [if cfg!(windows) { 0 } else { 7 }; 512]);
        assert!(disk.discard(far, 1024).is_err());
        assert!(disk.write(far + 1, &data).is_err());
        assert!(disk.read(u64::MAX, &mut data).is_err());
        drop(disk);
        let disk = Image::read_only(&path).unwrap();
        assert!(disk.write(0, &data).is_err() && disk.discard(0, 512).is_err());
    }
}
