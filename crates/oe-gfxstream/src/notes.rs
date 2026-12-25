//! What a context was told, and the library forgets in a save.
//!
//! Programs set many things only once, and rely on them for ever. The library saves most of that along with each
//! context, but not all. So we write the rest down when it is said. It is saved right behind the library's own part
//! of the context, and said again when a thread draws in the context for the first time.
//!
//! Contexts can share their textures and buffers. What is noted about those is said again by the first one of them that
//! is drawn in: for the library the number of a lost texture is free, and any of them could take it for a new one.

use std::array::from_fn;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::api::opengl;
use crate::arrays::{self, MOST_ATTRIBUTES};
use crate::gles::{Theirs, theirs};
use crate::saving::Stream;
use crate::textures::{self, WITH_SAMPLES};
use crate::{levels, queries};

/// What a note is about: the kind, and up to two numbers that tell which one of them.
type About = [u32; 3];
/// What was said. Numbers with a point are kept as their bits.
type Said = [u32; 6];

/// The kinds of notes, in the order in which they are said again. First those about what contexts share.
///
/// A renderbuffer with several samples for each dot. The library keeps only one.
const STORE: u32 = 0;
/// A texture of a kind that the library leaves out, by its number and kind.
pub const TEXTURE: u32 = 1;
/// Whether a texture shows its depth or its stencil, by its number and kind.
pub const STENCIL_VIEW: u32 = 2;
const SHARED: [u32; 3] = [STORE, TEXTURE, STENCIL_VIEW];
const BLEND_COLOUR: u32 = 3;
const COVERAGE: u32 = 4;
const SAMPLE_MASK: u32 = 5;
/// The value that an attribute has for all corners, by its place. The first word tells the type.
const ATTRIBUTE: u32 = 6;
/// A vertex array.
pub const ARRAY: u32 = 7;
/// What was told apart about a vertex array, by the array: the layout and the place of an attribute, and the buffer
/// of a place.
pub const LAYOUT: u32 = 8;
pub const PLACE: u32 = 9;
pub const CORNERS: u32 = 10;
pub const ABOUT_ARRAYS: [u32; 3] = [LAYOUT, PLACE, CORNERS];
/// A texture of a kind that the library leaves out, by the unit that has it and the kind.
pub const UNIT: u32 = 11;
/// A texture that programs may write to, by its unit.
pub const IMAGE: u32 = 12;
/// A smaller level or a layer of a texture that is drawn into, by the framebuffer and the place in it. The library
/// goes back to the first level, and leaves out layers.
pub const ATTACHMENT: u32 = 13;
/// What a framebuffer without anything to draw into has instead, by the framebuffer and the name.
const FRAME: u32 = 14;
/// A buffer that corners are written to, by the feedback object and the place in it.
const FEEDBACK_BUFFER: u32 = 15;
const FEEDBACK: u32 = 16;
/// A query that is under way, by its kind.
const QUERY: u32 = 17;

// The numbers of OpenGL ES that we need.
const FRAMEBUFFER: u32 = 0x8D40;
const READ_FRAMEBUFFER: u32 = 0x8CA8;
const DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const RENDERBUFFER: u32 = 0x8D41;
const DEPTH: u32 = 0x8D00;
const STENCIL: u32 = 0x8D20;
const DEPTH_AND_STENCIL: u32 = 0x821A;
const FEEDBACK_OBJECT: u32 = 0x8E22;
const FEEDBACK_BUFFERS: u32 = 0x8C8E;
const BOUND_DRAW_FRAMEBUFFER: u32 = 0x8CA6;
const BOUND_READ_FRAMEBUFFER: u32 = 0x8CAA;
const BOUND_RENDERBUFFER: u32 = 0x8CA7;
const BOUND_FEEDBACK_BUFFER: u32 = 0x8C8F;
const BOUND_FEEDBACK: u32 = 0x8E25;

// The types of attributes.
const FLOAT: u32 = 0;
const WHOLE: u32 = 1;
const POSITIVE: u32 = 2;

/// Stands for the layer of a texture that has none.
const NO_LAYER: u32 = u32::MAX;

#[derive(Clone, Debug, Default, PartialEq)]
struct Notes(BTreeMap<About, Said>);

struct Context {
    /// Which contexts it shares with: they have the same number here.
    group: u32,
    notes: Notes,
    /// It still has to be told what it needs. No thread has drawn in it yet.
    is_new: bool,
}

/// What contexts share.
#[derive(Default)]
struct Group {
    notes: Notes,
    is_new: bool,
}

struct All {
    contexts: BTreeMap<usize, Context>,
    groups: BTreeMap<u32, Group>,
}

static ALL: Mutex<All> = Mutex::new(All { contexts: BTreeMap::new(), groups: BTreeMap::new() });

fn all() -> MutexGuard<'static, All> {
    ALL.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Notes {
    fn has(&self, kind: u32) -> bool {
        self.0.range([kind, 0, 0]..=[kind, u32::MAX, u32::MAX]).next().is_some()
    }

    fn write(&self) -> Vec<u8> {
        let words = self.0.iter().flat_map(|(about, said)| about.iter().chain(said));
        [self.0.len() as u32].iter().chain(words).flat_map(|word| word.to_le_bytes()).collect()
    }

    /// Stops where there is nothing more. The stream remembers that.
    fn read(word: &mut impl FnMut() -> Option<u32>) -> Self {
        let mut notes = Self::default();
        for _ in 0..word().unwrap_or(0) {
            let note: [_; 9] = from_fn(|_| word());
            if note.contains(&None) {
                break;
            }
            let note = note.map(Option::unwrap_or_default);
            notes.0.insert(from_fn(|i| note[i]), from_fn(|i| note[i + 3]));
        }
        notes
    }
}

impl All {
    /// A new context, which may share what another one has.
    fn add(&mut self, context: usize, other: usize, is_new: bool) {
        let group = match self.contexts.get(&other) {
            Some(other) => other.group,
            None => self.groups.keys().last().map_or(0, |last| last + 1),
        };
        self.groups.entry(group).or_default();
        self.contexts.insert(context, Context { group, notes: Notes::default(), is_new });
    }

    /// The last one takes with it what they share.
    fn remove(&mut self, context: usize) {
        if let Some(gone) = self.contexts.remove(&context)
            && !self.contexts.values().any(|context| context.group == gone.group)
        {
            self.groups.remove(&gone.group);
        }
    }

    fn is_new(&self, context: usize) -> bool {
        self.contexts.get(&context).is_some_and(|context| context.is_new)
    }

    /// What has to be said now that a thread draws in this context: about what it shares, and about itself.
    fn take(&mut self, context: usize) -> Option<[Notes; 2]> {
        let context = self.contexts.get_mut(&context)?;
        if !std::mem::take(&mut context.is_new) {
            return None;
        }
        let group = self.groups.get_mut(&context.group);
        let shared = group.and_then(|group| std::mem::take(&mut group.is_new).then(|| group.notes.clone()));
        Some([shared.unwrap_or_default(), context.notes.clone()])
    }
}

thread_local! {
    static CURRENT: Cell<usize> = const { Cell::new(0) };
}

/// The context in which this thread draws, or 0. The library would lock everything to find out.
pub fn current() -> usize {
    CURRENT.get()
}

/// Does something with the notes of a kind, if this thread draws in a context.
fn here<T: Default>(kind: u32, act: impl FnOnce(&mut Notes) -> T) -> T {
    let All { contexts, groups } = &mut *all();
    let Some(context) = contexts.get_mut(&current()) else { return T::default() };
    act(if SHARED.contains(&kind) { &mut groups.entry(context.group).or_default().notes } else { &mut context.notes })
}

pub fn note<const N: usize>(about: About, said: [u32; N]) {
    here(about[0], |notes| notes.0.insert(about, from_fn(|i| said.get(i).copied().unwrap_or(0))));
}

pub fn drop_note(about: About) {
    here(about[0], |notes| notes.0.remove(&about));
}

/// Forgets all notes of a kind that are about one of these.
///
/// # Safety
/// There are as many numbers as `count` says.
pub unsafe fn forget(kind: u32, count: i32, numbers: *const u32) {
    // SAFETY: as the caller promises.
    unsafe { forget_where(kind, count, numbers, |about, _| about[1]) };
}

/// Forgets all notes of a kind that say one of these.
///
/// # Safety
/// As above.
pub unsafe fn forget_said(kind: u32, count: i32, numbers: *const u32) {
    // SAFETY: as the caller promises.
    unsafe { forget_where(kind, count, numbers, |_, said| said[0]) };
}

unsafe fn forget_where(kind: u32, count: i32, numbers: *const u32, number: impl Fn(&About, &Said) -> u32) {
    if count > 0 && !numbers.is_null() && here(kind, |notes| notes.has(kind)) {
        // SAFETY: as the caller promises.
        let numbers = unsafe { std::slice::from_raw_parts(numbers, count as usize) };
        here(kind, |notes| notes.0.retain(|about, said| about[0] != kind || !numbers.contains(&number(about, said))));
    }
}

/// The number of whatever is bound.
///
/// # Safety
/// The question has a single number as its answer.
pub unsafe fn bound(question: u32) -> u32 {
    let mut number = 0;
    // SAFETY: there is room for the answer.
    unsafe { (theirs().get_integer)(question, &mut number) };
    number as u32
}

// Below are the functions of ours. What is unsafe in them is only to pass on what the caller vouches for.

pub unsafe extern "C" fn blend_colour(red: f32, green: f32, blue: f32, alpha: f32) {
    note([BLEND_COLOUR, 0, 0], [red, green, blue, alpha].map(f32::to_bits));
    unsafe { (theirs().blend_colour)(red, green, blue, alpha) };
}

pub unsafe extern "C" fn coverage(share: f32, is_inverted: u8) {
    note([COVERAGE, 0, 0], [share.to_bits(), is_inverted.into()]);
    unsafe { (theirs().coverage)(share, is_inverted) };
}

pub unsafe extern "C" fn sample_mask(word: u32, mask: u32) {
    note([SAMPLE_MASK, word, 0], [mask]);
    unsafe { (theirs().sample_mask)(word, mask) };
}

/// Gives an attribute one value for all corners. With place 0 the library does more than that. With any other it would
/// only take this for the end of the array that the attribute has, and lose that in a save. So we go past it.
unsafe fn attribute(place: u32, value: [f32; 4]) {
    let [x, y, z, w] = value.map(f32::to_bits);
    note([ATTRIBUTE, place, 0], [FLOAT, x, y, z, w]);
    unsafe { if place == 0 { (theirs().attribute_4_from)(place, &value) } else { set_attribute(place, &value) } };
}

unsafe fn set_attribute(place: u32, value: &[f32; 4]) {
    match opengl::driver() {
        Some(driver) => unsafe { (driver.set_attribute)(place, value) },
        None => unsafe { (theirs().attribute_4_from)(place, value) },
    }
}

pub unsafe extern "C" fn attribute_1(place: u32, x: f32) {
    unsafe { attribute(place, [x, 0.0, 0.0, 1.0]) };
}

pub unsafe extern "C" fn attribute_2(place: u32, x: f32, y: f32) {
    unsafe { attribute(place, [x, y, 0.0, 1.0]) };
}

pub unsafe extern "C" fn attribute_3(place: u32, x: f32, y: f32, z: f32) {
    unsafe { attribute(place, [x, y, z, 1.0]) };
}

pub unsafe extern "C" fn attribute_4(place: u32, x: f32, y: f32, z: f32, w: f32) {
    unsafe { attribute(place, [x, y, z, w]) };
}

pub unsafe extern "C" fn attribute_1_from(place: u32, value: *const [f32; 1]) {
    unsafe { attribute(place, [(*value)[0], 0.0, 0.0, 1.0]) };
}

pub unsafe extern "C" fn attribute_2_from(place: u32, value: *const [f32; 2]) {
    unsafe { attribute(place, [(*value)[0], (*value)[1], 0.0, 1.0]) };
}

pub unsafe extern "C" fn attribute_3_from(place: u32, value: *const [f32; 3]) {
    unsafe { attribute(place, [(*value)[0], (*value)[1], (*value)[2], 1.0]) };
}

pub unsafe extern "C" fn attribute_4_from(place: u32, value: *const [f32; 4]) {
    unsafe { attribute(place, *value) };
}

pub unsafe extern "C" fn whole_attribute(place: u32, x: i32, y: i32, z: i32, w: i32) {
    note([ATTRIBUTE, place, 0], [WHOLE, x as u32, y as u32, z as u32, w as u32]);
    unsafe { (theirs().whole_attribute)(place, x, y, z, w) };
}

pub unsafe extern "C" fn whole_attribute_from(place: u32, value: *const [i32; 4]) {
    let [x, y, z, w] = unsafe { *value };
    unsafe { whole_attribute(place, x, y, z, w) };
}

pub unsafe extern "C" fn positive_attribute(place: u32, x: u32, y: u32, z: u32, w: u32) {
    note([ATTRIBUTE, place, 0], [POSITIVE, x, y, z, w]);
    unsafe { (theirs().positive_attribute)(place, x, y, z, w) };
}

pub unsafe extern "C" fn positive_attribute_from(place: u32, value: *const [u32; 4]) {
    let [x, y, z, w] = unsafe { *value };
    unsafe { positive_attribute(place, x, y, z, w) };
}

pub unsafe extern "C" fn image(unit: u32, texture: u32, level: i32, has_layers: u8, layer: i32, access: u32, format: u32) {
    note([IMAGE, unit, 0], [texture, level as u32, has_layers.into(), layer as u32, access, format]);
    unsafe { (theirs().image)(unit, texture, level, has_layers, layer, access, format) };
}

pub unsafe extern "C" fn store(target: u32, format: u32, width: i32, height: i32) {
    unsafe {
        (theirs().store)(target, format, width, height);
        if here(STORE, |notes| notes.has(STORE)) {
            forget(STORE, 1, &bound(BOUND_RENDERBUFFER));
        }
    }
}

pub unsafe extern "C" fn store_with_samples(target: u32, samples: i32, format: u32, width: i32, height: i32) {
    unsafe {
        (theirs().store_with_samples)(target, samples, format, width, height);
        note([STORE, bound(BOUND_RENDERBUFFER), 0], [samples as u32, format, width as u32, height as u32]);
    }
}

pub unsafe extern "C" fn delete_stores(count: i32, stores: *const u32) {
    unsafe {
        forget(STORE, count, stores);
        (theirs().delete_stores)(count, stores);
    }
}

unsafe fn framebuffer(target: u32) -> u32 {
    unsafe { bound(if target == READ_FRAMEBUFFER { BOUND_READ_FRAMEBUFFER } else { BOUND_DRAW_FRAMEBUFFER }) }
}

/// Something was attached to a framebuffer. What the library brings back by itself needs no note.
unsafe fn attached(target: u32, place: u32, said: Option<[u32; 4]>) {
    if said.is_none() && !here(ATTACHMENT, |notes| notes.has(ATTACHMENT)) {
        return;
    }
    let framebuffer = unsafe { framebuffer(target) };
    let places = if place == DEPTH_AND_STENCIL { [DEPTH, STENCIL] } else { [place; 2] };
    for place in places {
        let about = [ATTACHMENT, framebuffer, place];
        match said {
            Some(said) => note(about, said),
            None => drop_note(about),
        }
    }
}

pub unsafe extern "C" fn attach_texture(target: u32, place: u32, side: u32, texture: u32, level: i32) {
    unsafe {
        (theirs().attach_texture)(target, place, side, texture, level);
        let is_lost = level != 0 || side == WITH_SAMPLES;
        attached(target, place, (texture != 0 && is_lost).then_some([texture, side, level as u32, NO_LAYER]));
    }
}

pub unsafe extern "C" fn attach_layer(target: u32, place: u32, texture: u32, level: i32, layer: i32) {
    unsafe {
        (theirs().attach_layer)(target, place, texture, level, layer);
        attached(target, place, (texture != 0).then_some([texture, 0, level as u32, layer as u32]));
    }
}

pub unsafe extern "C" fn attach_store(target: u32, place: u32, kind: u32, store: u32) {
    unsafe {
        (theirs().attach_store)(target, place, kind, store);
        attached(target, place, None);
    }
}

pub unsafe extern "C" fn delete_framebuffers(count: i32, framebuffers: *const u32) {
    unsafe {
        [ATTACHMENT, FRAME].iter().for_each(|kind| forget(*kind, count, framebuffers));
        (theirs().delete_framebuffers)(count, framebuffers);
    }
}

pub unsafe extern "C" fn set_frame(target: u32, name: u32, value: i32) {
    unsafe {
        note([FRAME, framebuffer(target), name], [value as u32]);
        (theirs().set_frame)(target, name, value);
    }
}

pub unsafe extern "C" fn bind_feedback(target: u32, feedback: u32) {
    note([FEEDBACK, 0, 0], [feedback]);
    unsafe { (theirs().bind_feedback)(target, feedback) };
}

/// A size of zero stands for the whole buffer.
fn feedback_buffer(place: u32, buffer: u32, start: isize, size: isize) {
    let feedback = here(FEEDBACK, |notes| notes.0.get(&[FEEDBACK, 0, 0]).map_or(0, |said| said[0]));
    note([FEEDBACK_BUFFER, feedback, place], [buffer, start as u32, size as u32]);
}

pub unsafe extern "C" fn bind_whole_buffer(target: u32, place: u32, buffer: u32) {
    if target == FEEDBACK_BUFFERS {
        feedback_buffer(place, buffer, 0, 0);
    }
    unsafe { (theirs().bind_whole_buffer)(target, place, buffer) };
}

pub unsafe extern "C" fn bind_part(target: u32, place: u32, buffer: u32, start: isize, size: isize) {
    if target == FEEDBACK_BUFFERS {
        feedback_buffer(place, buffer, start, size);
    }
    unsafe { (theirs().bind_part)(target, place, buffer, start, size) };
}

pub unsafe extern "C" fn delete_feedbacks(count: i32, feedbacks: *const u32) {
    unsafe {
        forget(FEEDBACK_BUFFER, count, feedbacks);
        // If one of them was in use, none is now.
        forget_said(FEEDBACK, count, feedbacks);
        (theirs().delete_feedbacks)(count, feedbacks);
    }
}

pub fn query_begins(kind: u32, number: u32) {
    note([QUERY, kind, 0], [number]);
}

pub fn query_ends(kind: u32) {
    drop_note([QUERY, kind, 0]);
}

/// The query of this kind that is under way, unless the driver would not have it.
pub fn query(kind: u32) -> Option<u32> {
    here(QUERY, |notes| notes.0.get(&[QUERY, kind, 0]).map(|said| said[0]))
}

pub unsafe extern "C" fn save(display: usize, context: usize, stream: *mut Stream<'_>) -> u32 {
    unsafe {
        let is_saved = (theirs().save_context)(display, context, stream);
        let All { contexts, groups } = &*all();
        let nothing = Notes::default();
        let (group, notes) = contexts.get(&context).map_or((0, &nothing), |context| (context.group, &context.notes));
        (*stream).put(&group.to_le_bytes());
        (*stream).put(&notes.write());
        // Each of them has it. The first one counts.
        (*stream).put(&groups.get(&group).map_or(&nothing, |group| &group.notes).write());
        is_saved
    }
}

pub unsafe extern "C" fn load(display: usize, wishes: *const i32, stream: *mut Stream<'_>) -> usize {
    unsafe {
        let context = (theirs().load_context)(display, wishes, stream);
        let mut word = || {
            let mut word = [0; 4];
            (*stream).get(&mut word).then(|| u32::from_le_bytes(word))
        };
        let group = word().unwrap_or(0);
        let [notes, shared] = from_fn(|_| Notes::read(&mut word));
        if ABOUT_ARRAYS.iter().any(|kind| notes.has(*kind)) {
            arrays::is_apart();
        }
        let mut all = all();
        all.groups.entry(group).or_insert(Group { notes: shared, is_new: true });
        all.contexts.insert(context, Context { group, notes, is_new: version(wishes) > 1 });
        context
    }
}

pub unsafe extern "C" fn create(display: usize, config: usize, other: usize, wishes: *const i32) -> usize {
    unsafe {
        let context = (theirs().create_context)(display, config, other, wishes);
        if context != 0 {
            // For programs that draw with the oldest OpenGL ES there is nothing to say, here and after a save.
            all().add(context, other, version(wishes) > 1);
        }
        context
    }
}

/// Which OpenGL ES a context is wished to have.
///
/// # Safety
/// The wishes are pairs of a name and a value, up to the name that ends them.
unsafe fn version(mut wishes: *const i32) -> i32 {
    const VERSION: i32 = 0x3098;
    const END: i32 = 0x3038;
    if wishes.is_null() {
        return 1;
    }
    // SAFETY: as the caller promises.
    unsafe {
        loop {
            match *wishes {
                VERSION => return *wishes.add(1),
                END => return 1,
                _ => wishes = wishes.add(2),
            }
        }
    }
}

pub unsafe extern "C" fn destroy(display: usize, context: usize) -> u32 {
    all().remove(context);
    unsafe { (theirs().destroy_context)(display, context) }
}

/// Only now, in the first thread that has it, can a context be told anything.
pub unsafe extern "C" fn make_current(display: usize, draw: usize, read: usize, context: usize) -> u32 {
    let is_current = unsafe { (theirs().make_current)(display, draw, read, context) };
    if is_current != 0 {
        CURRENT.set(context);
        if all().is_new(context) {
            /// One after the other: what contexts share has to be there for the next one too.
            static TURN: Mutex<()> = Mutex::new(());
            let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
            let notes = all().take(context);
            if let Some([shared, notes]) = notes {
                // SAFETY: the context is the one of this thread now.
                unsafe { say_again(theirs(), &shared, &notes) };
            }
        }
    }
    is_current
}

/// Does something with another framebuffer in use. OpenGL ES 2 only knows one at a time.
unsafe fn with_framebuffer(theirs: &Theirs, framebuffer: u32, act: impl FnOnce()) {
    unsafe {
        let before = [(DRAW_FRAMEBUFFER, bound(BOUND_DRAW_FRAMEBUFFER)), (READ_FRAMEBUFFER, bound(BOUND_READ_FRAMEBUFFER))];
        (theirs.bind_framebuffer)(FRAMEBUFFER, framebuffer);
        act();
        (theirs.bind_framebuffer)(FRAMEBUFFER, before[0].1);
        if before[0].1 != before[1].1 {
            before.iter().for_each(|&(target, framebuffer)| (theirs.bind_framebuffer)(target, framebuffer));
        }
    }
}

/// Tells the context of this thread everything that the library has forgotten. What is bound stays bound.
unsafe fn say_again(theirs: &Theirs, shared: &Notes, notes: &Notes) {
    let float = f32::from_bits;
    // SAFETY: all of this the program has said before, in the same context.
    unsafe {
        // This is what attributes have that nobody has ever set.
        for place in 0..bound(MOST_ATTRIBUTES) {
            set_attribute(place, &[0.0, 0.0, 0.0, 1.0]);
        }
        arrays::bring_back(theirs, 0);
        for (&[kind, which, place], &said) in shared.0.iter().chain(&notes.0) {
            let [a, b, c, d, e, f] = said;
            match kind {
                BLEND_COLOUR => (theirs.blend_colour)(float(a), float(b), float(c), float(d)),
                COVERAGE => (theirs.coverage)(float(a), b as u8),
                SAMPLE_MASK => (theirs.sample_mask)(which, a),
                ATTRIBUTE => match a {
                    WHOLE => (theirs.whole_attribute)(which, b as i32, c as i32, d as i32, e as i32),
                    POSITIVE => (theirs.positive_attribute)(which, b, c, d, e),
                    _ => set_attribute(which, &[b, c, d, e].map(float)),
                },
                ARRAY => arrays::bring_back(theirs, which),
                LAYOUT | PLACE | CORNERS => arrays::tell_again(theirs, which, kind, place, said),
                STORE if (theirs.is_store)(which) != 0 => {
                    let before = bound(BOUND_RENDERBUFFER);
                    (theirs.bind_store)(RENDERBUFFER, which);
                    (theirs.store_with_samples)(RENDERBUFFER, a as i32, b, c as i32, d as i32);
                    (theirs.bind_store)(RENDERBUFFER, before);
                }
                TEXTURE => textures::make_again(theirs, which, place, said),
                UNIT => textures::bind_again(theirs, which, place, a),
                STENCIL_VIEW if (theirs.is_texture)(which) != 0 => levels::show_stencil_again(theirs, which, place, a as i32),
                IMAGE if (theirs.is_texture)(a) != 0 => (theirs.image)(which, a, b as i32, c as u8, d as i32, e, f),
                ATTACHMENT if (theirs.is_texture)(a) != 0 => with_framebuffer(theirs, which, || match d {
                    NO_LAYER => (theirs.attach_texture)(FRAMEBUFFER, place, b, a, c as i32),
                    _ => (theirs.attach_layer)(FRAMEBUFFER, place, a, c as i32, d as i32),
                }),
                FRAME => with_framebuffer(theirs, which, || (theirs.set_frame)(FRAMEBUFFER, place, a as i32)),
                FEEDBACK_BUFFER => {
                    let (object, buffer) = (bound(BOUND_FEEDBACK), bound(BOUND_FEEDBACK_BUFFER));
                    (theirs.bind_feedback)(FEEDBACK_OBJECT, which);
                    match c {
                        0 => (theirs.bind_whole_buffer)(FEEDBACK_BUFFERS, place, a),
                        _ => (theirs.bind_part)(FEEDBACK_BUFFERS, place, a, b as isize, c as isize),
                    }
                    (theirs.bind_feedback)(FEEDBACK_OBJECT, object);
                    (theirs.bind_buffer)(FEEDBACK_BUFFERS, buffer);
                }
                FEEDBACK => (theirs.bind_feedback)(FEEDBACK_OBJECT, a),
                QUERY => queries::begin(which, a),
                _ => {}
            }
        }
        // Other contexts see what they share only when the driver has got to it.
        if !shared.0.is_empty() {
            opengl::finish();
        }
        // What went wrong here is nothing that the program could make sense of.
        const MANY: usize = 100;
        for _ in 0..MANY {
            if (theirs.get_error)() == 0 {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_come_back_as_they_were() {
        let mut notes = Notes::default();
        notes.0.insert([BLEND_COLOUR, 0, 0], [1, 2, 3, 4, 0, 0]);
        notes.0.insert([ATTACHMENT, 7, DEPTH], [9, 0, 2, NO_LAYER, 0, 0]);
        assert_eq!([BLEND_COLOUR, IMAGE, ATTACHMENT, QUERY].map(|kind| notes.has(kind)), [true, false, true, false]);

        let data = notes.write();
        let read = |data: &[u8]| {
            let mut words = data.chunks_exact(4).map(|word| u32::from_le_bytes(word.try_into().unwrap()));
            Notes::read(&mut || words.next())
        };
        assert_eq!(read(&data), notes);
        assert_eq!(read(&data[..data.len() - 4]).0.len(), 1, "half a note is none");
        assert_eq!(read(&[]), Notes::default());
    }

    #[test]
    fn the_first_context_says_what_all_of_them_share() {
        let mut all = All { contexts: BTreeMap::new(), groups: BTreeMap::new() };
        // Number 9 is none that we know. The last one draws with the oldest OpenGL ES, and says nothing.
        for (context, other, is_new) in [(1, 0, true), (2, 1, true), (3, 9, true), (4, 2, false)] {
            all.add(context, other, is_new);
        }
        let group = |all: &All, context| all.contexts[&context].group;
        assert_eq!([2, 4].map(|context| group(&all, context)), [group(&all, 1); 2]);
        assert_ne!(group(&all, 3), group(&all, 1));

        let shared = Notes([([TEXTURE, 5, 0], [6; 6])].into());
        let of_1 = group(&all, 1);
        all.groups.insert(of_1, Group { notes: shared.clone(), is_new: true });
        assert_eq!([4, 3, 2, 1, 2].map(|context| all.take(context).map(|[shared, _]| shared)), [None, Some(Notes::default()), Some(shared), Some(Notes::default()), None]);

        [1, 2].iter().for_each(|context| all.remove(*context));
        assert!(all.groups[&of_1].notes.has(TEXTURE), "one of them is still there");
        all.remove(4);
        assert!(!all.groups.contains_key(&of_1));
    }

    #[test]
    fn a_version_is_found_among_the_wishes() {
        // SAFETY: each ends as it should.
        let versions = [&[0x3098, 3, 0x30FB, 1, 0x3038][..], &[0x30FB, 1, 0x3098, 2, 0x3038], &[0x3038]].map(|wishes| unsafe { version(wishes.as_ptr()) });
        assert_eq!(versions, [3, 2, 1]);
    }
}
