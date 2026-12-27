//! The picture and the input of Android on our own machine: see [`oe_engine::sdk::open_vmm`].

use std::sync::Arc;
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::engine::BoxFuture;
use oe_engine::grpc::TouchPoint;
use oe_engine::sdk::open_vmm::{typed, Line};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;

use crate::core::grpc_key_name;
use crate::display::GuestDisplay;
use crate::keymap::PRESSURE;
use crate::macros::{Injector, Turn};

#[cfg(windows)]
pub use picture::{draw_with, leave_the_card, watch};

#[cfg(windows)]
mod picture {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use bytes::{Bytes, BytesMut};
    use oe_engine::grpc::Frame;
    use oe_win::pictures::{Pixels, Viewer};

    /// How long to wait for a picture before looking whether anybody still makes them, or wants them.
    const PATIENCE: Duration = Duration::from_millis(250);
    /// There can be one viewer at a time, and the last one may not have noticed yet that it is to stop.
    static SEAT: Mutex<()> = Mutex::new(());
    /// The graphics card that our window is drawn with, by Windows' number for it (its LUID), or 0.
    static CARD: AtomicU64 = AtomicU64::new(0);
    /// Whether the pictures of this machine could not be shown from there all the same.
    static HAS_FAILED: AtomicBool = AtomicBool::new(false);

    /// Says which graphics card our window is drawn with. If the machine draws with the same one, its pictures can stay
    /// there. 0 if they cannot be shown from there.
    pub fn draw_with(card: u64) {
        CARD.store(card, Ordering::Release);
    }

    /// Says that a picture on the card could not be shown. For as long as this machine is watched, they come through
    /// memory again. Another one may have better luck.
    pub fn leave_the_card() {
        HAS_FAILED.store(true, Ordering::Release);
    }

    /// Shows the pictures of the machine with this name until it ends, or until `stop`. False if there are none
    /// to be had. It keeps its thread busy all that time.
    pub fn watch(name: &str, stop: &AtomicBool, opened: impl FnOnce(), show: impl Fn(Frame)) -> bool {
        let _seat = SEAT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Ok(mut viewer) = Viewer::open(name) else { return false };
        HAS_FAILED.store(false, Ordering::Release);
        opened();
        let mut copies = Copies::default();
        while !stop.load(Ordering::Acquire) {
            let card = if HAS_FAILED.load(Ordering::Acquire) { 0 } else { CARD.load(Ordering::Acquire) };
            viewer.want_card(card != 0 && card == viewer.card());
            if let Some(picture) = viewer.next(PATIENCE) {
                let (width, height, seq) = (picture.width, picture.height, picture.number);
                match picture.pixels {
                    Pixels::Memory(pixels) => show(Frame::new(width, height, copies.of(pixels), seq)),
                    Pixels::Card(texture) if texture.card == card => show(Frame::on_card(texture, seq)),
                    // The viewer before this one wanted it there.
                    Pixels::Card(texture) => {
                        if let Ok(pixels) = texture.read() {
                            show(Frame::new(width, height, pixels.into(), seq));
                        }
                    }
                }
            } else if !viewer.has_maker() {
                // Whoever looks at the memory keeps it, and its name, from the next machine.
                break;
            }
        }
        true
    }

    /// Copies of pictures. One has many megabytes, so the memory of those that nobody needs any more is used
    /// again.
    #[derive(Default)]
    struct Copies(Vec<Bytes>);

    /// One being drawn, the newest, one waiting, and one to write to.
    const COPIES_MOST: usize = 4;

    impl Copies {
        fn of(&mut self, pixels: &[u8]) -> Bytes {
            let free = self.0.iter().position(Bytes::is_unique).map(|index| self.0.swap_remove(index));
            let mut copy = free.and_then(|copy| copy.try_into_mut().ok()).unwrap_or_else(|| BytesMut::with_capacity(pixels.len()));
            copy.clear();
            copy.extend_from_slice(pixels);
            let copy = copy.freeze();
            if self.0.len() < COPIES_MOST {
                self.0.push(copy.clone());
            }
            copy
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::mpsc::channel;

        use oe_win::pictures::Maker;

        use super::*;

        fn pixels(frame: &Frame) -> Vec<u8> {
            frame.rows().unwrap().iter().flatten().copied().collect()
        }

        #[test]
        fn pictures_are_shown_until_the_machine_ends_or_nobody_wants_them() {
            let name = format!("oe-core-test-{}", std::process::id());
            let stop = AtomicBool::new(false);
            assert!(!watch(&name, &stop, || panic!("there is nothing"), |_| {}));
            let mut maker = Maker::new(&name, 2, 2).unwrap();
            maker.place().fill(7);
            maker.finish();
            std::thread::scope(|threads| {
                let (shown, frames) = channel();
                let watcher = threads.spawn(|| watch(&name, &stop, || {}, move |frame| shown.send(frame).unwrap()));
                let frame = frames.recv().unwrap();
                assert_eq!((frame.width, frame.height, frame.seq, pixels(&frame)), (2, 2, 1, vec![7; 16]));
                stop.store(true, Ordering::Release);
                assert!(watcher.join().unwrap());

                stop.store(false, Ordering::Release);
                let (shown, frames) = channel();
                let watcher = threads.spawn(|| watch(&name, &stop, || {}, move |frame| shown.send(frame).unwrap()));
                assert_eq!(pixels(&frames.recv().unwrap()), [7; 16], "the next one starts with the same");
                drop(maker);
                assert!(watcher.join().unwrap());
            });
            assert!(Maker::new(&name, 2, 2).is_ok(), "the name is free again");
        }

        #[test]
        fn a_machine_is_asked_for_pictures_on_the_card_until_one_cannot_be_shown() {
            let name = format!("oe-core-card-{}", std::process::id());
            let stop = AtomicBool::new(false);
            let maker = Maker::new(&name, 2, 2).unwrap();
            let canvas = maker.canvas();
            let until = |wanted| {
                let start = std::time::Instant::now();
                while canvas.is_wanted() != wanted {
                    assert!(start.elapsed() < Duration::from_secs(10), "wanted: {wanted}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            canvas.offer(5);
            for _ in 0..2 {
                std::thread::scope(|threads| {
                    let watcher = threads.spawn(|| watch(&name, &stop, || {}, |_| {}));
                    draw_with(5);
                    until(true);
                    draw_with(6);
                    until(false);
                    draw_with(5);
                    until(true);
                    leave_the_card();
                    until(false);
                    stop.store(true, Ordering::Release);
                    assert!(watcher.join().unwrap());
                });
                stop.store(false, Ordering::Release);
            }
        }

        #[test]
        fn memory_is_used_again_when_nobody_looks_at_it() {
            let mut copies = Copies::default();
            let first = copies.of(&[1; 100]);
            let second = copies.of(&[2; 100]);
            assert_eq!((&first[..], &second[..]), (&[1; 100][..], &[2; 100][..]));
            let place = first.as_ptr();
            drop(first);
            let third = copies.of(&[3; 100]);
            assert_eq!((third.as_ptr(), &third[..]), (place, &[3; 100][..]));
            assert_eq!(second[..], [2; 100]);
        }
    }
}

/// Input to Android over the machine's own line.
pub struct OwnInput {
    line: Arc<tokio::sync::Mutex<Line>>,
    /// For buttons that the machine has not.
    adb: OpenEmuClient,
    /// Touches come in pixels of the picture the app draws, and the machine takes them on the panel.
    display: GuestDisplay,
    wheel: UnboundedSender<Roll>,
}

impl OwnInput {
    pub async fn open(name: &str, adb: OpenEmuClient, display: GuestDisplay) -> Option<OwnInput> {
        let line = Arc::new(tokio::sync::Mutex::new(Line::open(name).await?));
        let (wheel, turns) = unbounded_channel();
        let finger = line.clone();
        tokio::spawn(roll(turns, move |x, y, down| {
            let line = finger.clone();
            async move {
                let pressure = if down { PRESSURE } else { 0 };
                line.lock().await.say(&format!("touch {WHEEL_FINGER} {x} {y} {pressure}")).await
            }
        }));
        Some(OwnInput { line, adb, display, wheel })
    }

    async fn say(&self, order: String) -> bool {
        self.line.lock().await.say(&order).await
    }
}

impl Injector for OwnInput {
    fn touch(&self, touches: Vec<TouchPoint>) -> BoxFuture<'_, bool> {
        let mut order = "touch".to_owned();
        for touch in touches {
            let (x, y) = self.display.to_panel(touch.x, touch.y);
            order += &format!(" {} {x} {y} {}", touch.id, touch.pressure);
        }
        Box::pin(self.say(order))
    }

    fn key(&self, name: String) -> BoxFuture<'_, bool> {
        Box::pin(self.say(format!("key {name}")))
    }

    fn text(&self, text: String) -> BoxFuture<'_, bool> {
        Box::pin(self.say(typed(&text)))
    }

    fn button(&self, code: String) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            // What a PC's keyboard does, which is there at once. Asked over adb it takes a moment.
            let with_control = match code.as_str() {
                "KEYCODE_COPY" => Some("c"),
                "KEYCODE_CUT" => Some("x"),
                "KEYCODE_PASTE" => Some("v"),
                "KEYCODE_CTRL_LEFT KEYCODE_A" => Some("a"),
                "KEYCODE_CTRL_LEFT KEYCODE_Z" => Some("z"),
                _ => None,
            };
            if let Some(letter) = with_control {
                return self.say(format!("key Control+{letter}")).await;
            }
            match grpc_key_name(&code) {
                Some(name) => self.say(format!("key {name}")).await,
                None => self.adb.key(&code).await,
            }
        })
    }

    fn wheel(&self, turn: Turn) -> BoxFuture<'_, bool> {
        let (width, height) = (turn.size.0 as i32, turn.size.1 as i32);
        let sent = height < 2 * EDGE || {
            let at = self.display.to_panel(turn.at.0.clamp(0, width - 1), turn.at.1.clamp(EDGE, height - EDGE));
            let (top, bottom) = (self.display.to_panel(0, EDGE).1, self.display.to_panel(0, height - EDGE).1);
            let start = (height / 32).max(LEAST / 2);
            self.wheel.send(Roll { way: turn.dy * height / CLICKS / 120, start, at, top, bottom }).is_ok()
        };
        Box::pin(async move { sent })
    }
}

// The machine has a touch screen and a keyboard, but no wheel. So a turn is a finger that drags what is under
// the pointer, and is lifted only after a rest, or Android would let the page fly on.

/// The mouse is 0, the key map has 1 to 10, and what is played back begins at 20.
const WHEEL_FINGER: i32 = 19;
/// So many clicks of the wheel go through a whole screen.
const CLICKS: i32 = 10;
/// Where Android takes a drag for its own gestures.
const EDGE: i32 = 60;
/// A finger that moves less may be taken for a tap.
const LEAST: i32 = 48;
const STEP: Duration = Duration::from_millis(8);
const REST: Duration = Duration::from_millis(120);

/// How far to drag, from where, and between which heights. All in pixels of the panel.
#[derive(Debug, Clone, Copy)]
struct Roll {
    way: i32,
    /// How far the finger goes before Android takes it for a drag. The page does not move with it until then.
    start: i32,
    at: (i32, i32),
    top: i32,
    bottom: i32,
}

/// Drags for as long as turns come. `finger` puts the finger to a place or lifts it, and says whether that worked.
async fn roll<F: Future<Output = bool>>(mut turns: UnboundedReceiver<Roll>, finger: impl Fn(i32, i32, bool) -> F) {
    // What is left to drag, where the finger is if it is down, and when it last moved.
    let mut left: i32 = 0;
    let mut down: Option<(i32, i32)> = None;
    let mut dragging = false;
    let mut moved = Instant::now();
    let Some(mut last) = turns.recv().await else { return };
    let mut next = Some(last);
    loop {
        if let Some(turn) = next.take() {
            // The other way round, at once.
            left = if left.signum() == -turn.way.signum() { turn.way } else { left + turn.way };
            last = turn;
        }
        if down.is_none() && left.abs() < LEAST {
            next = turns.recv().await;
            if next.is_none() {
                return;
            }
            continue;
        }
        let mut works = true;
        let (x, y) = down.unwrap_or_else(|| {
            // With room to drag in: from the very edge it would only be put down and lifted, a tap each time.
            let room = last.start + LEAST;
            let y = if left > 0 { last.at.1.min(last.bottom - room) } else { last.at.1.max(last.top + room) };
            (last.at.0, y.clamp(last.top, last.bottom))
        });
        if down.is_none() {
            works = finger(x, y, true).await;
            (down, moved, dragging) = (Some((x, y)), Instant::now(), false);
        } else if left != 0 {
            // Quick at first, then slower.
            let step = if dragging { (left / 3).abs().max(LEAST / 2).min(left.abs()) } else { last.start } * left.signum();
            let to = (y + step).clamp(last.top, last.bottom);
            if to == y {
                // At the edge: begin again.
                works = finger(x, y, false).await;
                down = None;
                if !dragging {
                    // No room at all.
                    left = 0;
                }
            } else {
                works = finger(x, to, true).await;
                if dragging {
                    left -= to - y;
                }
                (down, moved, dragging) = (Some((x, to)), Instant::now(), true);
            }
        } else if moved.elapsed() >= REST {
            works = finger(x, y, false).await;
            down = None;
        }
        if !works {
            return;
        }
        if down.is_some() {
            tokio::select! {
                turn = turns.recv() => match turn {
                    Some(turn) => next = Some(turn),
                    None => {
                        finger(x, y, false).await;
                        return;
                    }
                },
                () = tokio::time::sleep(STEP) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    type Places = Arc<Mutex<Vec<(u64, i32, bool)>>>;

    /// Where the finger was put, and when.
    fn start() -> (UnboundedSender<Roll>, Places) {
        let (wheel, turns) = unbounded_channel();
        let places = Places::default();
        let (noted, start) = (places.clone(), Instant::now());
        tokio::spawn(roll(turns, move |_, y, down| {
            noted.lock().unwrap().push((start.elapsed().as_millis() as u64, y, down));
            async { true }
        }));
        (wheel, places)
    }

    fn turn(way: i32) -> Roll {
        Roll { way, start: 30, at: (300, 500), top: 60, bottom: 940 }
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_drags_and_rests_before_it_lets_go() {
        let (wheel, places) = start();
        wheel.send(turn(-100)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let places = std::mem::take(&mut *places.lock().unwrap());
        assert_eq!(places.first().unwrap().1, 500);
        let &[.., (moved, before, true), (lifted, last, false)] = &places[..] else { panic!("{places:?}") };
        assert_eq!((before, last), (370, 370), "the way, and the start");
        assert!(lifted - moved >= 120, "{places:?}");
        assert!(places.iter().rev().skip(1).all(|(_, _, down)| *down), "one drag");
        assert!(moved < 100, "it takes little time: {places:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn turns_go_on_with_the_same_finger_and_begin_again_at_the_edge() {
        let (wheel, places) = start();
        for _ in 0..12 {
            wheel.send(turn(100)).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let places = std::mem::take(&mut *places.lock().unwrap());
        // Every drag's length, from where it began to where it was lifted.
        let (mut dragged, mut begun, mut drags) = (0, None, 0);
        for (_, y, down) in places {
            assert!((60..=940).contains(&y));
            let from = *begun.get_or_insert(y);
            if !down {
                (dragged, begun, drags) = (dragged + y - from, None, drags + 1);
            }
        }
        assert_eq!((dragged, drags), (1200 + 3 * 30, 3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_at_the_edge_drags_and_comes_to_an_end() {
        for (way, y) in [(100, 940), (100, 925), (-100, 60), (-100, 75), (400, 940)] {
            let (wheel, places) = start();
            wheel.send(Roll { at: (300, y), ..turn(way) }).unwrap();
            tokio::time::sleep(Duration::from_secs(20)).await;
            let places = std::mem::take(&mut *places.lock().unwrap());
            assert!(!places.last().unwrap().2, "lifted");
            assert!(places.last().unwrap().0 < 2_000, "{way} from {y}: {} places", places.len());
            let drags: Vec<_> = places.split(|(_, _, down)| !down).filter(|drag| !drag.is_empty()).collect();
            assert!(drags.iter().all(|drag| (drag[0].1 - drag.last().unwrap().1).abs() >= LEAST), "no taps: {places:?}");
        }
        // On a screen too low for a drag, nothing goes on for ever either.
        let (wheel, places) = start();
        wheel.send(Roll { top: 60, bottom: 60, at: (300, 60), ..turn(100) }).unwrap();
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(places.lock().unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_little_turn_is_no_tap() {
        let (wheel, places) = start();
        wheel.send(turn(20)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(places.lock().unwrap().is_empty());
        wheel.send(turn(30)).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(places.lock().unwrap().last().map(|(_, y, down)| (*y, *down)), Some((580, false)));
        // And when the app no longer needs it, no finger stays.
        wheel.send(turn(100)).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(wheel);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!places.lock().unwrap().last().unwrap().2);
    }
}
