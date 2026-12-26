//! Pictures of the screen that stay on the graphics card.
//!
//! The library copies every picture out of the card's memory, into buffers of its own. Whoever shows them often draws with
//! the same card, and has to bring them back there. So we step in just before the library copies a finished picture: if it
//! is wanted on the card, the card puts it on a canvas that Direct3D knows as well, and the copy is left out.
//!
//! Where any of this does not work, pictures go through memory as ever.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::api::opengl::{self, Sharing};

/// Something to draw pictures on for other programs to look at.
pub trait Canvas: Send {
    /// Says on which graphics card pictures can stay, by Windows' number for it (its LUID), or with 0 that they cannot.
    fn offer(&self, card: u64);
    /// Whether anybody wants them to.
    fn is_wanted(&self) -> bool;
    /// Gets everything ready on the card that was offered. Returns a device of Direct3D 11 and a texture of it to draw into,
    /// as large as the screen, both of which stay as long as this does.
    fn open(&mut self) -> Option<[*mut c_void; 2]>;
    /// What Direct3D sees in the corners of the texture: the two in the first row, then the two in the last.
    fn corners(&self) -> Option<Corners>;
    /// Has the card copy the picture to where others find it, and says where that is. `None` if there is no room just now.
    fn copy(&mut self) -> Option<usize>;
}

/// Red, green, blue and alpha of each.
pub type Corners = [[u8; 4]; 4];

struct Card {
    /// Not there while it is being opened, which takes a while.
    canvas: Option<Box<dyn Canvas>>,
    width: i32,
    height: i32,
    /// The library's own buffers for pictures of the screen.
    buffers: Vec<u32>,
    state: State,
    /// The picture on the canvas has not been copied yet.
    is_new: bool,
}

enum State {
    /// Nobody has asked the driver yet.
    Unknown,
    /// Pictures could stay on the card.
    Offered,
    /// Direct3D's side is there: its device and the texture.
    Open([usize; 2]),
    Ready(Tools),
    /// Something did not work.
    Never,
}

/// OpenGL's side of the canvas.
struct Tools {
    /// Both sides together, and the texture in there.
    device: usize,
    object: usize,
    texture: u32,
    /// What holds the texture while something is drawn into it, and the context this belongs to.
    framebuffer: u32,
    context: usize,
}

static CARD: Mutex<Option<Card>> = Mutex::new(None);
/// The library is making its buffers for the screen.
static IS_STARTING: AtomicBool = AtomicBool::new(false);
/// The last picture of the screen went on the canvas.
static WAS_KEPT: AtomicBool = AtomicBool::new(false);

const PACK_BUFFER: u32 = 0x88EB;
const PACK_BUFFER_IN_USE: u32 = 0x88ED;
const DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const DRAW_FRAMEBUFFER_IN_USE: u32 = 0x8CA6;
const FIRST_COLOUR: u32 = 0x8CE0;
const TEXTURE: u32 = 0x0DE1;
const SCISSORS: u32 = 0x0C11;
const SCISSORS_IN_USE: u32 = 0x0C10;
const COLOUR: u32 = 0x1800;
const COLOURS: u32 = 0x4000;
const NEAREST: u32 = 0x2600;
const RGBA: u32 = 0x1908;
/// The number that Windows has for the card.
const DEVICE_LUID: u32 = 0x9599;
/// What was in the texture before does not matter.
const WRITE_DISCARD: u32 = 2;

fn card() -> MutexGuard<'static, Option<Card>> {
    CARD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// From now until [`end`], the library makes its buffers for a screen of this size.
pub fn begin(canvas: Box<dyn Canvas>, (width, height): (u32, u32)) {
    let (width, height) = (width as i32, height as i32);
    *card() = Some(Card { canvas: Some(canvas), width, height, buffers: Vec::new(), state: State::Unknown, is_new: false });
    IS_STARTING.store(true, Ordering::Release);
}

pub fn end() {
    IS_STARTING.store(false, Ordering::Release);
}

/// The library has given the buffer in use this much room.
///
/// # Safety
/// The thread has a context.
pub unsafe fn note_buffer(target: u32, size: isize, get_integer: unsafe extern "system" fn(u32, *mut i32)) {
    if target == PACK_BUFFER
        && IS_STARTING.load(Ordering::Acquire)
        && let Some(card) = &mut *card()
        && size >= card.width as isize * card.height as isize * 4
    {
        let mut buffer = 0;
        // SAFETY: passed on to the caller. There is room for the answer.
        unsafe { get_integer(PACK_BUFFER_IN_USE, &mut buffer) };
        card.buffers.push(buffer as u32);
    }
}

/// The library is going to copy from the framebuffer into the buffer in use. If that is a picture of the screen, and it is
/// wanted on the card, this puts it on the canvas, and there is nothing left to copy.
///
/// # Safety
/// The thread has a context, and `area` lies within the framebuffer.
pub unsafe fn keep(area: [i32; 4], format: u32) -> bool {
    let mut card = card();
    let Some(card) = card.as_mut().filter(|card| !card.buffers.is_empty()) else { return false };
    let Some(gl) = opengl::sharing() else { return false };
    let mut buffer = 0;
    // SAFETY: there is room for the answer.
    unsafe { (gl.get_integer)(PACK_BUFFER_IN_USE, &mut buffer) };
    if !card.buffers.contains(&(buffer as u32)) {
        return false;
    }
    // SAFETY: passed on to the caller.
    let is_kept = area == [0, 0, card.width, card.height] && format == RGBA && unsafe { card.keep(gl) };
    card.is_new |= is_kept;
    WAS_KEPT.store(is_kept, Ordering::Release);
    is_kept
}

/// Whether the last picture of the screen went on the canvas, and not where the library has them.
pub fn was_kept() -> bool {
    WAS_KEPT.load(Ordering::Acquire)
}

/// Opens the canvas if that has become necessary. Pictures go through memory meanwhile.
pub fn get_ready() {
    let is_due = |card: &&mut Card| matches!(card.state, State::Offered) && card.canvas.as_ref().is_some_and(|canvas| canvas.is_wanted());
    let Some(mut canvas) = card().as_mut().filter(is_due).and_then(|card| card.canvas.take()) else { return };
    let places = canvas.open();
    if let Some(card) = &mut *card() {
        card.canvas = Some(canvas);
        match places {
            Some(places) => card.state = State::Open(places.map(|place| place as usize)),
            None => card.give_up(),
        }
    }
}

/// How far the picture on the canvas has got.
#[derive(Debug, PartialEq, Eq)]
pub enum Copied {
    /// The card copies it to this place.
    To(usize),
    /// There was no room for it.
    NotYet,
    /// It has been copied before.
    Before,
}

pub fn copy() -> Copied {
    let mut card = card();
    let Some(card) = card.as_mut().filter(|card| card.is_new) else { return Copied::Before };
    let Some(place) = card.canvas.as_mut().and_then(|canvas| canvas.copy()) else { return Copied::NotYet };
    card.is_new = false;
    Copied::To(place)
}

/// Has all pictures go through memory from now on.
pub fn give_up() {
    if let Some(card) = &mut *card() {
        card.give_up();
    }
}

impl Card {
    fn give_up(&mut self) {
        self.state = State::Never;
        self.is_new = false;
        if let Some(canvas) = &self.canvas {
            canvas.offer(0);
        }
    }

    /// # Safety
    /// The thread has a context, and the picture is in the framebuffer that is read from.
    unsafe fn keep(&mut self, gl: &Sharing) -> bool {
        let Some(canvas) = &self.canvas else { return false };
        if let State::Unknown = self.state {
            let mut number = [0; 8];
            // SAFETY: there is room for the answer, which has eight bytes.
            unsafe { (gl.get_bytes)(DEVICE_LUID, number.as_mut_ptr()) };
            let number = u64::from_le_bytes(number);
            self.state = if number == 0 { State::Never } else { State::Offered };
            canvas.offer(number);
        }
        if !canvas.is_wanted() {
            return false;
        }
        // SAFETY: passed on to the caller. The canvas is there, and so are the device and the texture.
        let is_done = unsafe {
            match &mut self.state {
                State::Unknown | State::Offered | State::Never => return false,
                State::Open(places) => Tools::new(gl, *places).is_some_and(|mut tools| {
                    let works = tools.works(gl, &**canvas, self.width, self.height);
                    let is_done = works && tools.draw(gl, self.width, self.height) && (gl.get_error)() == 0;
                    self.state = State::Ready(tools);
                    is_done
                }),
                State::Ready(tools) => tools.draw(gl, self.width, self.height),
            }
        };
        if !is_done {
            self.give_up();
        }
        is_done
    }
}

impl Tools {
    /// # Safety
    /// The thread has a context. The places are a device of Direct3D 11 and a texture of it, and stay.
    unsafe fn new(gl: &Sharing, [device, canvas]: [usize; 2]) -> Option<Self> {
        // SAFETY: passed on to the caller.
        unsafe {
            // An old mistake of the library's is not to be taken for ours.
            (0..100).any(|_| (gl.get_error)() == 0);
            let device = Some((gl.open_device)(device as *mut c_void)).filter(|device| *device != 0)?;
            let mut texture = 0;
            (gl.generate_textures)(1, &mut texture);
            let object = (gl.register)(device, canvas as *mut c_void, texture, TEXTURE, WRITE_DISCARD);
            (object != 0).then_some(Self { device, object, texture, framebuffer: 0, context: 0 })
        }
    }

    /// Tries whether Direct3D sees what OpenGL draws, and the same way up. There are more drivers than anybody can try, and
    /// one that only says that it can do this would leave the screen black.
    ///
    /// # Safety
    /// The thread has a context.
    unsafe fn works(&mut self, gl: &Sharing, canvas: &dyn Canvas, width: i32, height: i32) -> bool {
        const TRIED: Corners = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [128, 128, 128, 255]];
        let places = [(0, 0), (width - 1, 0), (0, height - 1), (width - 1, height - 1)];
        let draw = || {
            let mut before = [0; 4];
            // SAFETY: passed on to the caller. There is room for the answer, and four numbers in each colour.
            unsafe {
                (gl.get_integer)(SCISSORS_IN_USE, before.as_mut_ptr());
                (gl.enable)(SCISSORS);
                for ((x, y), colour) in places.into_iter().zip(TRIED) {
                    (gl.cut)(x, y, 1, 1);
                    (gl.fill)(COLOUR, 0, colour.map(|part| f32::from(part) / 255.0).as_ptr());
                }
                (gl.disable)(SCISSORS);
                (gl.cut)(before[0], before[1], before[2], before[3]);
            }
        };
        // SAFETY: passed on to the caller.
        unsafe { self.on_canvas(gl, draw) && canvas.corners() == Some(TRIED) }
    }

    /// Puts the picture on the canvas.
    ///
    /// # Safety
    /// The thread has a context, and the picture is in the framebuffer that is read from.
    unsafe fn draw(&mut self, gl: &Sharing, width: i32, height: i32) -> bool {
        // SAFETY: passed on to the caller.
        unsafe { self.on_canvas(gl, || (gl.blit)(0, 0, width, height, 0, 0, width, height, COLOURS, NEAREST)) }
    }

    /// Has `draw` draw on the canvas. It finds the scissors off, and leaves them so.
    ///
    /// # Safety
    /// The thread has a context.
    unsafe fn on_canvas(&mut self, gl: &Sharing, draw: impl FnOnce()) -> bool {
        // SAFETY: passed on to the caller. Whatever is changed gets back to what it was: the library does not know.
        unsafe {
            let context = (gl.context)();
            if context != self.context {
                (gl.generate_framebuffers)(1, &mut self.framebuffer);
                self.context = context;
            }
            // Between these two, the texture is OpenGL's. After it, Direct3D sees what was drawn.
            if (gl.lock)(self.device, 1, &mut self.object) == 0 {
                return false;
            }
            let mut before = 0;
            (gl.get_integer)(DRAW_FRAMEBUFFER_IN_USE, &mut before);
            (gl.bind_framebuffer)(DRAW_FRAMEBUFFER, self.framebuffer);
            (gl.attach_texture)(DRAW_FRAMEBUFFER, FIRST_COLOUR, TEXTURE, self.texture, 0);
            let cuts = (gl.is_enabled)(SCISSORS) != 0;
            if cuts {
                (gl.disable)(SCISSORS);
            }
            draw();
            if cuts {
                (gl.enable)(SCISSORS);
            }
            (gl.bind_framebuffer)(DRAW_FRAMEBUFFER, before as u32);
            (gl.unlock)(self.device, 1, &mut self.object) != 0
        }
    }
}
