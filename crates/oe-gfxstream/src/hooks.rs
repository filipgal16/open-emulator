//! What only the C++ side of the library offers: it asks us for pixels in the guest's memory, it tells us when a
//! fence has come, we tell it when a picture can go, and it gives us the [renderer](crate::renderer).
//!
//! They are functions of an object of its class `RenderLib`. A build of our own will offer plain functions.

use std::ffi::c_void;
use std::sync::OnceLock;

use crate::Error;
use crate::api::Api;
use crate::cpp::{Function, Known, Object, Other, Target};
use crate::renderer::{self, Renderer};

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

type This = *mut Object<Table>;

/// The order is that of the library's `RenderLib.h`.
#[repr(C)]
pub struct Table {
    before: [Other; 6],
    set_fences: unsafe extern "C" fn(
        This,
        unsafe extern "C" fn() -> u64,
        unsafe extern "C" fn(u64, u32) -> i32,
        unsafe extern "C" fn(u64, u32),
        unsafe extern "C" fn(u64),
        unsafe extern "C" fn(Watch),
        unsafe extern "C" fn() -> bool,
    ),
    set_pixels: unsafe extern "C" fn(This, *const Pixels),
    between: [Other; 6],
    start_renderer: unsafe extern "C" fn(This, *mut [*mut Object<renderer::Table>; 2], i32, i32, *const Other, bool, bool) -> *mut c_void,
    how_to_free: unsafe extern "C" fn(This, *mut Function) -> *mut Function,
}

#[repr(C)]
struct Pixels {
    borrow: unsafe extern "C" fn(u64) -> *mut c_void,
    give_back: unsafe extern "C" fn(u64),
}

pub struct Hooks(Known<Table>);

impl Hooks {
    /// Hangs our functions into the library, which has started.
    pub fn new(api: &Api) -> Result<Self, Error> {
        let mut object = std::ptr::null_mut();
        // SAFETY: the function writes the address of one object. We never free it.
        let hooks = unsafe {
            (api.initLibrary)(&mut object);
            Known::new(object, api.module)?
        };
        let pixels = Pixels { borrow, give_back };
        // SAFETY: the table is the one we know, so these are the functions it is said to have.
        unsafe {
            (hooks.table.set_fences)(hooks.this, create_timeline, create_fence, advance, destroy_timeline, register, exists);
            (hooks.table.set_pixels)(hooks.this, &pixels);
        }
        Ok(Self(hooks))
    }

    /// The object that draws. Never freed.
    pub fn renderer(&self, api: &Api, width: u32, height: u32) -> Result<Renderer, Error> {
        // It may look at these for as long as it lives. None is switched on: the library has long started, and
        // this only finds what is there.
        static NO_FEATURES: [Other; 8192] = [0; 8192];
        let renderer = Box::leak(Box::new([std::ptr::null_mut(); 2]));
        let (width, height) = (width as i32, height as i32);
        // SAFETY: the table is the one we know, and all addresses stay valid.
        unsafe {
            (self.0.table.start_renderer)(self.0.this, renderer, width, height, NO_FEATURES.as_ptr(), false, false);
            Known::new(renderer[0], api.module)
        }
    }

    pub fn free_picture(&self, mut picture: u32) {
        let mut function = Function::EMPTY;
        // SAFETY: the table is the one we know. It fills in the function, which stays where it is, and which
        // holds nothing that would have to be freed.
        unsafe {
            (self.0.table.how_to_free)(self.0.this, &mut function);
            if let Some((free, target)) = function.parts::<unsafe extern "C" fn(*mut Target, *mut u32)>() {
                free(target, &mut picture);
            }
        }
    }
}
