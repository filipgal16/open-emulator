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

    /// Returns when everything written so far would survive a power cut.
    pub fn flush(&self) -> Result<()> {
        if self.read_only { Ok(()) } else { self.file.sync_data() }
    }
}

/// Makes a new disk full of zeros, which takes space on the real disk only as it is filled.
///
/// Fails if the file exists.
pub fn create(path: &Path, size: u64) -> Result<File> {
    let file = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
    // On other systems every file may have holes.
    #[cfg(windows)]
    oe_win::system::make_sparse(&file)?;
    file.set_len(size)?;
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
        assert!(disk.write(far + 1, &data).is_err());
        assert!(disk.read(u64::MAX, &mut data).is_err());
        drop(disk);
        assert!(Image::read_only(&path).unwrap().write(0, &data).is_err());
    }
}
