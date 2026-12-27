//! Every input the app sends Android goes through one queue, in order, over a gRPC connection of its
//! own.
//!
//! In order, because each input used to be its own task, and a finger's release that overtook its
//! press left the finger down for good. Its own connection, because the screen's stream comes and
//! goes with the Device tab, and a macro playing, or a key held through a tab switch, must not. One
//! place, so a recording sees everything that is sent, and a stop can lift every finger still down.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use oe_engine::engine::BoxFuture;
use oe_engine::grpc::TouchPoint;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;

use crate::keymap::{Point, MOVING_FINGERS};
use crate::macros::{Injector, Input, Macro, Recorder, Turn};

/// Fingers held down are sent again this often: the emulator lifts one nobody updated for 120 s.
const KEEP_ALIVE: Duration = Duration::from_secs(60);
/// The shortest a finger stays down. A key tapped quickly, or a press and release the window hands
/// over together, would otherwise lift the instant it landed, and a game that looks at the screen
/// once a frame would never see it.
pub const MIN_PRESS: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Fingers down, moved or lifted (pressure 0).
    Touch(Vec<TouchPoint>),
    /// A key by its W3C name: "Enter", "Backspace".
    Key(String),
    Text(String),
    /// One of the device's buttons: "KEYCODE_BACK".
    Button(String),
    /// A wheel turn, 120 a click, with the pointer here; positive scrolls up.
    Wheel(i32, (i32, i32)),
    /// Lifts every finger whose id is in the range, wherever it was last sent.
    Lift(i32, i32),
    /// Waits, inside the queue, so what comes after waits with it.
    Pause(Duration),
    /// Opens the connection now, so the first real input does not wait for it.
    Connect,
}

struct Command {
    action: Action,
    /// False for played-back input, which a recording must not take in again.
    record: bool,
    done: Option<oneshot::Sender<()>>,
}

/// Opens a connection to the running guest; `None` when there is none to open.
pub type Connect = Arc<dyn Fn() -> BoxFuture<'static, Option<Arc<dyn Injector>>> + Send + Sync>;

#[derive(Default)]
struct Shared {
    recorder: Option<Recorder>,
    size: Option<(u32, u32)>,
    /// Every finger down now, as it was last sent.
    held: HashMap<i32, TouchPoint>,
    connected: bool,
}

#[derive(Clone)]
pub struct InputPump {
    commands: UnboundedSender<Command>,
    shared: Arc<Mutex<Shared>>,
    /// Bumped for each new guest: the connection to the last one is not reused.
    generation: Arc<AtomicU64>,
}

impl InputPump {
    /// Starts the queue. Call inside a Tokio runtime.
    pub fn start(connect: Connect) -> InputPump {
        let (commands, queue) = unbounded_channel();
        let pump = InputPump { commands, shared: Arc::default(), generation: Arc::default() };
        tokio::spawn(run(queue, connect, pump.shared.clone(), pump.generation.clone()));
        pump
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn queue(&self, action: Action, record: bool, done: Option<oneshot::Sender<()>>) {
        let _ = self.commands.send(Command { action, record, done });
    }

    /// Input from the user, recorded when a recording is on.
    pub fn send(&self, action: Action) {
        self.queue(action, true, None);
    }

    /// Played-back input: sent the same way, never recorded.
    pub fn replay(&self, action: Action) {
        self.queue(action, false, None);
    }

    /// Resolves once everything queued before it has gone out.
    pub async fn flush(&self) {
        let (done, sent) = oneshot::channel();
        self.queue(Action::Pause(Duration::ZERO), false, Some(done));
        let _ = sent.await;
    }

    /// The display's size in pixels, for placing recorded touches as fractions of it.
    pub fn set_size(&self, size: (u32, u32)) {
        self.shared().size = Some(size);
    }

    pub fn size(&self) -> Option<(u32, u32)> {
        self.shared().size
    }

    /// Whether input reached a guest over gRPC the last time any was sent.
    pub fn is_connected(&self) -> bool {
        self.shared().connected
    }

    /// A different guest: the connection is opened afresh, and no finger is down on the new one.
    pub fn reset(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let mut shared = self.shared();
        shared.held.clear();
        shared.connected = false;
    }

    pub fn is_recording(&self) -> bool {
        self.shared().recorder.is_some()
    }

    /// False when a recording is already on.
    pub fn start_recording(&self) -> bool {
        let mut shared = self.shared();
        if shared.recorder.is_some() {
            return false;
        }
        shared.recorder = Some(Recorder::start());
        true
    }

    /// The recording so far, as a macro; `None` when nothing was recorded or none was on.
    pub fn stop_recording(&self, id: String, name: String) -> Option<Macro> {
        self.shared().recorder.take()?.finish(id, name)
    }
}

/// Played-back input goes through the same queue, unrecorded.
impl Injector for InputPump {
    fn touch(&self, touches: Vec<TouchPoint>) -> BoxFuture<'_, bool> {
        self.replay(Action::Touch(touches));
        Box::pin(async { true })
    }
    fn key(&self, name: String) -> BoxFuture<'_, bool> {
        self.replay(Action::Key(name));
        Box::pin(async { true })
    }
    fn text(&self, text: String) -> BoxFuture<'_, bool> {
        self.replay(Action::Text(text));
        Box::pin(async { true })
    }
    fn button(&self, code: String) -> BoxFuture<'_, bool> {
        self.replay(Action::Button(code));
        Box::pin(async { true })
    }
    fn wheel(&self, turn: Turn) -> BoxFuture<'_, bool> {
        self.replay(Action::Wheel(turn.dy, turn.at));
        Box::pin(async { true })
    }
}

async fn run(mut queue: UnboundedReceiver<Command>, connect: Connect, shared: Arc<Mutex<Shared>>, generation: Arc<AtomicU64>) {
    let lock = |shared: &Mutex<Shared>| -> Vec<TouchPoint> { shared.lock().unwrap_or_else(|p| p.into_inner()).held.values().copied().collect() };
    let mut sink: Option<(u64, Arc<dyn Injector>)> = None;
    // When each finger down now landed.
    let mut landed: HashMap<i32, tokio::time::Instant> = HashMap::new();
    let mut keep_alive = tokio::time::interval(KEEP_ALIVE);
    keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keep_alive.tick().await;
    loop {
        let command = tokio::select! {
            command = queue.recv() => match command {
                Some(command) => command,
                None => return,
            },
            _ = keep_alive.tick() => {
                let mut held = lock(&shared);
                if held.is_empty() {
                    continue;
                }
                held.sort_by_key(|touch| touch.id);
                Command { action: Action::Touch(held), record: false, done: None }
            }
        };
        execute(&command, &connect, &shared, &generation, &mut sink, &mut landed).await;
        if let Some(done) = command.done {
            let _ = done.send(());
        }
    }
}

async fn execute(
    command: &Command,
    connect: &Connect,
    shared: &Mutex<Shared>,
    generation: &AtomicU64,
    sink: &mut Option<(u64, Arc<dyn Injector>)>,
    landed: &mut HashMap<i32, tokio::time::Instant>,
) {
    let state = || shared.lock().unwrap_or_else(|p| p.into_inner());
    if sink.as_ref().is_some_and(|(of, _)| *of != generation.load(Ordering::SeqCst)) {
        // A new guest: none of the last one's fingers are on it.
        landed.clear();
    }
    let send = match &command.action {
        Action::Pause(wait) => {
            if !wait.is_zero() {
                tokio::time::sleep(*wait).await;
            }
            return;
        }
        Action::Lift(low, high) => {
            let mut lifted: Vec<TouchPoint> =
                state().held.values().filter(|touch| (*low..=*high).contains(&touch.id)).map(|touch| TouchPoint { pressure: 0, ..*touch }).collect();
            if lifted.is_empty() {
                return;
            }
            lifted.sort_by_key(|touch| touch.id);
            Action::Touch(lifted)
        }
        other => other.clone(),
    };
    if let Action::Touch(touches) = &send {
        // A finger that only just landed stays down a moment longer before it lifts.
        let taps = touches.iter().filter(|touch| touch.pressure == 0 && !MOVING_FINGERS.contains(&touch.id));
        let lift_at = taps.filter_map(|touch| landed.get(&touch.id)).map(|since| *since + MIN_PRESS).max();
        if let Some(at) = lift_at {
            tokio::time::sleep_until(at).await;
        }
    }
    // Sent once, and once more over a fresh connection if that failed: the emulator may have been
    // restarted under the old one.
    let mut sent = false;
    for attempt in 0..2 {
        let current = generation.load(Ordering::SeqCst);
        if attempt > 0 || sink.as_ref().is_none_or(|(of, _)| *of != current) {
            *sink = connect().await.map(|injector| (current, injector));
            state().connected = sink.is_some();
        }
        let Some((_, injector)) = sink.as_ref() else { return };
        sent = match &send {
            Action::Touch(touches) => injector.touch(touches.clone()).await,
            Action::Key(name) => injector.key(name.clone()).await,
            Action::Text(text) => injector.text(text.clone()).await,
            Action::Button(code) => injector.button(code.clone()).await,
            Action::Wheel(dy, at) => {
                let size = state().size.unwrap_or_default();
                injector.wheel(Turn { dy: *dy, at: *at, size }).await
            }
            Action::Connect => true,
            Action::Lift(..) | Action::Pause(_) => unreachable!("turned into touches or returned above"),
        };
        if sent {
            break;
        }
    }
    let mut shared = state();
    shared.connected = sent;
    if !sent {
        return;
    }
    if let Action::Touch(touches) = &send {
        let now = tokio::time::Instant::now();
        for touch in touches {
            if touch.pressure > 0 {
                shared.held.insert(touch.id, *touch);
                landed.entry(touch.id).or_insert(now);
            } else {
                shared.held.remove(&touch.id);
                landed.remove(&touch.id);
            }
        }
    }
    if !command.record {
        return;
    }
    let size = shared.size;
    let Some(recorder) = shared.recorder.as_mut() else { return };
    match send {
        Action::Touch(touches) => {
            let Some(size) = size else { return };
            for touch in touches {
                recorder.record(Input::Touch { id: touch.id, at: Point::of_pixel(touch.x as f32, touch.y as f32, size), down: touch.pressure > 0 });
            }
        }
        Action::Key(name) => recorder.record(Input::Key { name }),
        Action::Text(text) => recorder.record(Input::Text { text }),
        Action::Button(code) => recorder.record(Input::Button { code }),
        Action::Wheel(dy, at) => recorder.record(Input::Wheel { dy, at: size.map(|size| Point::of_pixel(at.0 as f32, at.1 as f32, size)) }),
        Action::Connect | Action::Lift(..) | Action::Pause(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// A guest that writes down what reaches it, and can refuse.
    #[derive(Default)]
    struct Guest {
        got: Mutex<Vec<String>>,
        refuse: std::sync::atomic::AtomicBool,
    }

    impl Guest {
        fn note(&self, what: String) -> BoxFuture<'_, bool> {
            let ok = !self.refuse.load(Ordering::SeqCst);
            if ok {
                self.got.lock().unwrap().push(what);
            }
            Box::pin(async move { ok })
        }
        fn got(&self) -> Vec<String> {
            self.got.lock().unwrap().clone()
        }
    }

    impl Injector for Guest {
        fn touch(&self, touches: Vec<TouchPoint>) -> BoxFuture<'_, bool> {
            self.note(touches.iter().map(|t| format!("{}@{},{}{}", t.id, t.x, t.y, if t.pressure > 0 { "" } else { " up" })).collect::<Vec<_>>().join(" "))
        }
        fn key(&self, name: String) -> BoxFuture<'_, bool> {
            self.note(format!("key {name}"))
        }
        fn text(&self, text: String) -> BoxFuture<'_, bool> {
            self.note(format!("text {text}"))
        }
        fn button(&self, code: String) -> BoxFuture<'_, bool> {
            self.note(format!("button {code}"))
        }
        fn wheel(&self, turn: Turn) -> BoxFuture<'_, bool> {
            self.note(format!("wheel {}", turn.dy))
        }
    }

    fn pump_to(guest: &Arc<Guest>) -> (InputPump, Arc<AtomicUsize>) {
        let connections = Arc::new(AtomicUsize::new(0));
        let (guest, count) = (guest.clone(), connections.clone());
        let connect: Connect = Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let injector: Arc<dyn Injector> = guest.clone();
            Box::pin(async move { Some(injector) })
        });
        (InputPump::start(connect), connections)
    }

    fn finger(id: i32, x: i32, down: bool) -> TouchPoint {
        TouchPoint { id, x, y: 10, pressure: if down { 512 } else { 0 } }
    }

    #[tokio::test]
    async fn input_goes_out_in_the_order_it_was_sent_over_one_connection() {
        let guest = Arc::new(Guest::default());
        let (pump, connections) = pump_to(&guest);
        pump.send(Action::Touch(vec![finger(0, 5, true)]));
        pump.send(Action::Pause(Duration::from_millis(30)));
        pump.send(Action::Touch(vec![finger(0, 5, false)]));
        pump.send(Action::Key("Enter".into()));
        pump.flush().await;
        assert_eq!(guest.got(), ["0@5,10", "0@5,10 up", "key Enter"]);
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert!(pump.is_connected());
    }

    #[tokio::test]
    async fn a_lift_lifts_the_fingers_still_down_in_its_range_where_they_were() {
        let guest = Arc::new(Guest::default());
        let (pump, _) = pump_to(&guest);
        pump.send(Action::Touch(vec![finger(1, 1, true), finger(9, 9, true), finger(21, 21, true)]));
        pump.send(Action::Touch(vec![finger(21, 22, true)]));
        pump.replay(Action::Lift(20, 99));
        pump.replay(Action::Lift(20, 99));
        pump.flush().await;
        assert_eq!(guest.got()[2], "21@22,10 up", "where it was last sent");
        assert_eq!(guest.got().len(), 3, "a second lift has nothing left to lift");
    }

    #[tokio::test]
    async fn a_new_guest_gets_a_new_connection_and_a_refusal_is_retried_once_on_a_fresh_one() {
        let guest = Arc::new(Guest::default());
        let (pump, connections) = pump_to(&guest);
        pump.send(Action::Wheel(-120, (1, 1)));
        pump.flush().await;
        pump.reset();
        pump.send(Action::Wheel(120, (1, 1)));
        pump.flush().await;
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        guest.refuse.store(true, Ordering::SeqCst);
        pump.send(Action::Text("x".into()));
        pump.flush().await;
        assert_eq!(connections.load(Ordering::SeqCst), 3, "tried again over a fresh connection");
        assert!(!pump.is_connected());
    }

    #[tokio::test]
    async fn a_recording_takes_in_what_the_user_sends_and_not_what_is_played_back() {
        let guest = Arc::new(Guest::default());
        let (pump, _) = pump_to(&guest);
        pump.set_size((101, 201));
        assert!(pump.start_recording());
        assert!(!pump.start_recording(), "one at a time");
        pump.send(Action::Touch(vec![finger(0, 50, true)]));
        pump.replay(Action::Button("KEYCODE_HOME".into()));
        pump.send(Action::Button("KEYCODE_BACK".into()));
        pump.flush().await;
        let recorded = pump.stop_recording("m".into(), "Macro 1".into()).unwrap();
        let inputs: Vec<Input> = recorded.steps.into_iter().map(|step| step.input).collect();
        assert_eq!(
            inputs,
            [
                Input::Touch { id: 0, at: Point::new(0.5, 0.05), down: true },
                Input::Button { code: "KEYCODE_BACK".into() },
                Input::Touch { id: 0, at: Point::new(0.5, 0.05), down: false },
            ],
            "the replayed Home is not in it, and the finger still down is lifted at the end"
        );
        assert!(!pump.is_recording());
    }

    #[tokio::test(start_paused = true)]
    async fn a_finger_lifted_the_moment_it_landed_stays_down_long_enough_to_be_seen() {
        let guest = Arc::new(Guest::default());
        let (pump, _) = pump_to(&guest);
        let start = tokio::time::Instant::now();
        pump.send(Action::Touch(vec![finger(1, 5, true)]));
        pump.send(Action::Touch(vec![finger(1, 6, true)]));
        pump.send(Action::Touch(vec![finger(1, 6, false)]));
        pump.flush().await;
        assert!(start.elapsed() >= MIN_PRESS, "the lift waited, counted from when the finger landed, not from its move");
        pump.send(Action::Touch(vec![finger(2, 5, true)]));
        pump.flush().await;
        tokio::time::sleep(MIN_PRESS * 2).await;
        let held_long = tokio::time::Instant::now();
        pump.send(Action::Touch(vec![finger(2, 5, false)]));
        pump.flush().await;
        assert!(held_long.elapsed() < MIN_PRESS, "a finger down long enough lifts at once");
        assert_eq!(guest.got(), ["1@5,10", "1@6,10", "1@6,10 up", "2@5,10", "2@5,10 up"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_finger_held_for_minutes_is_sent_again_before_the_emulator_lets_it_go() {
        let guest = Arc::new(Guest::default());
        let (pump, _) = pump_to(&guest);
        pump.send(Action::Touch(vec![finger(3, 7, true)]));
        pump.flush().await;
        tokio::time::sleep(Duration::from_secs(130)).await;
        assert_eq!(guest.got(), ["3@7,10", "3@7,10", "3@7,10"], "at 0, 60 and 120 s");
    }
}
