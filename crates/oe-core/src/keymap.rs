//! Keys on this PC mapped to touches on Android's screen: a game's on-screen buttons played from a
//! keyboard, the way LDPlayer and BlueStacks do it.
//!
//! A map is a list of controls for one app, by package name, so every game keeps its own. Places are
//! fractions of the display, so a map survives a device with another panel size. [`KeyMapper`] turns
//! key presses and releases into touches, several fingers at once.
//!
//! The mouse's other buttons, its wheel and a gamepad's buttons are keys as well, by names of their
//! own (`MouseRight`, `WheelUp`, `PadA`). A gamepad's sticks need no place in a map: the left one
//! pushes the map's joystick, as far as it is pushed itself, and the right one looks around.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use oe_engine::grpc::TouchPoint;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Fingers 1 to 8 hold taps; joysticks take 9 and 10. The emulator tracks up to ten touches and maps
/// each identifier to a free slot of its own; the mouse, the wheel (19) and played-back macros (from
/// 20) use ids of their own.
const TAP_FINGERS: std::ops::RangeInclusive<i32> = 1..=8;
const STICK_FINGERS: [i32; 2] = [9, 10];
/// Swipes take turns, so one can begin before the last has ended.
const SWIPE_FINGERS: std::ops::RangeInclusive<i32> = 11..=14;
/// Looking around takes two in turn: where one runs out of room, the other lands in the middle.
const LOOK_FINGERS: [i32; 2] = [15, 16];
const PAD_STICK_FINGER: i32 = 17;
/// Fingers that move for as long as they are down. They never tap, so nothing has to wait for them.
pub const MOVING_FINGERS: std::ops::RangeInclusive<i32> = 15..=17;
/// How long a swipe takes, and how many steps it has.
const SWIPE_MS: u64 = 120;
const SWIPE_STEPS: u64 = 10;
/// How far a new swipe goes, as a fraction of the display's shorter side.
const SWIPE_LENGTH: f32 = 0.3;
/// How far from its middle the finger that looks around may go, as a fraction of the shorter side.
const LOOK_ROOM: f32 = 0.4;
/// How far a gamepad's stick has to be pushed before it counts.
const PAD_REST: f32 = 0.2;
/// The key whose presses go to the left mouse button while the mouse looks around.
pub const FIRE: &str = "MouseLeft";
/// A stick's finger lands on its centre first and slides a frame later: games with floating sticks
/// anchor the stick where the finger lands.
pub const STICK_SLIDE_MS: u64 = 16;
/// How far a stick reaches, as a fraction of the display's shorter side.
pub const JOYSTICK_RADIUS: f32 = 0.11;
const MIN_RADIUS: f32 = 0.04;
const MAX_RADIUS: f32 = 0.3;
/// The virtual touchscreen's pressure range is 0 to 1024; anything above 0 is a finger down.
pub const PRESSURE: i32 = 512;

/// A place on the display, as fractions of its width and height.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub fn new(x: f32, y: f32) -> Point {
        Point { x: x.clamp(0.0, 1.0), y: y.clamp(0.0, 1.0) }
    }

    /// The display pixel at this place.
    pub fn pixels(self, (width, height): (u32, u32)) -> (i32, i32) {
        let pixel = |fraction: f32, size: u32| (fraction.clamp(0.0, 1.0) * (size.max(1) - 1) as f32).round() as i32;
        (pixel(self.x, width), pixel(self.y, height))
    }

    /// The place of a display pixel.
    pub fn of_pixel(x: f32, y: f32, (width, height): (u32, u32)) -> Point {
        Point::new(x / (width.max(2) - 1) as f32, y / (height.max(2) - 1) as f32)
    }
}

/// A key by where it sits on the keyboard (`KeyW`), so a map works whatever the layout, and by what
/// is printed on it, for its badge.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyBind {
    pub code: String,
    pub label: String,
}

impl KeyBind {
    pub fn new(code: &str, label: &str) -> KeyBind {
        KeyBind { code: code.to_owned(), label: label.to_owned() }
    }
}

/// Which four keys push a joystick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickKeys {
    Wasd,
    Arrows,
}

/// What a key does at its place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    Tap,
    /// Taps this many times a second for as long as it is held. At most ten: more often than that a
    /// game that looks once a frame would miss some of them.
    Repeat(u32),
    /// Swipes one step to a side, right and down: `(0.0, -1.0)` is up.
    Swipe(f32, f32),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Control {
    /// A finger on `at` for as long as the key is held: a tap, or a hold. With `per_second` it taps
    /// again and again instead, that often.
    Tap {
        key: KeyBind,
        at: Point,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        per_second: Option<u32>,
    },
    /// A quick swipe from `at`, by this much of the display's shorter side to the right and down.
    Swipe { key: KeyBind, at: Point, by: (f32, f32) },
    /// The key takes the mouse, or gives it back. While it is taken, moving it drags a finger around
    /// `at`, which is how a game on a phone looks around and aims.
    Aim { key: KeyBind, at: Point, speed: f32 },
    /// A stick under one finger, pushed by four keys; two held together push it diagonally.
    Joystick { up: KeyBind, left: KeyBind, down: KeyBind, right: KeyBind, center: Point, radius: f32 },
}

impl Control {
    pub fn joystick(center: Point, keys: StickKeys) -> Control {
        let [up, left, down, right] = match keys {
            StickKeys::Wasd => [("KeyW", "W"), ("KeyA", "A"), ("KeyS", "S"), ("KeyD", "D")],
            StickKeys::Arrows => [("ArrowUp", "↑"), ("ArrowLeft", "←"), ("ArrowDown", "↓"), ("ArrowRight", "→")],
        }
        .map(|(code, label)| KeyBind::new(code, label));
        Control::Joystick { up, left, down, right, center, radius: JOYSTICK_RADIUS }
    }

    pub fn tap(key: KeyBind, at: Point) -> Control {
        Control::Tap { key, at, per_second: None }
    }

    /// `towards` is one step to a side: `(0.0, -1.0)` swipes up.
    pub fn swipe(key: KeyBind, at: Point, towards: (f32, f32)) -> Control {
        Control::Swipe { key, at, by: (towards.0 * SWIPE_LENGTH, towards.1 * SWIPE_LENGTH) }
    }

    pub fn keys(&self) -> Vec<&KeyBind> {
        match self {
            Control::Tap { key, .. } | Control::Swipe { key, .. } | Control::Aim { key, .. } => vec![key],
            Control::Joystick { up, left, down, right, .. } => vec![up, left, down, right],
        }
    }

    pub fn uses(&self, code: &str) -> bool {
        self.keys().iter().any(|key| key.code == code)
    }

    /// Where the control is drawn, and where it is picked up to be moved.
    pub fn anchor(&self) -> Point {
        match self {
            Control::Tap { at, .. } | Control::Swipe { at, .. } | Control::Aim { at, .. } => *at,
            Control::Joystick { center, .. } => *center,
        }
    }

    pub fn moved(&self, to: Point) -> Control {
        let mut moved = self.clone();
        match &mut moved {
            Control::Tap { at, .. } | Control::Swipe { at, .. } | Control::Aim { at, .. } => *at = to,
            Control::Joystick { center, .. } => *center = to,
        }
        moved
    }

    /// The control on another key. A joystick keeps its four.
    pub fn with_key(&self, key: KeyBind) -> Control {
        let mut changed = self.clone();
        match &mut changed {
            Control::Tap { key: old, .. } | Control::Swipe { key: old, .. } | Control::Aim { key: old, .. } => *old = key,
            Control::Joystick { .. } => {}
        }
        changed
    }

    /// A joystick made bigger or smaller, a swipe longer or shorter, a mouse that looks around
    /// faster or slower; a tap as it is.
    pub fn resized(&self, factor: f32) -> Control {
        let mut changed = self.clone();
        match &mut changed {
            Control::Joystick { radius, .. } => *radius = (*radius * factor).clamp(MIN_RADIUS, MAX_RADIUS),
            Control::Swipe { by, .. } => {
                let length = by.0.hypot(by.1).max(0.001);
                let factor = (length * factor).clamp(0.05, 1.0) / length;
                *by = (by.0 * factor, by.1 * factor);
            }
            Control::Aim { speed, .. } => *speed = (*speed * factor).clamp(0.1, 10.0),
            Control::Tap { .. } => {}
        }
        changed
    }

    /// The same key at the same place, doing something else there. A joystick and the mouse stay
    /// what they are.
    pub fn acting(&self, act: Act) -> Control {
        let (Control::Tap { key, at, .. } | Control::Swipe { key, at, .. }) = self else { return self.clone() };
        let (key, at) = (key.clone(), *at);
        match act {
            Act::Tap => Control::tap(key, at),
            Act::Repeat(times) => Control::Tap { key, at, per_second: Some(times) },
            Act::Swipe(right, down) => Control::swipe(key, at, (right, down)),
        }
    }

    /// What it does, for [`Control::acting`]; `None` for a joystick and the mouse.
    pub fn act(&self) -> Option<Act> {
        match self {
            Control::Tap { per_second, .. } => Some(per_second.map_or(Act::Tap, Act::Repeat)),
            Control::Swipe { by: (x, y), .. } if x.abs() > y.abs() => Some(Act::Swipe(x.signum(), 0.0)),
            Control::Swipe { by: (_, y), .. } => Some(Act::Swipe(0.0, y.signum())),
            _ => None,
        }
    }
}

/// Every app's map, and whether maps are used and shown at all. Kept in `keymaps.json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyMaps {
    pub enabled: bool,
    pub show_on_screen: bool,
    /// By package name.
    pub apps: BTreeMap<String, Vec<Control>>,
}

impl Default for KeyMaps {
    fn default() -> KeyMaps {
        KeyMaps { enabled: true, show_on_screen: true, apps: BTreeMap::new() }
    }
}

/// Read leniently: a control this version cannot read is left out rather than costing the whole
/// file, which the next save would then overwrite.
impl<'de> Deserialize<'de> for KeyMaps {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<KeyMaps, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        let flag = |name: &str| raw.get(name).and_then(Value::as_bool).unwrap_or(true);
        let mut apps = BTreeMap::new();
        if let Some(Value::Object(by_app)) = raw.get("apps") {
            for (package, controls) in by_app {
                let controls: Vec<Control> = controls
                    .as_array()
                    .map(|list| list.iter().filter_map(|control| serde_json::from_value(control.clone()).ok()).collect())
                    .unwrap_or_default();
                if !controls.is_empty() {
                    apps.insert(package.clone(), controls);
                }
            }
        }
        Ok(KeyMaps { enabled: flag("enabled"), show_on_screen: flag("showOnScreen"), apps })
    }
}

/// One app's keys as a file to keep or to give to somebody.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyMapFile {
    /// The package the keys were made for.
    pub app: String,
    pub controls: Vec<Control>,
}

impl KeyMapFile {
    /// `None` for a file that has no keys in it that this version can read.
    pub fn read(text: &str) -> Option<KeyMapFile> {
        let raw: Value = serde_json::from_str(text).ok()?;
        let controls: Vec<Control> = raw.get("controls")?.as_array()?.iter().take(200).filter_map(|control| serde_json::from_value(control.clone()).ok()).collect();
        let app = raw.get("app").and_then(Value::as_str).unwrap_or_default().to_owned();
        (!controls.is_empty()).then_some(KeyMapFile { app, controls })
    }
}

impl KeyMaps {
    /// The controls of one app; none for an app without a map, or when the app is not known.
    pub fn controls(&self, package: Option<&str>) -> &[Control] {
        package.and_then(|package| self.apps.get(package)).map_or(&[], Vec::as_slice)
    }
}

/// The package of the app on the screen, from the resumed-activity line `dumpsys activity
/// activities` prints: `mResumedActivity: ActivityRecord{e51177a u0 com.android.settings/.Settings
/// t7}` on Android 11, `topResumedActivity=ActivityRecord{6c2e4a2 u0 com.x/.Main t9}` on Android 14.
pub fn foreground_package(dumpsys: &str) -> Option<String> {
    dumpsys.lines().filter(|line| line.contains("ResumedActivity")).find_map(|line| {
        line.split_whitespace().find_map(|token| {
            let (package, _) = token.split_once('/')?;
            let well_formed = package.contains('.') && package.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
            well_formed.then(|| package.to_owned())
        })
    })
}

/// Touches to send `after_ms` after the key: most go at once; a stick slides a moment later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TouchStep {
    pub after_ms: u64,
    pub touches: Vec<TouchPoint>,
}

fn touch(id: i32, (x, y): (i32, i32), down: bool) -> TouchPoint {
    TouchPoint { id, x, y, pressure: if down { PRESSURE } else { 0 } }
}

fn now(touches: Vec<TouchPoint>) -> TouchStep {
    TouchStep { after_ms: 0, touches }
}

/// What a held key is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Holding {
    /// Whether the finger is down now, and how often it taps, when it does so again and again.
    /// `press` tells this press from the ones before it.
    Tap { finger: i32, at: (i32, i32), down: bool, per_second: Option<u32>, press: u32 },
    /// The press did it all.
    Done,
    /// Pushing the stick whose up key is this.
    Stick { up: String },
}

#[derive(Debug, Clone)]
struct Stick {
    /// up, left, down, right.
    keys: [String; 4],
    finger: i32,
    center: (i32, i32),
    reach: f32,
    limits: (i32, i32),
    /// Where its finger is, while it is down.
    at: Option<(i32, i32)>,
}

/// A finger that looks around.
#[derive(Debug, Clone)]
struct Look {
    middle: (f32, f32),
    room: f32,
    limits: (f32, f32),
    /// Pixels for each step of the mouse.
    scale: f32,
    /// Which of the two fingers, and where it is while it is down.
    finger: usize,
    at: Option<(f32, f32)>,
}

impl Look {
    fn new(at: Point, speed: f32, size: (u32, u32)) -> Look {
        let short = size.0.min(size.1) as f32;
        let middle = at.pixels(size);
        Look {
            middle: (middle.0 as f32, middle.1 as f32),
            room: short * LOOK_ROOM,
            limits: (size.0.max(1) as f32 - 1.0, size.1.max(1) as f32 - 1.0),
            scale: speed * short / 1080.0,
            finger: 0,
            at: None,
        }
    }

    fn turn(&mut self, dx: f32, dy: f32) -> Vec<TouchPoint> {
        let pixel = |(x, y): (f32, f32)| (x.round() as i32, y.round() as i32);
        let mut touches = Vec::new();
        let from = self.at.unwrap_or_else(|| {
            touches.push(touch(LOOK_FINGERS[self.finger], pixel(self.middle), true));
            self.middle
        });
        let mut to = (from.0 + dx * self.scale, from.1 + dy * self.scale);
        let fits = |(x, y): (f32, f32)| {
            (x - self.middle.0).hypot(y - self.middle.1) <= self.room && (0.0..=self.limits.0).contains(&x) && (0.0..=self.limits.1).contains(&y)
        };
        if !fits(to) {
            // Out of room: the other finger goes on from the middle.
            touches.push(touch(LOOK_FINGERS[self.finger], pixel(from), false));
            self.finger = 1 - self.finger;
            touches.push(touch(LOOK_FINGERS[self.finger], pixel(self.middle), true));
            let length = (dx * self.scale).hypot(dy * self.scale).max(0.001);
            let step = length.min(self.room) / length;
            to = (self.middle.0 + dx * self.scale * step, self.middle.1 + dy * self.scale * step);
            to = (to.0.clamp(0.0, self.limits.0), to.1.clamp(0.0, self.limits.1));
        }
        touches.push(touch(LOOK_FINGERS[self.finger], pixel(to), true));
        self.at = Some(to);
        touches
    }

    fn lift(&mut self) -> Option<TouchPoint> {
        self.at.take().map(|(x, y)| touch(LOOK_FINGERS[self.finger], (x.round() as i32, y.round() as i32), false))
    }
}

/// Turns keys into touches, keeping track of which fingers are down.
#[derive(Default)]
pub struct KeyMapper {
    held: HashMap<String, Holding>,
    sticks: Vec<Stick>,
    /// While the mouse is taken.
    aim: Option<Look>,
    /// While a gamepad's right stick is pushed.
    pad_look: Option<Look>,
    /// Where the finger of a gamepad's left stick is, and since when it is down.
    pad_stick: Option<((i32, i32), Duration)>,
    swipes: i32,
    presses: u32,
}

impl KeyMapper {
    /// The touches a key going down or up makes, or `None` when the key is not the map's, so it is
    /// Android's to type. A release always undoes what its press did, even when the app on the screen
    /// or its map changed in between; a repeat of a held key is the map's and sends nothing.
    pub fn key(&mut self, controls: &[Control], code: &str, down: bool, size: (u32, u32)) -> Option<Vec<TouchStep>> {
        if !down {
            return Some(match self.held.remove(code)? {
                Holding::Tap { finger, at, down: true, .. } => vec![now(vec![touch(finger, at, false)])],
                Holding::Tap { .. } | Holding::Done => Vec::new(),
                Holding::Stick { up } => self.push_stick(&up),
            });
        }
        if self.held.contains_key(code) {
            return Some(Vec::new());
        }
        match controls.iter().find(|control| control.uses(code))? {
            Control::Swipe { at, by, .. } => {
                self.held.insert(code.to_owned(), Holding::Done);
                let finger = SWIPE_FINGERS.start() + self.swipes % SWIPE_FINGERS.count() as i32;
                self.swipes = self.swipes.wrapping_add(1) & 0xff;
                let short = size.0.min(size.1) as f32;
                let from = at.pixels(size);
                let place = |part: f32| {
                    let along = |from: i32, by: f32, size: u32| ((from as f32 + by * short * part).round() as i32).clamp(0, size.max(1) as i32 - 1);
                    (along(from.0, by.0, size.0), along(from.1, by.1, size.1))
                };
                let mut steps: Vec<TouchStep> = (0..=SWIPE_STEPS)
                    .map(|step| TouchStep { after_ms: SWIPE_MS * step / SWIPE_STEPS, touches: vec![touch(finger, place(step as f32 / SWIPE_STEPS as f32), true)] })
                    .collect();
                steps.push(TouchStep { after_ms: SWIPE_MS, touches: vec![touch(finger, place(1.0), false)] });
                Some(steps)
            }
            Control::Aim { at, speed, .. } => {
                self.held.insert(code.to_owned(), Holding::Done);
                if self.aim.is_some() {
                    return Some(self.stop_aiming().into_iter().map(|lift| now(vec![lift])).collect());
                }
                self.aim = Some(Look::new(*at, *speed, size));
                Some(Vec::new())
            }
            Control::Tap { at, per_second, .. } => {
                // Eight taps held at once is the most there are fingers for; a ninth does nothing.
                let Some(finger) = TAP_FINGERS.clone().find(|finger| !self.held.values().any(|holding| matches!(holding, Holding::Tap { finger: used, .. } if used == finger))) else {
                    return Some(Vec::new());
                };
                let at = at.pixels(size);
                self.presses = self.presses.wrapping_add(1);
                self.held.insert(code.to_owned(), Holding::Tap { finger, at, down: true, per_second: *per_second, press: self.presses });
                Some(vec![now(vec![touch(finger, at, true)])])
            }
            Control::Joystick { up, left, down, right, center, radius } => {
                if !self.sticks.iter().any(|stick| stick.keys[0] == up.code) {
                    let Some(finger) = STICK_FINGERS.into_iter().find(|finger| !self.sticks.iter().any(|stick| stick.finger == *finger)) else {
                        return Some(Vec::new());
                    };
                    self.sticks.push(Stick {
                        keys: [up, left, down, right].map(|key| key.code.clone()),
                        finger,
                        center: center.pixels(size),
                        reach: radius * size.0.min(size.1) as f32,
                        limits: (size.0.max(1) as i32 - 1, size.1.max(1) as i32 - 1),
                        at: None,
                    });
                }
                self.held.insert(code.to_owned(), Holding::Stick { up: up.code.clone() });
                Some(self.push_stick(&up.code))
            }
        }
    }

    /// The next touch of a key that taps again and again, and how long after it the one after that
    /// is due. `None` when this `press` of the key is over, even if it is held again.
    pub fn pulse(&mut self, code: &str, press: u32) -> Option<(TouchPoint, Duration)> {
        let Some(Holding::Tap { finger, at, down, per_second: Some(times), press: held }) = self.held.get_mut(code) else { return None };
        if *held != press {
            return None;
        }
        *down = !*down;
        // As long down as up.
        Some((touch(*finger, *at, *down), Duration::from_micros(500_000 / u64::from((*times).clamp(1, 10)))))
    }

    /// How long until the first [`KeyMapper::pulse`] of a key that has just gone down, and which press this is.
    pub fn repeats(&self, code: &str) -> Option<(Duration, u32)> {
        match self.held.get(code) {
            Some(Holding::Tap { per_second: Some(times), press, .. }) => Some((Duration::from_micros(500_000 / u64::from((*times).clamp(1, 10))), *press)),
            _ => None,
        }
    }

    /// Whether the mouse is taken, and its moves are for [`KeyMapper::aim`].
    pub fn is_aiming(&self) -> bool {
        self.aim.is_some()
    }

    /// The mouse has moved by this many of its own steps.
    pub fn aim(&mut self, dx: f32, dy: f32) -> Vec<TouchPoint> {
        self.aim.as_mut().map(|look| look.turn(dx, dy)).unwrap_or_default()
    }

    /// Gives the mouse back.
    pub fn stop_aiming(&mut self) -> Option<TouchPoint> {
        self.aim.take()?.lift()
    }

    /// Where a gamepad's sticks are, from -1 to 1, right and down: the left one moves, the right one
    /// looks around. To be called again and again for as long as one of them is pushed, with the
    /// time since the last call.
    pub fn pad(&mut self, controls: &[Control], left: (f32, f32), right: (f32, f32), since: Duration, size: (u32, u32)) -> Vec<TouchPoint> {
        // From nothing at the edge of its rest to all of it, so it does not begin with a jump.
        let pushed = |(x, y): (f32, f32)| {
            let length = x.hypot(y);
            let strength = ((length.min(1.0) - PAD_REST) / (1.0 - PAD_REST)).max(0.0);
            (strength > 0.0).then(|| (x / length * strength, y / length * strength))
        };
        let mut touches = Vec::new();
        let stick = controls.iter().find_map(|control| match control {
            Control::Joystick { center, radius, .. } => Some((center.pixels(size), radius * size.0.min(size.1) as f32)),
            _ => None,
        });
        match pushed(left).zip(stick) {
            Some(((x, y), (center, reach))) => {
                let to = (
                    (center.0 + (x * reach).round() as i32).clamp(0, size.0.max(1) as i32 - 1),
                    (center.1 + (y * reach).round() as i32).clamp(0, size.1.max(1) as i32 - 1),
                );
                // Like the keys' stick it lands on the centre, and slides a moment later.
                let (at, down) = self.pad_stick.map_or((None, Duration::ZERO), |(at, down)| (Some(at), down + since));
                let to = if at.is_none() || down < Duration::from_millis(STICK_SLIDE_MS) { center } else { to };
                if at != Some(to) {
                    touches.push(touch(PAD_STICK_FINGER, to, true));
                }
                self.pad_stick = Some((to, down));
            }
            None => touches.extend(self.pad_stick.take().map(|(at, _)| touch(PAD_STICK_FINGER, at, false))),
        }
        let look = controls.iter().find_map(|control| match control {
            Control::Aim { at, speed, .. } => Some((*at, *speed)),
            _ => None,
        });
        match pushed(right).zip(look) {
            // The two would share their fingers.
            Some(_) if self.aim.is_some() => {}
            Some(((x, y), (at, speed))) => {
                // Pushed all the way it goes as far as a mouse that is moved by this many steps a second.
                let steps = 1800.0 * since.as_secs_f32().min(0.1);
                touches.extend(self.pad_look.get_or_insert_with(|| Look::new(at, speed, size)).turn(x * steps, y * steps));
            }
            None => touches.extend(self.pad_look.take().and_then(|mut look| look.lift())),
        }
        touches
    }

    /// Moves the stick whose up key is `up` to where its held keys push it, lifting its finger when
    /// none does.
    fn push_stick(&mut self, up: &str) -> Vec<TouchStep> {
        let Some(index) = self.sticks.iter().position(|stick| stick.keys[0] == up) else { return Vec::new() };
        let pressed = |code: &String| f32::from(u8::from(matches!(self.held.get(code), Some(Holding::Stick { up: of }) if of == up)));
        let keys = &self.sticks[index].keys;
        let (dx, dy) = (pressed(&keys[3]) - pressed(&keys[1]), pressed(&keys[2]) - pressed(&keys[0]));
        let any_held = keys.iter().any(|key| self.held.contains_key(key));
        let stick = &mut self.sticks[index];
        if dx == 0.0 && dy == 0.0 {
            // No key held, or two opposite ones: the finger comes off.
            let lifted = stick.at.take().map(|at| vec![now(vec![touch(stick.finger, at, false)])]).unwrap_or_default();
            if !any_held {
                self.sticks.remove(index);
            }
            return lifted;
        }
        let length = (dx * dx + dy * dy).sqrt();
        let target = (
            (stick.center.0 + (dx / length * stick.reach).round() as i32).clamp(0, stick.limits.0),
            (stick.center.1 + (dy / length * stick.reach).round() as i32).clamp(0, stick.limits.1),
        );
        let steps = match stick.at {
            None => vec![now(vec![touch(stick.finger, stick.center, true)]), TouchStep { after_ms: STICK_SLIDE_MS, touches: vec![touch(stick.finger, target, true)] }],
            Some(_) => vec![now(vec![touch(stick.finger, target, true)])],
        };
        stick.at = Some(target);
        steps
    }

    /// Whether any finger is down.
    pub fn is_holding(&self) -> bool {
        self.held.values().any(|holding| matches!(holding, Holding::Tap { .. }))
            || self.sticks.iter().any(|stick| stick.at.is_some())
            || self.pad_stick.is_some()
            || [&self.aim, &self.pad_look].into_iter().flatten().any(|look| look.at.is_some())
    }

    /// Lifts every finger this mapper holds, gives the mouse back and forgets the keys held: the window lost the keyboard,
    /// the map changed in the middle of a press, the device stopped.
    pub fn release_all(&mut self) -> Vec<TouchPoint> {
        let mut lifted: Vec<TouchPoint> = self
            .held
            .drain()
            .filter_map(|(_, holding)| match holding {
                Holding::Tap { finger, at, down: true, .. } => Some(touch(finger, at, false)),
                Holding::Tap { .. } | Holding::Done | Holding::Stick { .. } => None,
            })
            .collect();
        lifted.extend(self.sticks.drain(..).filter_map(|stick| stick.at.map(|at| touch(stick.finger, at, false))));
        lifted.extend(self.stop_aiming());
        lifted.extend(self.pad_look.take().and_then(|mut look| look.lift()));
        lifted.extend(self.pad_stick.take().map(|(at, _)| touch(PAD_STICK_FINGER, at, false)));
        lifted.sort_by_key(|lift| lift.id);
        lifted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (721, 1281);

    fn tap(code: &str, x: f32, y: f32) -> Control {
        Control::tap(KeyBind::new(code, code), Point::new(x, y))
    }

    fn only(steps: &[TouchStep]) -> Vec<TouchPoint> {
        assert!(steps.iter().all(|step| step.after_ms == 0), "all at once: {steps:?}");
        steps.iter().flat_map(|step| step.touches.clone()).collect()
    }

    #[test]
    fn a_tap_holds_a_finger_for_as_long_as_its_key_is_held() {
        let controls = [tap("KeyJ", 0.5, 0.25)];
        let mut mapper = KeyMapper::default();
        let down = mapper.key(&controls, "KeyJ", true, SIZE).unwrap();
        assert_eq!(only(&down), [TouchPoint { id: 1, x: 360, y: 320, pressure: PRESSURE }]);
        assert_eq!(mapper.key(&controls, "KeyJ", true, SIZE), Some(Vec::new()), "auto-repeat is the map's, and sends nothing");
        let up = mapper.key(&controls, "KeyJ", false, SIZE).unwrap();
        assert_eq!(only(&up), [TouchPoint { id: 1, x: 360, y: 320, pressure: 0 }]);
        assert!(mapper.key(&controls, "KeyJ", false, SIZE).is_none(), "a second release is nobody's");
        assert!(mapper.key(&controls, "KeyQ", true, SIZE).is_none(), "an unmapped key is Android's");
    }

    #[test]
    fn a_release_lifts_the_finger_even_after_the_app_on_screen_changed() {
        let mut mapper = KeyMapper::default();
        mapper.key(&[tap("KeyJ", 0.5, 0.5)], "KeyJ", true, SIZE).unwrap();
        let up = mapper.key(&[], "KeyJ", false, SIZE).expect("still the map's release");
        assert_eq!(only(&up)[0].pressure, 0);
        assert!(!mapper.is_holding());
    }

    #[test]
    fn keys_held_together_are_separate_fingers_and_a_freed_finger_is_reused() {
        let controls = [tap("KeyJ", 0.1, 0.1), tap("KeyK", 0.9, 0.9)];
        let mut mapper = KeyMapper::default();
        let j = only(&mapper.key(&controls, "KeyJ", true, SIZE).unwrap());
        let k = only(&mapper.key(&controls, "KeyK", true, SIZE).unwrap());
        assert_eq!((j[0].id, k[0].id), (1, 2));
        mapper.key(&controls, "KeyJ", false, SIZE);
        assert_eq!(only(&mapper.key(&controls, "KeyJ", true, SIZE).unwrap())[0].id, 1);
        let lifted = mapper.release_all();
        assert_eq!(lifted.iter().map(|lift| (lift.id, lift.pressure)).collect::<Vec<_>>(), [(1, 0), (2, 0)]);
        assert!(!mapper.is_holding());
        assert!(mapper.key(&controls, "KeyJ", false, SIZE).is_none(), "a release after release_all is stray");
    }

    #[test]
    fn the_joystick_lands_at_its_centre_slides_with_the_keys_and_lifts_when_none_is_held() {
        let controls = [Control::joystick(Point::new(0.25, 0.75), StickKeys::Wasd)];
        let mut mapper = KeyMapper::default();
        let reach = (JOYSTICK_RADIUS * 721.0).round() as i32;
        let w = mapper.key(&controls, "KeyW", true, SIZE).unwrap();
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].touches[0], TouchPoint { id: 9, x: 180, y: 960, pressure: PRESSURE });
        assert_eq!(w[1].after_ms, STICK_SLIDE_MS);
        assert_eq!((w[1].touches[0].x, w[1].touches[0].y), (180, 960 - reach));
        let diagonal = only(&mapper.key(&controls, "KeyD", true, SIZE).unwrap());
        let side = (reach as f32 / 2f32.sqrt()).round() as i32;
        assert_eq!((diagonal[0].x, diagonal[0].y), (180 + side, 960 - side), "W and D: up and right");
        assert!(only(&mapper.key(&controls, "KeyW", false, SIZE).unwrap())[0].pressure > 0, "D alone still pushes");
        let lifted = only(&mapper.key(&controls, "KeyD", false, SIZE).unwrap());
        assert_eq!((lifted[0].id, lifted[0].pressure), (9, 0));
        assert!(!mapper.is_holding());
    }

    #[test]
    fn a_key_can_tap_again_and_again_until_it_is_let_go() {
        let often = tap("KeyF", 0.5, 0.5).acting(Act::Swipe(1.0, 0.0)).acting(Act::Repeat(10));
        assert_eq!((often.act(), often.acting(Act::Tap)), (Some(Act::Repeat(10)), tap("KeyF", 0.5, 0.5)));
        let mut mapper = KeyMapper::default();
        assert_eq!(only(&mapper.key(std::slice::from_ref(&often), "KeyF", true, SIZE).unwrap())[0].pressure, PRESSURE);
        let (wait, press) = mapper.repeats("KeyF").unwrap();
        assert_eq!(wait, Duration::from_millis(50));
        let pulses: Vec<i32> = (0..3).map(|_| mapper.pulse("KeyF", press).unwrap().0.pressure).collect();
        assert_eq!(pulses, [0, PRESSURE, 0]);
        assert_eq!(mapper.key(std::slice::from_ref(&often), "KeyF", false, SIZE), Some(Vec::new()), "the finger is up already");
        assert!(mapper.pulse("KeyF", press).is_none() && mapper.repeats("KeyF").is_none());
        // Pressed again before the last press has noticed its end: only the new one taps.
        mapper.key(&[often], "KeyF", true, SIZE);
        let (_, again) = mapper.repeats("KeyF").unwrap();
        assert!(mapper.pulse("KeyF", press).is_none() && mapper.pulse("KeyF", again).is_some());
    }

    #[test]
    fn a_swipe_goes_its_way_by_itself_and_another_can_follow_at_once() {
        let controls = [Control::swipe(KeyBind::new("KeyR", "R"), Point::new(0.5, 0.5), (0.0, -1.0))];
        let mut mapper = KeyMapper::default();
        let first = mapper.key(&controls, "KeyR", true, SIZE).unwrap();
        let (begin, end) = (&first[0].touches[0], &first.last().unwrap().touches[0]);
        assert_eq!((begin.x, begin.y, begin.pressure), (360, 640, PRESSURE));
        assert_eq!((end.x, end.y, end.pressure), (360, 640 - (721.0 * SWIPE_LENGTH).round() as i32, 0));
        assert!(first.windows(2).all(|pair| pair[0].after_ms <= pair[1].after_ms));
        assert_eq!(mapper.key(&controls, "KeyR", false, SIZE), Some(Vec::new()));
        assert_ne!(mapper.key(&controls, "KeyR", true, SIZE).unwrap()[0].touches[0].id, begin.id);
    }

    #[test]
    fn the_mouse_looks_around_without_ever_running_out_of_room() {
        let controls = [Control::Aim { key: KeyBind::new("Backquote", "`"), at: Point::new(0.5, 0.5), speed: 1.0 }];
        let mut mapper = KeyMapper::default();
        assert!(mapper.aim(5.0, 0.0).is_empty(), "the mouse is Windows' own until the key is pressed");
        mapper.key(&controls, "Backquote", true, SIZE).unwrap();
        mapper.key(&controls, "Backquote", false, SIZE).unwrap();
        assert!(mapper.is_aiming());
        let mut down = std::collections::HashSet::new();
        let mut travelled = 0;
        let mut last: HashMap<i32, i32> = HashMap::new();
        for _ in 0..200 {
            for touch in mapper.aim(30.0, 0.0) {
                assert!((0..721).contains(&touch.x) && (0..1281).contains(&touch.y), "{touch:?}");
                if touch.pressure == 0 {
                    assert!(down.remove(&touch.id));
                    last.remove(&touch.id);
                } else {
                    down.insert(touch.id);
                    if let Some(before) = last.insert(touch.id, touch.x) {
                        travelled += touch.x - before;
                    }
                }
            }
            assert_eq!(down.len(), 1, "one finger at a time");
        }
        assert!((travelled - 200 * 20).abs() < 200, "all of it reaches the game: {travelled}");
        let up = only(&mapper.key(&controls, "Backquote", true, SIZE).unwrap());
        assert_eq!(up[0].pressure, 0);
        assert!(!mapper.is_aiming() && !mapper.is_holding());
    }

    #[test]
    fn a_gamepads_sticks_move_and_look_without_a_place_in_the_map() {
        let controls = [Control::joystick(Point::new(0.25, 0.75), StickKeys::Wasd), Control::Aim { key: KeyBind::new("Backquote", "`"), at: Point::new(0.7, 0.4), speed: 1.0 }];
        let mut mapper = KeyMapper::default();
        let frame = Duration::from_millis(8);
        assert!(mapper.pad(&controls, (0.1, 0.0), (0.0, 0.1), frame, SIZE).is_empty(), "a stick at rest is never quite still");
        let mut push = || mapper.pad(&controls, (1.0, 0.0), (0.0, 0.0), frame, SIZE);
        let (landed, waited, slid) = (push(), push(), push());
        let reach = (JOYSTICK_RADIUS * 721.0).round() as i32;
        assert_eq!((landed[0].x, landed[0].y, waited.len()), (180, 960, 0), "a stick that floats is where the finger lands");
        assert_eq!((slid[0].x, slid[0].y), (180 + reach, 960));
        assert!(mapper.pad(&controls, (1.0, 0.0), (0.0, 0.0), frame, SIZE).is_empty(), "nothing new to say");
        let looked = mapper.pad(&controls, (1.0, 0.0), (0.0, 1.0), frame, SIZE);
        assert!(looked.last().unwrap().y > looked[0].y);
        let lifted = mapper.pad(&controls, (0.0, 0.0), (0.0, 0.0), frame, SIZE);
        assert_eq!(lifted.iter().map(|touch| touch.pressure).collect::<Vec<_>>(), [0, 0]);
        assert!(!mapper.is_holding());
        assert!(mapper.pad(&[], (1.0, 0.0), (1.0, 0.0), frame, SIZE).is_empty(), "an app without a map");
    }

    #[test]
    fn a_map_kept_in_a_file_is_read_back_and_one_from_a_later_version_as_far_as_it_goes() {
        let file = KeyMapFile { app: "com.game".into(), controls: vec![tap("KeyJ", 0.1, 0.2).acting(Act::Repeat(5)), Control::swipe(KeyBind::new("KeyR", "R"), Point::new(0.5, 0.5), (1.0, 0.0))] };
        assert_eq!(KeyMapFile::read(&serde_json::to_string(&file).unwrap()), Some(file));
        assert!(KeyMapFile::read(r#"{"app": "x", "controls": [{"type": "laser"}]}"#).is_none());
        assert!(KeyMapFile::read("not a map").is_none());
    }

    #[test]
    fn two_sticks_and_a_tap_are_three_fingers_and_opposite_keys_lift_the_stick() {
        let controls = [Control::joystick(Point::new(0.2, 0.8), StickKeys::Wasd), Control::joystick(Point::new(0.8, 0.8), StickKeys::Arrows), tap("Space", 0.5, 0.5)];
        let mut mapper = KeyMapper::default();
        let left = mapper.key(&controls, "KeyA", true, SIZE).unwrap();
        let right = mapper.key(&controls, "ArrowRight", true, SIZE).unwrap();
        let space = only(&mapper.key(&controls, "Space", true, SIZE).unwrap());
        assert_eq!((left[0].touches[0].id, right[0].touches[0].id, space[0].id), (9, 10, 1));
        let cancelled = only(&mapper.key(&controls, "KeyD", true, SIZE).unwrap());
        assert_eq!((cancelled[0].id, cancelled[0].pressure), (9, 0), "A and D cancel out");
        assert_eq!(mapper.release_all().len(), 2, "the arrows' stick and the tap; the WASD stick is already up");
    }

    #[test]
    fn controls_move_rebind_resize_and_round_trip_through_json() {
        let stick = Control::joystick(Point::new(0.5, 0.5), StickKeys::Arrows);
        assert!(stick.uses("ArrowLeft") && !stick.uses("KeyA"));
        assert!(stick.with_key(KeyBind::new("KeyY", "Y")).uses("ArrowUp"), "a stick keeps its keys");
        assert_eq!(stick.moved(Point::new(0.1, 0.2)).anchor(), Point::new(0.1, 0.2));
        let Control::Joystick { radius, .. } = stick.resized(100.0) else { panic!() };
        assert_eq!(radius, MAX_RADIUS);
        assert!(tap("KeyJ", 0.1, 0.1).with_key(KeyBind::new("KeyY", "Y")).uses("KeyY"));

        let mut maps = KeyMaps::default();
        maps.apps.insert("com.game".into(), vec![tap("KeyJ", 0.1, 0.2), stick]);
        let text = serde_json::to_string(&maps).unwrap();
        assert!(text.contains(r#""type":"joystick""#), "{text}");
        assert_eq!(serde_json::from_str::<KeyMaps>(&text).unwrap(), maps);
        assert_eq!(maps.controls(Some("com.game")).len(), 2);
        assert!(maps.controls(Some("com.other")).is_empty() && maps.controls(None).is_empty());
        assert_eq!(serde_json::from_str::<KeyMaps>("{}").unwrap(), KeyMaps::default(), "on by default");
    }

    #[test]
    fn a_control_this_version_cannot_read_is_left_out_not_the_whole_map() {
        let text = r#"{"enabled": false, "apps": {"com.game": [
            {"type": "tap", "key": {"code": "KeyJ", "label": "J"}, "at": {"x": 0.5, "y": 0.5}},
            {"type": "laser", "beam": 3},
            {"type": "tap", "key": {"code": "KeyK"}}
        ], "com.empty": [{"type": "nope"}]}}"#;
        let maps: KeyMaps = serde_json::from_str(text).unwrap();
        assert!(!maps.enabled && maps.show_on_screen);
        assert_eq!(maps.controls(Some("com.game")).len(), 1);
        assert!(!maps.apps.contains_key("com.empty"));
    }

    #[test]
    fn the_app_on_the_screen_is_read_from_android_11_and_14_alike() {
        assert_eq!(foreground_package("    mResumedActivity: ActivityRecord{e51177a u0 com.android.settings/.Settings t7}").as_deref(), Some("com.android.settings"));
        assert_eq!(foreground_package("  topResumedActivity=ActivityRecord{6c2e4a2 u0 com.roblox.client/.ActivityNativeMain t9}").as_deref(), Some("com.roblox.client"));
        assert_eq!(foreground_package(""), None);
        assert_eq!(foreground_package("mResumedActivity: null"), None);
    }

    #[test]
    fn places_convert_to_pixels_and_back() {
        assert_eq!(Point::new(0.0, 1.0).pixels(SIZE), (0, 1280));
        assert_eq!(Point::new(2.0, -1.0), Point::new(1.0, 0.0), "clamped");
        assert_eq!(Point::of_pixel(360.0, 320.0, SIZE).pixels(SIZE), (360, 320));
    }
}
