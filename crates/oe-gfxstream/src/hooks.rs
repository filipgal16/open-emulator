//! What only the C++ side of the library offers: it asks us for pixels in the guest's memory, it tells us when a
//! fence has come, we tell it when a picture can go, and it shows us the [screen](crate::screen).
//!
//! They hang off an object whose first word points to a table of its functions, as Microsoft's compiler lays
//! it out. The order is that of the library's `RenderLib.h`. A build of our own will offer plain functions.

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::Error;
use crate::api::Api;

/// The guest's side.
pub struct Guest {
    /// Finds pixels in the guest's memory by their address there. They have to stay until they are given
    /// back, and there must always be some: the library does not check. It does not say how large the picture
    /// is either, so whatever it could reach by running past them must be no other memory of this program's.
    pub borrow: Box<dyn Fn(u64) -> *mut u8 + Send + Sync>,
    pub give_back: Box<dyn Fn(u64) + Send + Sync>,
    /// Moves a timeline on by a number of steps.
    pub advance: Box<dyn Fn(u64, u32) + Send + Sync>,
}

// The library calls back without saying for whom, so there is one guest for the whole program.
static GUEST: OnceLock<Guest> = OnceLock::new();
static WATCH: OnceLock<Watch> = OnceLock::new();

type Watch = unsafe extern "C" fn(u64, u64, u64);

pub fn connect(guest: Guest) {
    let _ = GUEST.set(guest);
}

/// Has the library watch for a fence. It names the function for that when the first program draws, and
/// nobody can have a fence before.
pub fn watch(fence: u64, thread: u64, timeline: u64) {
    if let Some(watch) = WATCH.get() {
        // SAFETY: the library gave us the function for exactly this. The guest got the first two numbers from
        // the library too; one that makes them up can crash its own machine, as with Google's emulator.
        unsafe { watch(fence, thread, timeline) };
    }
}

unsafe extern "C" fn borrow(address: u64) -> *mut c_void {
    GUEST.get().map_or(std::ptr::null_mut(), |guest| (guest.borrow)(address).cast())
}

unsafe extern "C" fn give_back(address: u64) {
    if let Some(guest) = GUEST.get() {
        (guest.give_back)(address);
    }
}

unsafe extern "C" fn advance(timeline: u64, steps: u32) {
    if let Some(guest) = GUEST.get() {
        (guest.advance)(timeline, steps);
    }
}

unsafe extern "C" fn register(watch: Watch) {
    let _ = WATCH.set(watch);
}

// The guest's kernel makes the timelines and fences. The library asks for these, and does not use them here.
unsafe extern "C" fn create_timeline() -> u64 {
    0
}

unsafe extern "C" fn create_fence(_: u64, _: u32) -> i32 {
    -1
}

unsafe extern "C" fn destroy_timeline(_: u64) {}

unsafe extern "C" fn exists() -> bool {
    true
}

#[repr(C)]
pub struct Object {
    table: *const Table,
}

/// Functions we have no use for.
pub type Other = usize;

#[repr(C)]
struct Table {
    before: [Other; 6],
    set_fences: unsafe extern "C" fn(
        *mut Object,
        unsafe extern "C" fn() -> u64,
        unsafe extern "C" fn(u64, u32) -> i32,
        unsafe extern "C" fn(u64, u32),
        unsafe extern "C" fn(u64),
        unsafe extern "C" fn(Watch),
        unsafe extern "C" fn() -> bool,
    ),
    set_pixels: unsafe extern "C" fn(*mut Object, *const Pixels),
    between: [Other; 6],
    start_renderer: unsafe extern "C" fn(*mut Object, *mut [*mut Object; 2], i32, i32, *const Other, bool, bool) -> *mut c_void,
    how_to_free: unsafe extern "C" fn(*mut Object, *mut Function) -> *mut Function,
}

const TABLE_LENGTH: usize = size_of::<Table>() / size_of::<Other>();

#[repr(C)]
struct Pixels {
    borrow: unsafe extern "C" fn(u64) -> *mut c_void,
    give_back: unsafe extern "C" fn(u64),
}

/// A `std::function` of Microsoft's, which here holds something to call with the number of a picture.
#[repr(C, align(16))]
struct Function {
    room: [u64; 7],
    target: *mut Target,
}

#[repr(C)]
struct Target {
    table: *const TargetTable,
}

#[repr(C)]
struct TargetTable {
    copy_and_move: [Other; 2],
    call: unsafe extern "C" fn(*mut Target, *mut u32),
}

pub struct Hooks {
    object: *mut Object,
}

// SAFETY: the object only passes on to functions that any thread may call.
unsafe impl Send for Hooks {}
// SAFETY: as above.
unsafe impl Sync for Hooks {}

impl Hooks {
    /// Hangs our functions into the library, which has started.
    pub fn new(api: &Api) -> Result<Self, Error> {
        let mut object = std::ptr::null_mut();
        // SAFETY: the function writes the address of one object. We never free it.
        unsafe { (api.initLibrary)(&mut object) };
        let unknown = Error::Unknown("table of functions in the order we know");
        // SAFETY: the object came from the library just now.
        if object.is_null() || !unsafe { has_table(object, TABLE_LENGTH, api.module) } {
            return Err(unknown);
        }
        let pixels = Pixels { borrow, give_back };
        // SAFETY: the table is the one we know, so these are the functions it is said to have.
        unsafe {
            let table = &*(*object).table;
            (table.set_fences)(object, create_timeline, create_fence, advance, destroy_timeline, register, exists);
            (table.set_pixels)(object, &pixels);
        }
        Ok(Self { object })
    }

    /// The object behind the library's plain functions, which draws and which has the screen. Never freed.
    pub fn renderer(&self, width: u32, height: u32) -> *mut Object {
        // It may look at these for as long as it lives. None is switched on: the library has long started, and
        // this only finds what is there.
        static NO_FEATURES: [Other; 8192] = [0; 8192];
        let renderer = Box::leak(Box::new([std::ptr::null_mut(); 2]));
        let (width, height) = (width as i32, height as i32);
        // SAFETY: the table is the one we know, and all addresses stay valid.
        unsafe { ((*(*self.object).table).start_renderer)(self.object, renderer, width, height, NO_FEATURES.as_ptr(), false, false) };
        renderer[0]
    }

    pub fn free_picture(&self, mut picture: u32) {
        let mut function = Function { room: [0; 7], target: std::ptr::null_mut() };
        // SAFETY: the table is the one we know. It fills in the function, which stays where it is, and which
        // holds nothing that would have to be freed.
        unsafe {
            ((*(*self.object).table).how_to_free)(self.object, &mut function);
            if let Some(target) = function.target.as_mut() {
                ((*target.table).call)(target, &mut picture);
            }
        }
    }
}

/// Whether an object of the library's has a table with exactly this many functions.
///
/// # Safety
/// The object is one of the library's, and `module` is the library.
pub unsafe fn has_table(object: *const Object, length: usize, module: usize) -> bool {
    // SAFETY: the object starts with the address of its table, and the table lies in the library. One more entry
    // than we expect is read: behind the table is other data of the library's.
    let (entries, code) = unsafe { (std::slice::from_raw_parts((*object).table.cast::<usize>(), length + 1), code(module)) };
    entries[..length].iter().all(|entry| code.contains(entry)) && !code.contains(&entries[length])
}

/// Where the library's code lies: all of its first section.
///
/// # Safety
/// `module` is a loaded library.
unsafe fn code(module: usize) -> std::ops::Range<usize> {
    // SAFETY: a loaded library starts with its headers, which say where the parts of it are.
    unsafe {
        let read = |offset: usize| ((module + offset) as *const u32).read_unaligned() as usize;
        let headers = read(0x3C);
        // The first section begins after 24 bytes of one header and the whole of the next.
        let section = headers + 24 + (read(headers + 20) & 0xFFFF);
        let (size, start) = (read(section + 8), read(section + 12));
        module + start..module + start + size
    }
}
