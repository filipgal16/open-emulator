//! Saving everything that programs in the guest have drawn with, and getting it back.
//!
//! Most of it the library writes in one go. The textures it hands over one by one. After loading it asks for each
//! when it is first needed: for some at once, for others long after the guest goes on. So their file stays open.
//!
//! What is lost: whatever programs made with Vulkan.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::mem::offset_of;
use std::os::windows::fs::FileExt;
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::Error;
use crate::api::opengl;
use crate::cpp::{Function, Other, Shared, Target};
use crate::renderer::Renderer;

/// What the library writes to or reads from: an object of its class `Stream`.
#[repr(C)]
pub struct Stream<'a> {
    table: &'static StreamTable,
    place: Place<'a>,
    problem: Option<io::Error>,
}

enum Place<'a> {
    To(&'a mut dyn Write),
    From(&'a mut dyn Read),
}

#[repr(C)]
struct StreamTable {
    delete: Other,
    read: unsafe extern "C" fn(*mut Stream<'_>, *mut u8, u64) -> i64,
    write: unsafe extern "C" fn(*mut Stream<'_>, *const u8, u64) -> i64,
    /// Newer versions ask here whether anything went wrong.
    more: [unsafe extern "C" fn() -> usize; 4],
}

static STREAM: StreamTable = StreamTable { delete: 0, read, write, more: [nothing; 4] };

unsafe extern "C" fn nothing() -> usize {
    0
}

unsafe extern "C" fn read(stream: *mut Stream<'_>, data: *mut u8, size: u64) -> i64 {
    if size == 0 {
        return 0;
    }
    // SAFETY: the library passes the stream it was given, and room for `size` bytes, which may not have been
    // written to before.
    let (stream, data) = unsafe {
        data.write_bytes(0, size as usize);
        (&mut *stream, std::slice::from_raw_parts_mut(data, size as usize))
    };
    if stream.get(data) { size as i64 } else { -1 }
}

unsafe extern "C" fn write(stream: *mut Stream<'_>, data: *const u8, size: u64) -> i64 {
    if size == 0 {
        return 0;
    }
    // SAFETY: the library passes the stream it was given, and `size` bytes.
    let (stream, data) = unsafe { (&mut *stream, std::slice::from_raw_parts(data, size as usize)) };
    if stream.put(data) { size as i64 } else { -1 }
}

impl<'a> Stream<'a> {
    pub fn to(place: &'a mut dyn Write) -> Self {
        Self { table: &STREAM, place: Place::To(place), problem: None }
    }

    pub fn from(place: &'a mut dyn Read) -> Self {
        Self { table: &STREAM, place: Place::From(place), problem: None }
    }

    /// Reads all of it, or remembers why not.
    pub fn get(&mut self, data: &mut [u8]) -> bool {
        let Place::From(from) = &mut self.place else { return false };
        let result = from.read_exact(data);
        self.is_well(result)
    }

    /// Writes all of it, or remembers why not.
    pub fn put(&mut self, data: &[u8]) -> bool {
        let Place::To(to) = &mut self.place else { return false };
        let result = to.write_all(data);
        self.is_well(result)
    }

    fn is_well(&mut self, result: io::Result<()>) -> bool {
        match result {
            Ok(()) => true,
            Err(problem) => {
                self.problem.get_or_insert(problem);
                false
            }
        }
    }

    fn finish(self) -> io::Result<()> {
        self.problem.map_or(Ok(()), Err)
    }
}

/// Writes the textures: an object of the library's class `ITextureSaver`.
#[repr(C)]
pub struct Saver {
    table: &'static SaverTable,
    textures: Mutex<Textures>,
}

struct Textures {
    file: BufWriter<File>,
    /// Which texture begins where.
    places: Vec<(u32, u64)>,
    problem: Option<io::Error>,
}

#[repr(C)]
struct SaverTable {
    delete: Other,
    save: unsafe extern "C" fn(*const Saver, u32, *const Function),
}

static SAVER: SaverTable = SaverTable { delete: 0, save: save_texture };

/// The library's list of bytes. What it holds at first lies behind it. When that gets too small, the library takes
/// memory of its own.
#[repr(C)]
struct Bytes {
    start: *mut u8,
    end: *mut u8,
    room: usize,
    own: [u8; 128],
}

unsafe extern "C" fn save_texture(saver: *const Saver, number: u32, function: *const Function) {
    // SAFETY: the library passes the saver it was given, which stays for good.
    let mut textures = unsafe { &(*saver).textures }.lock().unwrap_or_else(PoisonError::into_inner);
    let mut save = || {
        let place = textures.file.stream_position()?;
        textures.places.push((number, place));
        let mut bytes = Bytes { start: std::ptr::null_mut(), end: std::ptr::null_mut(), room: 128, own: [0; 128] };
        bytes.start = (&raw mut bytes.own).cast();
        bytes.end = bytes.start;
        let mut stream = Stream::to(&mut textures.file);
        // SAFETY: the function is the library's. It writes the texture to the stream, by way of the bytes. What they
        // take beyond their own room is never given back, which does no harm: a machine that was saved ends.
        unsafe {
            type Save = unsafe extern "C" fn(*mut Target, *const *mut Stream<'_>, *const *mut Bytes);
            if let Some((save, target)) = (*function).parts::<Save>() {
                save(target, &(&raw mut stream).cast(), &&raw mut bytes);
            }
        }
        stream.finish()
    };
    if let Err(problem) = save() {
        textures.problem.get_or_insert(problem);
    }
}

/// Reads the textures: an object of the library's class `ITextureLoader`.
#[repr(C)]
pub struct Loader {
    table: &'static LoaderTable,
    /// The library puts these here while it loads: one tells its side thread to hurry, one waits for it.
    hurry: Function,
    wait: Function,
    has_them: u64,
    file: File,
    places: HashMap<u32, u64>,
}

// SAFETY: the library only writes to a loader while it loads, and we look at that afterwards, on the same thread.
unsafe impl Sync for Loader {}

const _: () = assert!(offset_of!(Loader, wait) == 72 && offset_of!(Loader, has_them) == 136);

#[repr(C)]
struct LoaderTable {
    delete: Other,
    start: unsafe extern "C" fn(*const Loader) -> bool,
    load: unsafe extern "C" fn(*const Loader, u32, *const Function),
    interrupt: unsafe extern "C" fn(*const Loader),
    join: unsafe extern "C" fn(*const Loader),
}

static LOADER: LoaderTable = LoaderTable { delete: 0, start, load: load_texture, interrupt: ignore, join: ignore };

unsafe extern "C" fn start(_: *const Loader) -> bool {
    true
}

unsafe extern "C" fn ignore(_: *const Loader) {}

thread_local! {
    /// Whether this thread has loaded a texture and may not have told the graphics card yet.
    static HAS_LOADED: Cell<bool> = const { Cell::new(false) };
}

/// The library gives a texture to the graphics card's driver and leaves it at that. To the other threads it stays
/// black until this one sends its commands off. So we do that before the next texture...
unsafe extern "C" fn load_texture(loader: *const Loader, number: u32, function: *const Function) {
    // SAFETY: the library passes the loader it was given, which stays for good.
    let loader = unsafe { &*loader };
    if HAS_LOADED.replace(true) {
        opengl::finish();
    }
    let place = loader.places.get(&number).copied().unwrap_or(u64::MAX);
    let mut from = BufReader::with_capacity(1 << 16, At { file: &loader.file, place });
    let mut stream = Stream::from(&mut from);
    // SAFETY: the function is the library's, and reads the texture from the stream.
    unsafe {
        if let Some((load, target)) = (*function).parts::<Load>() {
            load(target, &(&raw mut stream).cast());
            if !save_anew(load, target) {
                let _ = TROUBLE.set("this graphics library remembers its textures in a way that is not known");
            }
        }
    }
    if let Err(problem) = stream.finish() {
        let _ = writeln!(std::io::stderr(), "gfxstream: texture {number} is lost: {problem}");
        let _ = TROUBLE.set("a texture from before is lost");
    }
}

type Load = unsafe extern "C" fn(*mut Target, *const *mut Stream<'_>);

/// What the library remembers of a texture: the beginning of an object of its class `SaveableTexture`.
#[repr(C)]
struct Texture {
    rest: [u8; 0x150],
    has_changed: u8,
    is_loaded: u8,
}

/// Why nothing may be saved any more, once that is so: what is wrong now would be wrong for ever.
static TROUBLE: OnceLock<&str> = OnceLock::new();

pub fn trouble() -> Option<&'static str> {
    TROUBLE.get().copied()
}

/// A texture that has not changed since it was loaded the library does not read from the graphics card again when it
/// saves: it takes what it has loaded. But it does not notice everything. What is drawn by way of a framebuffer that
/// was loaded too would be gone after the next save. So we say of every texture that it has changed.
///
/// # Safety
/// `load` is the library's function that has just loaded the texture, and `target` was its first argument.
unsafe fn save_anew(load: Load, target: *mut Target) -> bool {
    /// It only passes the texture on, which lies behind the table: `mov rcx, [rcx + 8]`, `mov rdx, [rdx]`, `jmp`.
    const PASSES_ON: [u8; 8] = [0x48, 0x8B, 0x49, 8, 0x48, 0x8B, 0x12, 0xE9];
    // SAFETY: the function is at least that long. If it is the one we know, the texture is where we look for it.
    unsafe {
        if *(load as *const [u8; 8]) != PASSES_ON {
            return false;
        }
        let texture = *target.cast::<*mut Texture>().add(1);
        let is_known = [(*texture).has_changed, (*texture).is_loaded] == [0, 1];
        if is_known {
            (*texture).has_changed = 1;
        }
        is_known
    }
}

/// ...and when a thread has nothing more to do.
pub fn flush_textures() {
    if HAS_LOADED.replace(false) {
        opengl::finish();
    }
}

/// Reads on from a place in a file, no matter who else reads elsewhere.
struct At<'a> {
    file: &'a File,
    place: u64,
}

impl Read for At<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let size = self.file.seek_read(data, self.place)?;
        self.place = self.place.saturating_add(size as u64);
        Ok(size)
    }
}

/// Writes down everything there is, the textures to a file of their own. Every channel has to have been saved.
pub fn save(renderer: Renderer, textures: File) -> Result<Vec<u8>, Error> {
    let is_right = || trouble().map_or(Ok(()), |trouble| Err(Error::File(io::Error::other(trouble))));
    is_right()?;
    let textures = Textures { file: BufWriter::with_capacity(1 << 20, textures), places: Vec::new(), problem: None };
    // The library may keep the saver for as long as it likes.
    let saver: &'static Saver = Box::leak(Box::new(Saver { table: &SAVER, textures: Mutex::new(textures) }));
    let mut state = Vec::new();
    let mut stream = Stream::to(&mut state);
    // SAFETY: the stream lives through the call, and the saver for good.
    let is_saved = unsafe {
        (renderer.table.pause)(renderer.this);
        (renderer.table.save)(renderer.this, (&raw mut stream).cast(), &Shared::new(saver))
    };
    stream.finish().map_err(Error::File)?;
    let mut textures = saver.textures.lock().unwrap_or_else(PoisonError::into_inner);
    textures.problem.take().map_or(Ok(()), Err).and_then(|()| textures.file.flush()).map_err(Error::File)?;
    if !is_saved {
        return Err(Error::Refused("save what was drawn", 0));
    }
    // Textures that nobody has needed since the last time were only loaded now.
    is_right()?;
    let mut saved = (textures.places.len() as u32).to_le_bytes().to_vec();
    for (number, place) in &textures.places {
        saved.extend(number.to_le_bytes());
        saved.extend(place.to_le_bytes());
    }
    saved.extend(state);
    Ok(saved)
}

/// Gets everything back. Then come the channels, and then [`resume`].
pub fn load(renderer: Renderer, saved: &[u8], textures: File) -> Result<(), Error> {
    let damaged = || Error::File(io::ErrorKind::UnexpectedEof.into());
    let (count, saved) = saved.split_first_chunk().ok_or_else(damaged)?;
    const ENTRY: usize = 12;
    let (places, mut state) = saved.split_at_checked(ENTRY * u32::from_le_bytes(*count) as usize).ok_or_else(damaged)?;
    let places = places.chunks_exact(ENTRY).map(|entry| {
        let (number, place) = entry.split_at(4);
        (u32::from_le_bytes(number.try_into().expect("four bytes")), u64::from_le_bytes(place.try_into().expect("eight bytes")))
    });
    // The library comes back to it whenever it needs another texture.
    let loader: *mut Loader = Box::leak(Box::new(Loader {
        table: &LOADER,
        hurry: Function::EMPTY,
        wait: Function::EMPTY,
        has_them: 0,
        file: textures,
        places: places.collect(),
    }));
    let mut stream = Stream::from(&mut state);
    // SAFETY: the stream lives through the call, and the loader for good. The library writes to it only in here.
    let is_loaded = unsafe {
        (renderer.table.before_loading)(renderer.this);
        let is_loaded = (renderer.table.load)(renderer.this, (&raw mut stream).cast(), &Shared::new(&*loader));
        // A thread of the library's has begun to load all textures. It never sends its last commands off, so what
        // it loads may stay black. Made to stop, it leaves the rest to the threads that need them.
        for function in [(*loader).hurry, (*loader).wait] {
            if let Some((call, target)) = function.parts::<unsafe extern "C" fn(*mut Target)>() {
                call(target);
            }
        }
        is_loaded
    };
    stream.finish().map_err(Error::File)?;
    if is_loaded { Ok(()) } else { Err(Error::Refused("load what was drawn", 0)) }
}

/// Has everything go on that was loaded.
pub fn resume(renderer: Renderer) {
    // SAFETY: everything is loaded, and the channels are open.
    unsafe {
        (renderer.table.after_loading)(renderer.this);
        (renderer.table.resume)(renderer.this);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_gives_back_what_it_took_and_no_more() {
        let mut kept = Vec::new();
        let mut stream = Stream::to(&mut kept);
        // SAFETY: the bytes are there, and so is the room for them below.
        unsafe {
            assert_eq!((STREAM.write)(&mut stream, b"abc".as_ptr(), 3), 3);
            assert_eq!((STREAM.write)(&mut stream, std::ptr::null(), 0), 0);
        }
        stream.finish().unwrap();

        let (mut kept, mut data) = (&kept[..], [9; 4]);
        let mut stream = Stream::from(&mut kept);
        // SAFETY: as above.
        unsafe {
            assert_eq!((STREAM.read)(&mut stream, data.as_mut_ptr(), 2), 2);
            assert_eq!(data, *b"ab\x09\x09");
            assert_eq!((STREAM.read)(&mut stream, std::ptr::null_mut(), 0), 0);
            assert_eq!((STREAM.read)(&mut stream, data.as_mut_ptr(), 4), -1);
        }
        assert!(stream.finish().is_err(), "the end came too early");
    }

    #[test]
    fn a_file_is_read_from_several_places_at_once() {
        let path = std::env::temp_dir().join(format!("oe-textures-{}", std::process::id()));
        std::fs::write(&path, b"first second").unwrap();
        let file = File::open(&path).unwrap();
        let mut readers = [0, 6].map(|place| At { file: &file, place });
        let mut parts = [[0; 5]; 2];
        for (reader, part) in readers.iter_mut().zip(&mut parts) {
            reader.read_exact(&mut part[..2]).unwrap();
        }
        for (reader, part) in readers.iter_mut().zip(&mut parts) {
            reader.read_exact(&mut part[2..]).unwrap();
        }
        assert_eq!(parts, [*b"first", *b"secon"]);
        std::fs::remove_file(path).unwrap();
    }
}
