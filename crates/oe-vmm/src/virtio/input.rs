//! What a person does to the phone: a touch screen and a keyboard (section 5.8 of the standard).
//!
//! Such a device describes itself in Linux's own terms, and then sends Linux's own events, so Android sees it as
//! any other touch screen or keyboard. The names are those of Google's emulator: Google's images have files that
//! say how to take a device of that name.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::bus::lock;
use crate::record::{Kept, Record};
use crate::virtio::queue::Queue;
use crate::virtio::{Bell, Device, Kind, Settings};

const EVENTS: usize = 0;
/// The lights of the keyboard. Nobody looks at them.
const STATUS: usize = 1;

/// One of Linux's events: its kind, its code, and its value.
type Event = (u16, u16, u32);

/// The kinds of event.
mod kind {
    /// Everything since the last one of these happened at once.
    pub const DONE: u16 = 0;
    pub const KEY: u16 = 1;
    pub const AXIS: u16 = 3;
}

/// What a touch screen tells about each of several fingers.
mod axis {
    /// Which finger the next ones are about.
    pub const FINGER: u16 = 0x2F;
    pub const X: u16 = 0x35;
    pub const Y: u16 = 0x36;
    /// Another number for every touch, and [`LIFTED`](super::LIFTED) at its end.
    pub const TOUCH: u16 = 0x39;
    pub const PRESSURE: u16 = 0x3A;
}

const LIFTED: u32 = u32::MAX;
/// A finger that stays on the glass and is not a finger that only comes near it: Android takes it for that at a
/// pressure of zero.
pub const PRESSURE_MOST: u32 = 1024;
/// As many as Android follows.
const FINGERS: usize = 16;

/// What the guest asks about.
mod question {
    pub const NAME: u8 = 0x01;
    pub const IDS: u8 = 0x03;
    /// Which codes there are of a kind of event.
    pub const CODES: u8 = 0x11;
    /// The range of an axis.
    pub const AXIS: u8 = 0x12;
}

/// The device's description of itself. The guest writes a question, then reads the size of the answer, and it.
struct Description {
    question: [AtomicU8; 2],
    answers: Vec<([u8; 2], Vec<u8>)>,
}

/// Where the answer begins. Before it are the question, its size, and five empty bytes.
const ANSWER: u64 = 8;

impl Description {
    fn new(name: &str, answers: Vec<([u8; 2], Vec<u8>)>) -> Arc<Self> {
        // The bus is "virtual", and the rest counts nothing.
        let ids = [6u16, 0, 0, 0].map(u16::to_le_bytes).concat();
        let common = vec![([question::NAME, 0], name.as_bytes().to_vec()), ([question::IDS, 0], ids)];
        Arc::new(Self { question: Default::default(), answers: [common, answers].concat() })
    }
}

impl Settings for Description {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let question = [0, 1].map(|part: usize| self.question[part].load(Ordering::Acquire));
        let answer = self.answers.iter().find(|answer| answer.0 == question).map_or(&[][..], |answer| &answer.1);
        for (at, byte) in (offset..).zip(data) {
            *byte = match at {
                0 | 1 => question[at as usize],
                2 => answer.len() as u8,
                ANSWER.. => answer.get((at - ANSWER) as usize).copied().unwrap_or(0),
                _ => 0,
            };
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        for (at, byte) in (offset as usize..).zip(data) {
            if let Some(part) = self.question.get(at) {
                part.store(*byte, Ordering::Release);
            }
        }
    }
}

/// Numbers as bits that are set.
fn bits(numbers: impl IntoIterator<Item = u16>) -> Vec<u8> {
    let mut bits = Vec::new();
    for number in numbers {
        let place = usize::from(number / 8);
        bits.resize(bits.len().max(place + 1), 0);
        bits[place] |= 1 << (number % 8);
    }
    bits
}

/// The events on their way to the guest.
#[derive(Default)]
struct Way {
    waiting: Mutex<VecDeque<Event>>,
    bell: OnceLock<Arc<dyn Bell>>,
}

/// Far more than a person does in the time that Android may look away.
const WAITING_MOST: usize = 4096;

impl Way {
    /// Sends events that happen at once.
    fn send(&self, events: impl IntoIterator<Item = Event>) {
        let mut waiting = lock(&self.waiting);
        if waiting.len() < WAITING_MOST {
            waiting.extend(events);
            waiting.push_back((kind::DONE, 0, 0));
        }
        drop(waiting);
        if let Some(bell) = self.bell.get() {
            bell.ring();
        }
    }

    /// Presses a key and releases it.
    fn tap(&self, code: u16) {
        for down in [1, 0] {
            self.send([(kind::KEY, code, down)]);
        }
    }
}

/// A touch screen or a keyboard, as the guest sees it.
pub struct Input {
    description: Arc<Description>,
    way: Arc<Way>,
}

/// What is on its way to the guest. Whoever saves the machine first [lifts all fingers](Touch::lift).
impl Kept for Input {
    fn keep(&mut self, record: &mut Record) {
        for part in &self.description.question {
            let mut value = part.load(Ordering::Acquire);
            value.keep(record);
            part.store(value, Ordering::Release);
        }
        lock(&self.way.waiting).keep(record);
    }
}

impl Device for Input {
    fn kind(&self) -> Kind {
        Kind::Input
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> Vec<u16> {
        vec![64, 64]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        self.description.clone()
    }

    fn attach(&mut self, bell: Arc<dyn Bell>) {
        let _ = self.way.bell.set(bell);
    }

    fn start(&mut self, _: u64) {
        lock(&self.way.waiting).clear();
    }

    fn work(&mut self, queues: &mut [Queue]) {
        while let Some(chain) = queues[STATUS].pop() {
            queues[STATUS].push(chain);
        }
        queues[STATUS].signal();

        let mut waiting = lock(&self.way.waiting);
        while !waiting.is_empty()
            && let Some(mut chain) = queues[EVENTS].pop()
        {
            if let Some((kind, code, value)) = waiting.pop_front() {
                let _ = chain.write(&[&kind.to_le_bytes()[..], &code.to_le_bytes(), &value.to_le_bytes()].concat());
            }
            queues[EVENTS].push(chain);
        }
        drop(waiting);
        queues[EVENTS].signal();
    }
}

/// A finger on the screen, or one that leaves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finger {
    /// Tells it apart from the others while it is down.
    pub id: i32,
    /// Where it is, in points of the screen.
    pub x: u32,
    pub y: u32,
    /// Up to [`PRESSURE_MOST`]. Zero lifts it.
    pub pressure: u32,
}

/// Puts fingers on the touch screen.
pub struct Touch {
    way: Arc<Way>,
    /// Which finger has which of Linux's places.
    fingers: [Option<i32>; FINGERS],
    touches: u16,
}

/// The phone's touch screen. It has as many points as the picture, so that they need no conversion.
pub fn touch_screen(width: u32, height: u32) -> (Input, Touch) {
    let axes = [
        (axis::FINGER, FINGERS as u32 - 1),
        (axis::X, width - 1),
        (axis::Y, height - 1),
        (axis::TOUCH, u32::from(u16::MAX)),
        (axis::PRESSURE, PRESSURE_MOST),
    ];
    // Not that fingers touch the picture itself, though Linux has a word for that. Android knows it from the name.
    // Told so by us, the Linux of Android 11 adds a button that is pressed while a finger is down, but never
    // presses it, and Android takes every finger for one that only comes near.
    let mut answers = vec![([question::CODES, kind::AXIS as u8], bits(axes.map(|(code, _)| code)))];
    for (code, most) in axes {
        // From zero, and without noise that would have to be filtered.
        answers.push(([question::AXIS, code as u8], [0, most, 0, 0, 0].map(u32::to_le_bytes).concat()));
    }
    let way = Arc::new(Way::default());
    let description = Description::new("virtio_input_multi_touch_1", answers);
    (Input { description, way: way.clone() }, Touch { way, fingers: [None; FINGERS], touches: 0 })
}

impl Touch {
    /// Lifts all fingers.
    pub fn lift(&mut self) {
        let fingers: Vec<_> = self.fingers.iter().flatten().map(|id| Finger { id: *id, x: 0, y: 0, pressure: 0 }).collect();
        self.touch(&fingers);
    }

    /// Moves, adds and lifts all of these at once. Fingers that are not named stay where they are.
    pub fn touch(&mut self, fingers: &[Finger]) {
        let mut events = Vec::new();
        for finger in fingers {
            let place = |id| self.fingers.iter().position(|taken| *taken == id);
            let known = place(Some(finger.id));
            // Without a free place there are more fingers than Android can follow.
            let Some(at) = known.or_else(|| place(None).filter(|_| finger.pressure > 0)) else { continue };
            let mut tell = |code, value| events.push((kind::AXIS, code, value));
            tell(axis::FINGER, at as u32);
            if finger.pressure == 0 {
                self.fingers[at] = None;
                tell(axis::TOUCH, LIFTED);
                continue;
            }
            if known.is_none() {
                self.fingers[at] = Some(finger.id);
                tell(axis::TOUCH, u32::from(self.touches));
                self.touches = self.touches.wrapping_add(1);
            }
            tell(axis::X, finger.x);
            tell(axis::Y, finger.y);
            tell(axis::PRESSURE, finger.pressure.min(PRESSURE_MOST));
        }
        if !events.is_empty() {
            self.way.send(events);
        }
    }
}

/// Presses keys.
pub struct Keys {
    way: Arc<Way>,
    /// To the other keyboard: see [`keyboards`].
    beside: Arc<Way>,
}

/// What the keys of a US keyboard type, row by row: the number of the first key, and the characters without and
/// with shift.
const ROWS: [(u16, &str, &str); 6] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (15, "\tqwertyuiop[]\n", "\tQWERTYUIOP{}\n"),
    (30, "asdfghjkl;'", "ASDFGHJKL:\""),
    (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    (57, " ", " "),
    // Not where a PC's keyboard has it: this is what Android's table of the emulator's keys says.
    (399, "`", "~"),
];

/// Keys by name. The names are those of web pages, which Google's emulator uses too.
const NAMED: [(&str, u16); 14] = [
    ("Escape", 1),
    ("Backspace", 14),
    ("Tab", 15),
    ("Enter", 28),
    ("ArrowUp", 103),
    ("ArrowLeft", 105),
    ("ArrowRight", 106),
    ("ArrowDown", 108),
    ("AudioVolumeDown", 114),
    ("AudioVolumeUp", 115),
    ("Power", 116),
    ("GoBack", 158),
    ("GoHome", 102),
    ("AppSwitch", 580),
];

/// The keys of the other keyboard.
const BESIDE: [(&str, u16); 5] = [("Home", 102), ("PageUp", 104), ("End", 107), ("PageDown", 109), ("Delete", 111)];
/// The letters that mean something with Control: select all, undo, cut, copy and paste.
const WITH_CONTROL: [(char, u16); 5] = [('a', 30), ('z', 44), ('x', 45), ('c', 46), ('v', 47)];

const SHIFT: u16 = 42;
const CONTROL: u16 = 29;

/// The phone's keys and a keyboard, and another keyboard with what is missing on that one. Android's table for the
/// first has nothing for Delete, on Android 11 nothing for Control, and takes the PC's Home and End for the phone's
/// home button and for hanging up. The second has no name that Android knows, so it is taken for any PC's. Without
/// a Q it is none that somebody could type on, so Android still shows its own keyboard.
pub fn keyboards() -> (Input, Input, Keys) {
    let typing = ROWS.iter().flat_map(|(first, keys, _)| *first..*first + keys.len() as u16);
    let codes = typing.chain(NAMED.map(|(_, code)| code)).chain([SHIFT]);
    let beside = BESIDE.map(|(_, code)| code).into_iter().chain(WITH_CONTROL.map(|(_, code)| code)).chain([CONTROL]);
    let input = |name: &str, codes: Vec<u8>| Input {
        description: Description::new(name, vec![([question::CODES, kind::KEY as u8], codes)]),
        way: Arc::default(),
    };
    let (first, second) = (input("qwerty2", bits(codes)), input("open-emulator keys", bits(beside)));
    let keys = Keys { way: first.way.clone(), beside: second.way.clone() };
    (first, second, keys)
}

/// The key that types a character, and whether shift is held with it.
fn typed(character: char) -> Option<(u16, bool)> {
    ROWS.iter().find_map(|(first, plain, shifted)| {
        let place = |keys: &str| keys.chars().position(|key| key == character).map(|at| first + at as u16);
        place(plain).map(|code| (code, false)).or_else(|| place(shifted).map(|code| (code, true)))
    })
}

impl Keys {
    /// Presses the key with this name, and releases it, or a letter with Control: "Control+a". Says whether there
    /// is one.
    pub fn press(&self, name: &str) -> bool {
        if let Some(letter) = name.strip_prefix("Control+") {
            let Some((_, code)) = WITH_CONTROL.iter().find(|(known, _)| letter.chars().eq([*known])) else { return false };
            self.beside.send([(kind::KEY, CONTROL, 1)]);
            self.beside.tap(*code);
            self.beside.send([(kind::KEY, CONTROL, 0)]);
            return true;
        }
        let place = |keys: &[(&str, u16)]| keys.iter().find(|(known, _)| *known == name).map(|(_, code)| *code);
        if let Some(code) = place(&NAMED) {
            self.way.tap(code);
        } else if let Some(code) = place(&BESIDE) {
            self.beside.tap(code);
        } else {
            return false;
        }
        true
    }

    /// Types a text. Characters without a key are left out.
    pub fn write(&self, text: &str) {
        for (code, shift) in text.chars().filter_map(typed) {
            if shift {
                self.way.send([(kind::KEY, SHIFT, 1)]);
            }
            self.way.tap(code);
            if shift {
                self.way.send([(kind::KEY, SHIFT, 0)]);
            }
        }
    }
}

#[cfg(test)]
impl Input {
    /// All events since the last call.
    pub fn events(&self) -> Vec<Event> {
        lock(&self.way.waiting).drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::queue::tests::queue;

    /// What the guest hears in answer to a question.
    fn ask(input: &Input, question: u8, detail: u8) -> Vec<u8> {
        let settings = input.settings();
        settings.write(0, &[question]);
        settings.write(1, &[detail]);
        let mut size = [0];
        settings.read(2, &mut size);
        let mut answer = vec![0; usize::from(size[0])];
        settings.read(ANSWER, &mut answer);
        answer
    }

    #[test]
    fn devices_describe_themselves() {
        let (screen, _) = touch_screen(1080, 1920);
        assert_eq!(ask(&screen, 1, 0), b"virtio_input_multi_touch_1");
        assert!(ask(&screen, 0x10, 0).is_empty(), "Android 11 would take every finger for one that only comes near");
        assert_eq!(ask(&screen, 0x11, 1), b"", "it has no keys");
        assert_eq!(ask(&screen, 0x11, 3), [0, 0, 0, 0, 0, 0x80, 0x60, 6]);
        assert_eq!(ask(&screen, 0x12, 0x35), [[0; 4], 1079u32.to_le_bytes(), [0; 4], [0; 4], [0; 4]].concat());
        assert_eq!(ask(&screen, 0x12, 0), b"", "no such axis");

        let (keyboard, beside, _) = keyboards();
        let keys = ask(&keyboard, 0x11, 1);
        let has = |keys: &[u8], code: usize| keys.get(code / 8).is_some_and(|byte| byte >> (code % 8) & 1 == 1);
        assert_eq!([1, 2, 13, 15, 28, 30, 42, 53, 57, 116, 580].map(|code| has(&keys, code)), [true; 11]);
        assert_eq!([0, 29, 54, 581].map(|code| has(&keys, code)), [false; 4]);
        assert!(keys.len() <= 128, "it fits");
        let keys = ask(&beside, 0x11, 1);
        assert_eq!([29, 30, 44, 102, 111, 16].map(|code| has(&keys, code)), [true, true, true, true, true, false], "no Q");
        assert_eq!(ask(&beside, 1, 0), b"open-emulator keys");
    }

    #[test]
    fn fingers_come_move_and_go() {
        let (screen, mut touch) = touch_screen(1080, 1920);
        let finger = |id, x, pressure| Finger { id, x, y: 7, pressure };
        const DONE: Event = (0, 0, 0);
        touch.touch(&[finger(20, 5, 512)]);
        assert_eq!(screen.events(), [(3, 0x2F, 0), (3, 0x39, 0), (3, 0x35, 5), (3, 0x36, 7), (3, 0x3A, 512), DONE]);
        // The first moves while a second comes.
        touch.touch(&[finger(20, 6, 512), finger(0, 9, 5000)]);
        let first = [(3, 0x2F, 0), (3, 0x35, 6), (3, 0x36, 7), (3, 0x3A, 512)];
        let second = [(3, 0x2F, 1), (3, 0x39, 1), (3, 0x35, 9), (3, 0x36, 7), (3, 0x3A, 1024), DONE];
        assert_eq!(screen.events(), [&first[..], &second].concat());
        touch.touch(&[finger(20, 6, 0)]);
        assert_eq!(screen.events(), [(3, 0x2F, 0), (3, 0x39, u32::MAX), DONE]);
        touch.touch(&[finger(20, 6, 0)]);
        assert_eq!(screen.events(), [], "it is gone already");

        // More than Android can follow.
        touch.touch(&(100..120).map(|id| finger(id, 1, 1)).collect::<Vec<_>>());
        assert_eq!(screen.events().iter().filter(|event| event.1 == 0x39).count(), FINGERS - 1);
        touch.touch(&[finger(0, 0, 0)]);
        touch.touch(&[finger(119, 1, 1)]);
        assert_eq!(screen.events()[3..5], [(3, 0x2F, 1), (3, 0x39, 17)], "the free place is taken again");
    }

    #[test]
    fn no_finger_stays_down_when_the_machine_is_saved() {
        let ((mut before, mut touch), (mut after, _)) = (touch_screen(100, 100), touch_screen(100, 100));
        touch.touch(&[1, 2].map(|id| Finger { id, x: 3, y: 4, pressure: 5 }));
        before.events();
        touch.lift();
        crate::record::test::pass(&mut before, &mut after);
        let lifted = |place| [(3, 0x2F, place), (3, 0x39, LIFTED)];
        assert_eq!(after.events(), [&lifted(0)[..], &lifted(1), &[(0, 0, 0)]].concat());
        before.events();
        touch.lift();
        assert_eq!(before.events(), []);
    }

    #[test]
    fn keys_type() {
        let (keyboard, beside, keys) = keyboards();
        assert!(keys.press("GoHome") && !keys.press("F13") && !keys.press(""));
        assert_eq!(keyboard.events(), [(1, 102, 1), (0, 0, 0), (1, 102, 0), (0, 0, 0)]);
        assert!(keys.press("Control+a") && !keys.press("Control+") && !keys.press("Control+ab") && !keys.press("Control+A"));
        assert!(keys.press("Delete") && beside.way.waiting.lock().unwrap().len() > 8 && keyboard.events().is_empty());
        let pressed: Vec<_> = beside.events().into_iter().filter(|event| event.0 == 1).collect();
        assert_eq!(pressed, [(1, 29, 1), (1, 30, 1), (1, 30, 0), (1, 29, 0), (1, 111, 1), (1, 111, 0)]);
        keys.write("żA");
        let pressed: Vec<_> = keyboard.events().into_iter().filter(|event| event.0 == 1).collect();
        assert_eq!(pressed, [(1, 42, 1), (1, 30, 1), (1, 30, 0), (1, 42, 0)]);
        // Every printable character of ASCII has a key.
        assert!((' '..='~').all(|character| typed(character).is_some()));
        assert_eq!([typed('q'), typed('}'), typed('~'), typed('\\'), typed('?')], [
            Some((16, false)),
            Some((27, true)),
            Some((399, true)),
            Some((43, false)),
            Some((53, true))
        ]);
    }

    #[test]
    fn events_wait_for_a_guest_that_makes_room() {
        let (mut screen, mut touch) = touch_screen(100, 100);
        let ((events, mut driver), (status, _)) = (queue(false), queue(false));
        let mut queues = [events, status];
        touch.touch(&[Finger { id: 0, x: 3, y: 4, pressure: 5 }]);
        screen.work(&mut queues);
        for event in [[3, 0, 0x2F, 0, 0, 0, 0, 0], [3, 0, 0x39, 0, 0, 0, 0, 0], [3, 0, 0x35, 0, 3, 0, 0, 0]] {
            driver.offer(&[], &[8]);
            screen.work(&mut queues);
            assert_eq!((driver.finished(), driver.piece(0, 8)), (Some(8), event.to_vec()));
        }
        assert_eq!(super::lock(&screen.way.waiting).len(), 3);
    }
}
