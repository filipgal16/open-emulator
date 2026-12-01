//! Keys on this PC mapped to touches on Android's screen: a game's on-screen buttons played from a
//! keyboard, the way LDPlayer and BlueStacks do it.
//!
//! A map is a list of controls for one app, by package name, so every game keeps its own. Places are
//! fractions of the display, so a map survives a device with another panel size. [`KeyMapper`] turns
//! key presses and releases into touches, several fingers at once.

use std::collections::{BTreeMap, HashMap};

use oe_engine::grpc::TouchPoint;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Fingers 1 to 8 hold taps; joysticks take 9 and 10. The emulator tracks up to ten touches and maps
/// each identifier to a free slot of its own; the mouse and played-back macros use ids of their own.
const TAP_FINGERS: std::ops::RangeInclusive<i32> = 1..=8;
const STICK_FINGERS: [i32; 2] = [9, 10];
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Control {
    /// A finger on `at` for as long as the key is held: a tap, or a hold.
    Tap { key: KeyBind, at: Point },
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

    pub fn keys(&self) -> Vec<&KeyBind> {
        match self {
            Control::Tap { key, .. } => vec![key],
            Control::Joystick { up, left, down, right, .. } => vec![up, left, down, right],
        }
    }

    pub fn uses(&self, code: &str) -> bool {
        self.keys().iter().any(|key| key.code == code)
    }

    /// Where the control is drawn, and where it is picked up to be moved.
    pub fn anchor(&self) -> Point {
        match self {
            Control::Tap { at, .. } => *at,
            Control::Joystick { center, .. } => *center,
        }
    }

    pub fn moved(&self, to: Point) -> Control {
        let mut moved = self.clone();
        match &mut moved {
            Control::Tap { at, .. } => *at = to,
            Control::Joystick { center, .. } => *center = to,
        }
        moved
    }

    /// The control on another key. A joystick keeps its four.
    pub fn with_key(&self, key: KeyBind) -> Control {
        let mut changed = self.clone();
        if let Control::Tap { key: old, .. } = &mut changed {
            *old = key;
        }
        changed
    }

    /// A joystick made bigger or smaller; a tap as it is.
    pub fn resized(&self, factor: f32) -> Control {
        let mut changed = self.clone();
        if let Control::Joystick { radius, .. } = &mut changed {
            *radius = (*radius * factor).clamp(MIN_RADIUS, MAX_RADIUS);
        }
        changed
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
    Tap { finger: i32, at: (i32, i32) },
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

/// Turns keys into touches, keeping track of which fingers are down.
#[derive(Default)]
pub struct KeyMapper {
    held: HashMap<String, Holding>,
    sticks: Vec<Stick>,
}

impl KeyMapper {
    /// The touches a key going down or up makes, or `None` when the key is not the map's, so it is
    /// Android's to type. A release always undoes what its press did, even when the app on the screen
    /// or its map changed in between; a repeat of a held key is the map's and sends nothing.
    pub fn key(&mut self, controls: &[Control], code: &str, down: bool, size: (u32, u32)) -> Option<Vec<TouchStep>> {
        if !down {
            return Some(match self.held.remove(code)? {
                Holding::Tap { finger, at } => vec![now(vec![touch(finger, at, false)])],
                Holding::Stick { up } => self.push_stick(&up),
            });
        }
        if self.held.contains_key(code) {
            return Some(Vec::new());
        }
        match controls.iter().find(|control| control.uses(code))? {
            Control::Tap { at, .. } => {
                // Eight taps held at once is the most there are fingers for; a ninth does nothing.
                let Some(finger) = TAP_FINGERS.clone().find(|finger| !self.held.values().any(|holding| matches!(holding, Holding::Tap { finger: used, .. } if used == finger))) else {
                    return Some(Vec::new());
                };
                let at = at.pixels(size);
                self.held.insert(code.to_owned(), Holding::Tap { finger, at });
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
        self.held.values().any(|holding| matches!(holding, Holding::Tap { .. })) || self.sticks.iter().any(|stick| stick.at.is_some())
    }

    /// Lifts every finger this mapper holds and forgets the keys held: the window lost the keyboard,
    /// the map changed in the middle of a press, the device stopped.
    pub fn release_all(&mut self) -> Vec<TouchPoint> {
        let mut lifted: Vec<TouchPoint> = self
            .held
            .drain()
            .filter_map(|(_, holding)| match holding {
                Holding::Tap { finger, at } => Some(touch(finger, at, false)),
                Holding::Stick { .. } => None,
            })
            .collect();
        lifted.extend(self.sticks.drain(..).filter_map(|stick| stick.at.map(|at| touch(stick.finger, at, false))));
        lifted.sort_by_key(|lift| lift.id);
        lifted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (721, 1281);

    fn tap(code: &str, x: f32, y: f32) -> Control {
        Control::Tap { key: KeyBind::new(code, code), at: Point::new(x, y) }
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
