//! A machine that was saved, in the folder of its device.
//!
//! `saved.memory` is the guest's memory in pieces, each packed by itself, so that several threads can work on it.
//! `saved.state` is everything else: a [`Head`], what was drawn, and the [`Rest`].
//!
//! Both are good for one time. When the guest goes on it changes its disks, and what it remembered of them before is
//! no longer true. So they are thrown away in the last moment before that, and stay if this PC cannot start the machine
//! right now.
//!
//! Nobody waits until these files are on the disk, which can take many times as long as all the rest. If the power
//! fails before that, the checksums tell, and the guest starts from the beginning.

use std::fs::File;
use std::io::{Error, ErrorKind, Result, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::UNIX_EPOCH;

use oe_formats::fileio;
#[cfg(windows)]
use oe_win::packer::Packer;

use crate::bus::lock;
use crate::memory::{GuestMemory, PAGE, Pages};
use crate::record::{Damaged, Kept, Record};
use crate::together::together;

const MEMORY: &str = "saved.memory";
const STATE: &str = "saved.state";
/// The state while it is written.
const NEW: &str = "saved.new";
/// The state when it is no longer good. On some drives a file keeps its name until nobody has it open any more, and the
/// renderer has.
const USED: &str = "saved.old";

/// How much room the head has.
const HEAD: usize = 1 << 16;

/// What the state begins with, once everything is written.
const MARK: u64 = u64::from_le_bytes(*b"open-vmm");

/// How large the pieces are.
const PIECE: usize = 1 << 18;

#[derive(Default)]
struct Head {
    mark: u64,
    made_of: Vec<u8>,
    rest: Piece,
}

#[derive(Default)]
struct Rest {
    memory: Packed,
    /// The checksums of what was drawn.
    drawn: Vec<u32>,
    record: Vec<u8>,
}

/// Where a part of a file is.
#[derive(Default)]
struct Piece {
    place: u64,
    size: usize,
    sum: u32,
}

/// Where the guest's memory is in its file.
#[derive(Default)]
struct Packed {
    /// How much there is of it when it is unpacked.
    size: u64,
    /// One without any size is full of zeros. One that is as large as before is not packed.
    pieces: Vec<Piece>,
}

impl Kept for Head {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.mark, &mut self.made_of, &mut self.rest]);
    }
}

impl Kept for Rest {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.memory, &mut self.drawn, &mut self.record]);
    }
}

impl Kept for Piece {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.place, &mut self.size, &mut self.sum]);
    }
}

impl Kept for Packed {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.size, &mut self.pieces]);
    }
}

/// Where a machine is saved.
#[derive(Clone)]
pub struct Shelf {
    folder: PathBuf,
    made_of: String,
    disks: Vec<PathBuf>,
}

/// What a machine needs to go on.
pub struct Saved {
    /// It is all there when `filling` has ended.
    pub memory: GuestMemory,
    pub filling: JoinHandle<Result<()>>,
    /// The renderer finds in this file what it has put there.
    pub pictures: File,
    pub record: Record,
}

/// A machine that is being saved.
pub struct Saving {
    shelf: Shelf,
    memory: File,
    state: File,
}

impl Shelf {
    /// `made_of` says everything that has to be the same when the machine goes on. `disks` are the files that the guest
    /// writes to: nobody else may change them in between.
    pub fn new(folder: &Path, made_of: String, disks: Vec<PathBuf>) -> Self {
        Self { folder: folder.to_path_buf(), made_of, disks }
    }

    /// What has to be the same, with the disks as they are now.
    fn made_of(&self) -> Vec<u8> {
        self.disks.iter().fold(self.made_of.clone(), |all, disk| all + "\n" + &about(disk)).into_bytes()
    }

    /// Loads what was saved here, if there is something and it fits. It has to be [thrown away](Self::clear) before the
    /// guest goes on. If it is of no use, that has happened already.
    pub fn load(&self) -> Result<Option<Saved>> {
        let state = match File::open(self.folder.join(STATE)) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            state => state?,
        };
        let saved = self.read(state);
        let is_useless = match &saved {
            Ok(saved) => saved.is_none(),
            Err(error) => error.get_ref().is_some_and(|error| error.is::<Damaged>()),
        };
        if is_useless {
            self.clear()?;
        }
        saved
    }

    fn read(&self, state: File) -> Result<Option<Saved>> {
        let mut head = Head::default();
        head.keep(&mut Record::written(fileio::read_up_to(&state, 0, HEAD).map_err(Error::other)?));
        if head.mark != MARK {
            return Ok(None);
        }
        if head.made_of != self.made_of() {
            note!("what was saved does not fit any more");
            return Ok(None);
        }
        let end = head.rest.place.checked_add(head.rest.size as u64);
        if head.rest.place < HEAD as u64 || end != Some(state.metadata()?.len()) {
            return Err(Error::other(Damaged));
        }
        let mut rest = Rest::default();
        let mut record = Record::written(read(&state, &head.rest)?);
        rest.keep(&mut record);
        record.check().map_err(Error::other)?;
        let Packed { size, pieces } = rest.memory;
        let makes_sense = size != 0 && size.is_multiple_of(PAGE) && size.div_ceil(PIECE as u64) == pieces.len() as u64;
        if !makes_sense || rest.drawn != sums(&state, head.rest.place)? {
            return Err(Error::other(Damaged));
        }
        let memory = GuestMemory::new(size).ok_or(ErrorKind::OutOfMemory)?;
        let file = File::open(self.folder.join(MEMORY)).map_err(|error| match error.kind() {
            // Somebody has removed it, and it does not come back.
            ErrorKind::NotFound => Error::other(Damaged),
            _ => error,
        })?;
        let to = memory.clone();
        let filling = std::thread::spawn(move || fill(to.pages(), &pieces, &file));
        Ok(Some(Saved { memory, filling, pictures: state, record: Record::written(rest.record) }))
    }

    /// Throws away what was saved here. After this nobody can go on from it, not even if its files stay.
    pub fn clear(&self) -> Result<()> {
        let path = |name| self.folder.join(name);
        let mut options = File::options();
        options.write(true);
        // Only these few bytes have to be on the disk before the machine goes on. The rest of the file may still be on
        // its way there, and waiting for it takes as long as the disk likes.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
            options.custom_flags(FILE_FLAG_WRITE_THROUGH);
        }
        match options.open(path(STATE)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            state => {
                let state = state?;
                fileio::write_all(&state, 0, &[0; size_of::<u64>()]).map_err(Error::other)?;
                #[cfg(not(windows))]
                state.sync_all()?;
            }
        }
        let _ = std::fs::rename(path(STATE), path(USED));
        for name in [STATE, USED, NEW, MEMORY] {
            let _ = std::fs::remove_file(path(name));
        }
        Ok(())
    }

    /// Makes room for a machine with so much memory.
    pub fn begin(&self, size: u64) -> Result<Saving> {
        let create = |name| File::options().read(true).write(true).create(true).truncate(true).open(self.folder.join(name));
        let (memory, mut state) = (create(MEMORY)?, create(NEW)?);
        // It gets smaller when it is packed, and what was drawn has to fit in as well. A disk that is too full for all
        // of it says so here, and not in the middle.
        memory.set_len(size)?;
        memory.set_len(0)?;
        state.set_len(HEAD as u64)?;
        state.seek(SeekFrom::End(0))?;
        Ok(Saving { shelf: self.clone(), memory, state })
    }
}

impl Saving {
    /// Where the renderer puts what was drawn, from the place that this file is at.
    pub fn pictures(&self) -> Result<File> {
        self.state.try_clone()
    }

    /// Writes down the guest's memory.
    fn pack(&self, pages: &Pages) -> Result<Packed> {
        let end = &Mutex::new(0);
        let count = pages.size().div_ceil(PIECE as u64) as usize;
        let pieces = together::<_, Error, _>(count, || {
            let mut packer = Packer::new()?;
            let (mut data, mut packed) = (vec![0; PIECE], vec![0; PIECE]);
            Ok(move |index| {
                let (offset, size) = part(pages, index);
                let data = &mut data[..size];
                pages.read(offset, data);
                if data.iter().all(|byte| *byte == 0) {
                    return Ok(Piece::default());
                }
                let data = match packer.pack(data, &mut packed[..size - 1]) {
                    Some(size) => &packed[..size],
                    None => data,
                };
                let sum = crc32fast::hash(data);
                let mut end = lock(end);
                fileio::write_all(&self.memory, *end, data).map_err(Error::other)?;
                *end += data.len() as u64;
                Ok(Piece { place: *end - data.len() as u64, size: data.len(), sum })
            })
        })?;
        Ok(Packed { size: pages.size(), pieces })
    }

    /// Writes the rest. Nobody may change the guest's memory meanwhile, and its disks have to be closed.
    pub fn finish(mut self, memory: &GuestMemory, record: Record) -> Result<()> {
        // No checksum tells whether these are complete. They come first, while little else waits for the PC's disk.
        for disk in &self.shelf.disks {
            File::options().write(true).open(disk)?.sync_all()?;
        }
        let memory = self.pack(memory.pages())?;
        let place = self.state.seek(SeekFrom::End(0))?;
        let rest = written(&mut Rest { memory, drawn: sums(&self.state, place)?, record: record.finish() });
        fileio::write_all(&self.state, place, &rest).map_err(Error::other)?;
        let rest = Piece { place, size: rest.len(), sum: crc32fast::hash(&rest) };
        let head = written(&mut Head { mark: MARK, made_of: self.shelf.made_of(), rest });
        if head.len() > HEAD {
            return Err(Error::other("the head has no room for what the machine is made of"));
        }
        fileio::write_all(&self.state, 0, &head).map_err(Error::other)?;
        std::fs::rename(self.shelf.folder.join(NEW), self.shelf.folder.join(STATE))
    }
}

/// Fills the guest's memory, which is still full of zeros.
fn fill(pages: &Pages, pieces: &[Piece], file: &File) -> Result<()> {
    together(pieces.len(), || {
        let mut packer = Packer::new()?;
        let mut data = vec![0; PIECE];
        Ok(move |index: usize| {
            let (offset, size) = part(pages, index);
            let piece = &pieces[index];
            if piece.size != 0 {
                let packed = read(file, piece)?;
                if packed.len() == size {
                    pages.write(offset, &packed);
                } else {
                    packer.unpack(&packed, &mut data[..size])?;
                    pages.write(offset, &data[..size]);
                }
            }
            Ok(())
        })
    })
    .map(drop)
}

/// Where a piece of the memory begins, and how large it is.
fn part(pages: &Pages, index: usize) -> (u64, usize) {
    let offset = index as u64 * PIECE as u64;
    (offset, (pages.size() - offset).min(PIECE as u64) as usize)
}

fn read(file: &File, piece: &Piece) -> Result<Vec<u8>> {
    let data = fileio::read_exact(file, piece.place, piece.size).map_err(Error::other)?;
    if crc32fast::hash(&data) == piece.sum { Ok(data) } else { Err(Error::other(Damaged)) }
}

/// The checksums of what lies between the head and the rest.
fn sums(state: &File, end: u64) -> Result<Vec<u32>> {
    const AT_ONCE: usize = 1 << 20;
    let size = end.checked_sub(HEAD as u64).ok_or(Error::other(Damaged))? as usize;
    together(size.div_ceil(AT_ONCE), || {
        Ok(|index| {
            let start = index * AT_ONCE;
            let data = fileio::read_exact(state, (HEAD + start) as u64, AT_ONCE.min(size - start));
            data.map(|data| crc32fast::hash(&data)).map_err(Error::other)
        })
    })
}

fn written(what: &mut impl Kept) -> Vec<u8> {
    let mut record = Record::default();
    what.keep(&mut record);
    record.finish()
}

/// What tells a file from another one, or from itself after a change: its name, its size, and when it was changed.
pub fn about(path: &Path) -> String {
    let details = std::fs::metadata(path).and_then(|file| Ok((file.len(), file.modified()?)));
    let details = details.map(|(size, time)| (size, time.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()));
    format!("{} {details:?}", path.display())
}

/// Only Windows brings one along. Elsewhere the memory stays as large as it is.
#[cfg(not(windows))]
struct Packer;

#[cfg(not(windows))]
impl Packer {
    fn new() -> Result<Self> {
        Ok(Self)
    }

    fn pack(&mut self, _: &[u8], _: &mut [u8]) -> Option<usize> {
        None
    }

    fn unpack(&mut self, _: &[u8], _: &mut [u8]) -> Result<()> {
        Err(Error::other(Damaged))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::Duration;

    use super::*;

    /// A little more than two pieces.
    const SIZE: u64 = 2 * PIECE as u64 + PAGE;
    /// In the last one.
    const LAST: u64 = SIZE - 4;

    /// Saves a machine that remembers one number and has drawn one picture.
    fn save(shelf: &Shelf, memory: &GuestMemory, mut number: u32, picture: &[u8]) {
        let saving = shelf.begin(SIZE).unwrap();
        let mut pictures = saving.pictures().unwrap();
        let mut place = pictures.stream_position().unwrap();
        pictures.write_all(picture).unwrap();
        let mut record = Record::default();
        record.keep([&mut number, &mut place]);
        saving.finish(memory, record).unwrap();
    }

    /// Takes it out again: the memory, the number, the picture, and the file that the picture is in.
    fn take(shelf: &Shelf) -> Option<(GuestMemory, u32, Vec<u8>, File)> {
        let Saved { memory, filling, pictures, mut record } = shelf.load().unwrap()?;
        filling.join().unwrap().unwrap();
        shelf.clear().unwrap();
        let (mut number, mut place) = (0, 0);
        record.keep([&mut number, &mut place]);
        record.check().unwrap();
        let picture = fileio::read_exact(&pictures, place, 7).unwrap();
        Some((memory, number, picture, pictures))
    }

    #[test]
    fn a_machine_is_taken_once_and_can_be_saved_again() {
        let folder = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(folder.path(), "all".to_string(), Vec::new());
        assert!(take(&shelf).is_none(), "nothing was saved yet");
        let memory = GuestMemory::new(SIZE).unwrap();
        memory.write(PAGE, &[1, 2, 3]).unwrap();
        // One piece stays empty, and one has too little order in it to be packed.
        let noise: Vec<u8> = (0..PAGE as u32 / 4).flat_map(|number| crc32fast::hash(&number.to_le_bytes()).to_le_bytes()).collect();
        memory.write(LAST + 4 - PAGE, &noise).unwrap();
        let last: [u8; 4] = noise[noise.len() - 4..].try_into().unwrap();
        save(&shelf, &memory, 5, b"picture");
        // The next ones are saved while the files that they came from are still open.
        let mut open = Vec::new();
        for (round, picture) in [(5, b"picture"), (6, b"changed"), (7, b"at last")] {
            let (memory, number, drawn, pictures) = take(&shelf).unwrap();
            assert_eq!((number, &drawn[..]), (round, &picture[..]));
            assert_eq!(memory.read_array(PAGE), Ok([1, 2, 3 + (round - 5) as u8]));
            assert_eq!((memory.read_u64(PIECE as u64), memory.read_array(LAST)), (Ok(0), Ok(last)));
            assert!(shelf.load().unwrap().is_none(), "it is taken");
            memory.write(PAGE + 2, &[4 + (round - 5) as u8]).unwrap();
            let next = if round == 5 { b"changed" } else { b"at last" };
            save(&shelf, &memory, round + 1, next);
            open.push((memory, pictures));
        }
        drop(open);
        shelf.clear().unwrap();
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_what_fits_is_taken() {
        let folder = tempfile::tempdir().unwrap();
        let disk = folder.path().join("disk.img");
        std::fs::write(&disk, "one").unwrap();
        let shelf = |made_of: &str| Shelf::new(folder.path(), made_of.to_string(), vec![disk.clone()]);
        let memory = GuestMemory::new(SIZE).unwrap();
        let save = || save(&shelf("all"), &memory, 1, b"picture");
        save();
        // Somebody may look at it and then not be able to start it.
        assert!(shelf("all").load().unwrap().is_some());
        assert!(take(&shelf("all")).is_some());
        save();
        assert!(take(&shelf("all else")).is_none());
        assert!(take(&shelf("all")).is_none(), "nobody will ever go on from there any more");
        save();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&disk, "two").unwrap();
        assert!(take(&shelf("all")).is_none(), "the disk is another one");

        // One that was not finished.
        let shelf = shelf("all");
        let mut unfinished = shelf.begin(SIZE).unwrap();
        unfinished.state.write_all(b"something").unwrap();
        drop(unfinished);
        std::fs::rename(folder.path().join(NEW), folder.path().join(STATE)).unwrap();
        assert!(take(&shelf).is_none());
        std::fs::write(folder.path().join(STATE), "nonsense").unwrap();
        assert!(take(&shelf).is_none());
    }

    #[test]
    fn what_the_disk_has_lost_is_noticed() {
        let folder = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(folder.path(), "all".to_string(), Vec::new());
        let memory = GuestMemory::new(SIZE).unwrap();
        memory.write(LAST, &[1, 2, 3, 4]).unwrap();
        let end = |name: &str| std::fs::metadata(folder.path().join(name)).unwrap().len() - 1;
        // The memory, the picture, and the rest.
        for (name, place) in [(MEMORY, None), (STATE, Some(HEAD as u64 + 3)), (STATE, None)] {
            save(&shelf, &memory, 1, b"picture");
            let place = place.unwrap_or_else(|| end(name));
            let file = File::options().read(true).write(true).open(folder.path().join(name)).unwrap();
            let byte = fileio::read_exact(&file, place, 1).unwrap()[0];
            fileio::write_all(&file, place, &[!byte]).unwrap();
            drop(file);
            match shelf.load() {
                Ok(saved) => assert!(name == MEMORY && saved.unwrap().filling.join().unwrap().is_err()),
                Err(error) => {
                    assert!(name == STATE && error.to_string().contains("damaged"), "{error}");
                    assert!(shelf.load().unwrap().is_none(), "it is of no use");
                }
            }
        }

        // The end of a file is missing.
        for (name, size) in [(MEMORY, None), (STATE, None), (STATE, Some(HEAD as u64 + 1))] {
            save(&shelf, &memory, 1, b"picture");
            let size = size.unwrap_or_else(|| end(name));
            File::options().write(true).open(folder.path().join(name)).unwrap().set_len(size).unwrap();
            assert!(shelf.load().map_or(true, |saved| saved.unwrap().filling.join().unwrap().is_err()), "{size} bytes of {name}");
        }
    }

    #[test]
    fn a_machine_that_has_no_room_stays_as_it_is() {
        let folder = tempfile::tempdir().unwrap();
        let shelf = Shelf::new(folder.path(), "all".to_string(), Vec::new());
        // As with a disk that is full, only quicker.
        std::fs::create_dir(folder.path().join(MEMORY)).unwrap();
        assert!(shelf.begin(SIZE).is_err());
        shelf.clear().unwrap();
        std::fs::remove_dir(folder.path().join(MEMORY)).unwrap();
        assert!(shelf.begin(SIZE).is_ok());
    }
}
