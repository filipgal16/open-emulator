//! What the app did and what went wrong, in a file: a windowed program has nowhere else to say it.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Past this the file becomes the older of two and a new one begins.
const FULL: u64 = 2 * 1024 * 1024;

pub struct LogFile {
    path: PathBuf,
    /// The open file and how much is in it. `None` when it cannot be written.
    file: Mutex<Option<(File, u64)>>,
}

impl LogFile {
    /// Goes on with the file from the last run.
    pub fn open(folder: &Path) -> LogFile {
        let path = folder.join("open-emulator.log");
        let _ = std::fs::create_dir_all(folder);
        LogFile { file: Mutex::new(append(&path)), path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, line: &str) {
        let mut file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        if file.as_ref().is_some_and(|(_, size)| *size > FULL) {
            *file = None; // Windows does not rename an open file
            let _ = std::fs::rename(&self.path, self.path.with_extension("old.log"));
            *file = append(&self.path);
        }
        if let Some((file, size)) = file.as_mut() {
            let line = format!("{} {line}\r\n", oe_formats::time::now_iso8601());
            if file.write_all(line.as_bytes()).is_ok() {
                *size += line.len() as u64;
            }
        }
    }
}

fn append(path: &Path) -> Option<(File, u64)> {
    let file = File::options().create(true).append(true).open(path).ok()?;
    let size = file.metadata().map_or(0, |meta| meta.len());
    Some((file, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_goes_on_where_it_was_and_keeps_two_files_at_most() {
        let dir = tempfile::tempdir().unwrap();
        LogFile::open(dir.path()).write("first");
        let log = LogFile::open(dir.path());
        log.write("second");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("first") && text.contains("second"), "{text}");
        let long = "x".repeat(FULL as usize / 4);
        for _ in 0..12 {
            log.write(&long);
        }
        let sizes: Vec<u64> = std::fs::read_dir(dir.path()).unwrap().map(|file| file.unwrap().metadata().unwrap().len()).collect();
        assert_eq!(sizes.len(), 2);
        assert!(sizes.iter().all(|size| *size < FULL * 3 / 2), "{sizes:?}");
    }
}
