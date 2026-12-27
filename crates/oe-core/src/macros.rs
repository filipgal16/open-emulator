//! Macros: input recorded once and played back on demand.
//!
//! While recording, every input the app sends Android goes into the macro as it happens: taps and
//! drags on the screen, the key map's touches, keys typed, the device's own buttons and the wheel.
//! Places are fractions of the display and times count from the start, so a macro plays back the
//! way it was done: once, a number of times, or until it is stopped.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use oe_engine::engine::BoxFuture;
use oe_engine::grpc::TouchPoint;
use serde::{Deserialize, Serialize};

use crate::keymap::{KeyBind, Point, PRESSURE};

/// Played-back fingers are numbered from here, clear of the mouse's and the key map's.
pub const PLAYBACK_FINGERS: i32 = 20;
/// The shortest a round can be, so a macro played until stopped can never spin.
const MIN_ROUND_MS: u64 = 50;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Input {
    /// A finger on the screen, down (or moving) or lifted. `id` 0 is the mouse.
    Touch { id: i32, at: Point, down: bool },
    /// A key, by its W3C name: "Enter", "Backspace".
    Key { name: String },
    Text { text: String },
    /// One of the device's own buttons: "KEYCODE_BACK".
    Button { code: String },
    /// A wheel turn, 120 a click; positive scrolls up.
    /// `at` is where the pointer was; recordings from before 0.6 do not say.
    Wheel {
        dy: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Point>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    /// From the start of the recording.
    pub at_ms: u64,
    pub input: Input,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Macro {
    pub id: String,
    pub name: String,
    /// A key that plays it, and stops it when it is playing.
    #[serde(default)]
    pub hotkey: Option<KeyBind>,
    /// How many times one play runs it; 0 is until stopped.
    #[serde(default = "once")]
    pub repeat: u32,
    /// From the start of the recording to Stop: a repeat starts over this long after the last one.
    pub length_ms: u64,
    pub steps: Vec<Step>,
}

fn once() -> u32 {
    1
}

/// Every macro. Kept in `macros.json`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Macros {
    pub macros: Vec<Macro>,
}

/// Read leniently: a macro this version cannot read is left out rather than costing the others.
impl<'de> Deserialize<'de> for Macros {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Macros, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let macros = raw
            .get("macros")
            .and_then(serde_json::Value::as_array)
            .map(|list| list.iter().filter_map(|recorded| serde_json::from_value(recorded.clone()).ok()).collect())
            .unwrap_or_default();
        Ok(Macros { macros })
    }
}

impl Macros {
    pub fn get(&self, id: &str) -> Option<&Macro> {
        self.macros.iter().find(|recorded| recorded.id == id)
    }

    pub fn with_hotkey(&self, code: &str) -> Option<&Macro> {
        self.macros.iter().find(|recorded| recorded.hotkey.as_ref().is_some_and(|key| key.code == code))
    }

    /// "Macro 3": the first one not taken.
    pub fn next_name(&self) -> String {
        (1..).map(|n| format!("Macro {n}")).find(|name| !self.macros.iter().any(|recorded| &recorded.name == name)).unwrap_or_default()
    }
}

/// Only F1 to F12 play macros: letters and digits stay free for typing and for key maps.
pub fn is_hotkey(code: &str) -> bool {
    code.strip_prefix('F').and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| (1..=12).contains(&n))
}

/// Input being recorded.
pub struct Recorder {
    started: tokio::time::Instant,
    steps: Vec<Step>,
    /// Fingers down now, so Stop can record them lifting.
    down: HashMap<i32, Point>,
}

impl Recorder {
    pub fn start() -> Recorder {
        Recorder { started: tokio::time::Instant::now(), steps: Vec::new(), down: HashMap::new() }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub fn record(&mut self, input: Input) {
        if let Input::Touch { id, at, down } = &input {
            if *down {
                self.down.insert(*id, *at);
            } else {
                self.down.remove(id);
            }
        }
        let at_ms = self.elapsed_ms();
        self.steps.push(Step { at_ms, input });
    }

    pub fn len(&self) -> usize {
        self.steps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The recording as a macro, ending now, with any finger still down lifted at the end. `None`
    /// when nothing was recorded.
    pub fn finish(mut self, id: String, name: String) -> Option<Macro> {
        if self.steps.is_empty() {
            return None;
        }
        let mut still_down: Vec<(i32, Point)> = self.down.drain().collect();
        still_down.sort_by_key(|(id, _)| *id);
        for (finger, at) in still_down {
            self.record(Input::Touch { id: finger, at, down: false });
        }
        let length_ms = self.elapsed_ms().max(MIN_ROUND_MS);
        Some(Macro { id, name, hotkey: None, repeat: 1, length_ms, steps: self.steps })
    }
}

/// A turn of the mouse wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    /// 120 a click; positive scrolls up.
    pub dy: i32,
    /// Where the pointer is, in pixels of a picture of this size.
    pub at: (i32, i32),
    pub size: (u32, u32),
}

/// Where played-back input goes: Android.
pub trait Injector: Send + Sync {
    fn touch(&self, touches: Vec<TouchPoint>) -> BoxFuture<'_, bool>;
    fn key(&self, name: String) -> BoxFuture<'_, bool>;
    fn text(&self, text: String) -> BoxFuture<'_, bool>;
    fn button(&self, code: String) -> BoxFuture<'_, bool>;
    fn wheel(&self, turn: Turn) -> BoxFuture<'_, bool>;
}

/// The fingers a playback has down, so a stop can lift them.
#[derive(Default)]
pub struct Held(Mutex<HashMap<i32, (i32, i32)>>);

impl Held {
    fn set(&self, finger: i32, at: (i32, i32), down: bool) {
        let mut fingers = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if down {
            fingers.insert(finger, at);
        } else {
            fingers.remove(&finger);
        }
    }

    /// Every finger still down, lifted.
    pub fn lift_all(&self) -> Vec<TouchPoint> {
        let mut lifted: Vec<TouchPoint> = self.0.lock().unwrap_or_else(|p| p.into_inner()).drain().map(|(id, (x, y))| TouchPoint { id, x, y, pressure: 0 }).collect();
        lifted.sort_by_key(|lift| lift.id);
        lifted
    }
}

/// Plays `recorded` on a display that is of `size` at each step, for it may be turned meanwhile:
/// each step at its time, `repeat` times, or until the future is dropped when `repeat` is 0. The
/// fingers it holds are in `held` while they are down.
pub async fn play(recorded: &Macro, size: impl Fn() -> (u32, u32), injector: &dyn Injector, held: &Held) {
    let rounds = if recorded.repeat == 0 { u64::MAX } else { u64::from(recorded.repeat) };
    let last = recorded.steps.last().map_or(0, |step| step.at_ms);
    let round = Duration::from_millis(recorded.length_ms.max(last).max(MIN_ROUND_MS));
    for _ in 0..rounds {
        // Each step is placed against the round's start, not the step before it, so delays in
        // sending never add up over a long macro.
        let start = tokio::time::Instant::now();
        for step in &recorded.steps {
            tokio::time::sleep_until(start + Duration::from_millis(step.at_ms)).await;
            match &step.input {
                Input::Touch { id, at, down } => {
                    let (finger, place) = (PLAYBACK_FINGERS + id, at.pixels(size()));
                    held.set(finger, place, *down);
                    injector.touch(vec![TouchPoint { id: finger, x: place.0, y: place.1, pressure: if *down { PRESSURE } else { 0 } }]).await;
                }
                Input::Key { name } => {
                    injector.key(name.clone()).await;
                }
                Input::Text { text } => {
                    injector.text(text.clone()).await;
                }
                Input::Button { code } => {
                    injector.button(code.clone()).await;
                }
                Input::Wheel { dy, at } => {
                    let size = size();
                    let at = at.unwrap_or(Point::new(0.5, 0.5)).pixels(size);
                    injector.wheel(Turn { dy: *dy, at, size }).await;
                }
            }
        }
        tokio::time::sleep_until(start + round).await;
        // A finger still down at the end (the recording stopped mid-press) comes off between rounds.
        let lifted = held.lift_all();
        if !lifted.is_empty() {
            injector.touch(lifted).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Writes down what it is asked to send, and when.
    struct Log {
        start: tokio::time::Instant,
        sent: Mutex<Vec<(u64, String)>>,
    }

    impl Log {
        fn new() -> Arc<Log> {
            Arc::new(Log { start: tokio::time::Instant::now(), sent: Mutex::new(Vec::new()) })
        }

        fn push(&self, what: String) -> BoxFuture<'_, bool> {
            let at = self.start.elapsed().as_millis() as u64;
            self.sent.lock().unwrap().push((at, what));
            Box::pin(async { true })
        }

        fn sent(&self) -> Vec<(u64, String)> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl Injector for Log {
        fn touch(&self, touches: Vec<TouchPoint>) -> BoxFuture<'_, bool> {
            let what = touches.iter().map(|t| format!("{}@{},{}:{}", t.id, t.x, t.y, if t.pressure > 0 { "down" } else { "up" })).collect::<Vec<_>>().join(" ");
            self.push(what)
        }
        fn key(&self, name: String) -> BoxFuture<'_, bool> {
            self.push(format!("key {name}"))
        }
        fn text(&self, text: String) -> BoxFuture<'_, bool> {
            self.push(format!("text {text}"))
        }
        fn button(&self, code: String) -> BoxFuture<'_, bool> {
            self.push(format!("button {code}"))
        }
        fn wheel(&self, turn: Turn) -> BoxFuture<'_, bool> {
            self.push(format!("wheel {}@{},{}", turn.dy, turn.at.0, turn.at.1))
        }
    }

    const SIZE: (u32, u32) = (101, 201);

    fn tap_then_back(repeat: u32) -> Macro {
        Macro {
            id: "m1".into(),
            name: "Macro 1".into(),
            hotkey: None,
            repeat,
            length_ms: 400,
            steps: vec![
                Step { at_ms: 0, input: Input::Touch { id: 0, at: Point::new(0.5, 0.5), down: true } },
                Step { at_ms: 100, input: Input::Touch { id: 0, at: Point::new(0.5, 0.5), down: false } },
                Step { at_ms: 250, input: Input::Button { code: "KEYCODE_BACK".into() } },
            ],
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_recording_keeps_each_input_and_when_it_came() {
        let mut recorder = Recorder::start();
        recorder.record(Input::Text { text: "hi".into() });
        tokio::time::advance(Duration::from_millis(120)).await;
        recorder.record(Input::Wheel { dy: -120, at: None });
        tokio::time::advance(Duration::from_millis(80)).await;
        recorder.record(Input::Touch { id: 0, at: Point::new(0.5, 0.5), down: true });
        let recorded = recorder.finish("m".into(), "Macro 1".into()).unwrap();
        assert_eq!(recorded.steps.iter().map(|step| step.at_ms).collect::<Vec<_>>(), [0, 120, 200, 200]);
        assert_eq!(recorded.steps.last().unwrap().input, Input::Touch { id: 0, at: Point::new(0.5, 0.5), down: false }, "a finger still down at Stop is lifted");
        assert_eq!(recorded.length_ms, 200);
        assert!(Recorder::start().finish("m".into(), "n".into()).is_none(), "nothing recorded, nothing kept");
        assert!(is_hotkey("F1") && is_hotkey("F12") && !is_hotkey("F13") && !is_hotkey("KeyF") && !is_hotkey("F"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_macro_follows_a_display_that_is_turned_while_it_plays() {
        let log = Log::new();
        let turned = std::cell::Cell::new(false);
        // Turned after the first look at it, which is the finger's landing.
        let size = || if turned.replace(true) { (201, 101) } else { SIZE };
        play(&tap_then_back(1), size, log.as_ref(), &Held::default()).await;
        assert_eq!(log.sent()[..2], [(0, "20@50,100:down".to_owned()), (100, "20@100,50:up".to_owned())]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_macro_plays_with_its_timing_and_repeats_after_its_length() {
        let log = Log::new();
        let held = Held::default();
        play(&tap_then_back(2), || SIZE, log.as_ref(), &held).await;
        assert_eq!(
            log.sent(),
            [
                (0, "20@50,100:down".to_owned()),
                (100, "20@50,100:up".to_owned()),
                (250, "button KEYCODE_BACK".to_owned()),
                (400, "20@50,100:down".to_owned()),
                (500, "20@50,100:up".to_owned()),
                (650, "button KEYCODE_BACK".to_owned()),
            ]
        );
        assert!(held.lift_all().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_a_macro_that_plays_until_stopped_leaves_its_finger_to_be_lifted() {
        let log = Log::new();
        let held = Arc::new(Held::default());
        let recorded = tap_then_back(0);
        let (task_log, task_held) = (log.clone(), held.clone());
        let task = tokio::spawn(async move { play(&recorded, || SIZE, task_log.as_ref(), &task_held).await });
        tokio::time::sleep(Duration::from_millis(1250)).await;
        task.abort();
        let _ = task.await;
        assert_eq!(log.sent().len(), 10, "rounds at 0, 400, 800 and 1200 ms: {:?}", log.sent());
        let lifted = held.lift_all();
        assert_eq!(lifted, [TouchPoint { id: 20, x: 50, y: 100, pressure: 0 }], "the finger it put down at 1200 ms");
    }

    #[test]
    fn macros_round_trip_through_json_and_are_found_by_hotkey_and_named_in_turn() {
        let mut first = tap_then_back(3);
        first.hotkey = Some(KeyBind::new("KeyM", "M"));
        let macros = Macros { macros: vec![first] };
        let text = serde_json::to_string(&macros).unwrap();
        assert!(text.contains(r#""kind":"touch""#), "{text}");
        assert_eq!(serde_json::from_str::<Macros>(&text).unwrap(), macros);
        assert_eq!(macros.with_hotkey("KeyM").map(|m| m.id.as_str()), Some("m1"));
        assert!(macros.with_hotkey("KeyN").is_none());
        assert_eq!(macros.next_name(), "Macro 2");
        assert_eq!(macros.get("m1").map(|m| m.repeat), Some(3));
    }
}
