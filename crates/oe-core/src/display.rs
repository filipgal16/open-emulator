//! Android's display, the shape of the device pane.
//!
//! The app draws the emulator's gRPC frames, and a frame is always the AVD's whole panel: `hw.lcd.*`
//! in its config, fixed while the guest runs (the emulator's gRPC service cannot resize the primary
//! display). What can change at runtime is the logical display, `wm size` and `wm density`, and
//! SurfaceFlinger draws a display of another shape as a band centred on the panel, scaled to fit
//! it and never stretched. On a phone's portrait panel a landscape display could only be a thin
//! strip, which is why an earlier version stopped following the window and kept Android at its
//! panel: a portrait phone in the middle of a landscape window.
//!
//! The panel is now square (`oe_engine::sdk::avd_config::square_panel`), so a display of any shape
//! spans its whole width or its whole height. [`GuestDisplay`] sets the display to the pane's shape,
//! at the density that keeps the device's smallest width, and knows where on the panel Android
//! draws it: [`GuestDisplay::crop`] cuts each frame down to that band, so the pane draws Android and
//! nothing else, and [`GuestDisplay::to_panel`] puts a touch given on the band back where it is on
//! the panel.
//!
//! Android shows a change of display in its own way: it freezes the screen on a snapshot of the old
//! picture, stretched to the new shape, until the apps have drawn again, then cross-fades to them.
//! Those frames are never drawn: [`GuestDisplay::holding`] is true from just before a change until
//! Android has finished showing it, and the picture from before the change stands meanwhile, at its
//! own shape.
//!
//! Android 11 also puts the display back to its whole panel by itself, at the end of every boot from
//! scratch. Cut where the app had put it, the picture would be missing its status bar and its
//! buttons, so nothing is asked of a guest that is still booting, and after a change the guest is
//! asked where it really is.
//!
//! The display follows the pane for as long as the app draws it. Where the emulator's own window
//! shows the guest, there is nothing to crop, and the display goes back to the whole panel.
//!
//! Android turns the screen of a phone for an app that only works upright, or only lying down, and
//! whoever holds the phone turns it too. Nobody can turn a window: the app would lie on its side. So
//! Android is told never to do that. The display itself takes the other shape instead, with black beside
//! it in the pane: when the app in front asks for it, or when the user does ([`GuestDisplay::turn`]).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::download::MessageHandler;
use oe_engine::grpc::{Frame, Pixels};
use oe_engine::no_log;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// A logical display: its size in pixels and its density.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub density: u32,
}

/// Where on the panel Android draws, in panel pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Band {
    pub panel: Size,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Band {
    fn is_whole_panel(&self) -> bool {
        (self.width, self.height) == (self.panel.width, self.panel.height)
    }
}

/// Prints which windows there are, for [`asked_shape`].
macro_rules! windows {
    () => {
        "dumpsys activity activities | grep -E '\\* (Task|Hist)|mOccludesParent=|equestedOrientation=|mVisibleRequested='"
    };
}

/// What the guest is asked about its display: nothing before Android has booted. The window manager
/// answers long before that, but what it is told then does not last, see [`KEPT`].
///
/// It is told never to turn the screen as well, each time: that takes it 0.06 s, and Android may have
/// started again since. The command has one name in Android 14 and another in Android 11. The line after
/// it keeps Android 14 from explaining the black beside an app, over the app. An Android that comes back
/// where it was left has an app in front already, which asks for its shape.
const ASK: &str = concat!(
    "booted=$(getprop sys.boot_completed); echo booted: $booted; [ x$booted = x1 ] && wm size && wm density && { \
    settings put system accelerometer_rotation 0; settings put system user_rotation 0; \
    wm fixed-to-user-rotation enabled || wm set-fix-to-user-rotation enabled; \
    wm set-letterbox-style --isEducationEnabled false; } >/dev/null 2>&1; [ x$booted = x1 ] && ",
    windows!()
);
/// Runs in the guest while it is up. Each time a window comes to the front or asks for another shape, it
/// prints which ones there are, and then a line with only a dot. Android 14 writes the last of these events,
/// which Android 11 does not have. At rest, this costs nothing.
const WATCH: &str = concat!(
    "{ echo; logcat -b events -v raw -T 1 -s wm_create_activity wm_set_resumed_activity wm_on_resume_called \
    wm_set_requested_orientation; } | while read -r event; do now=$(",
    windows!(),
    "); [ \"$now\" = \"$was\" ] || { echo \"$now\"; echo .; }; was=$now; done"
);
/// After this long, the guest is listened to anew: until then, all it has printed is kept.
const WATCH_FOR: Duration = Duration::from_secs(60 * 60);
/// How often a guest that is still booting is asked again.
const POLL: Duration = Duration::from_secs(1);
/// How long a booting guest is waited for. Past this, the next call starts over.
const PATIENCE: Duration = Duration::from_secs(180);
/// How long the pane has to keep its size before the display follows it. Each change re-lays out
/// every app on the screen, so a window being dragged is followed once it stops.
const SETTLE: Duration = Duration::from_millis(250);
/// How long after a change the guest is asked whether it kept it. Android 11 ends every boot from
/// scratch by putting the display back to its whole panel, a tenth of a second after it says it has
/// booted (measured), so a change made just then is undone.
const KEPT: Duration = Duration::from_secs(1);
/// How many times one shape of the pane is asked for. A guest that undoes them all is drawn as it is.
const TRIES: u32 = 3;

/// Run in the guest after a change of display, returns once Android has finished showing it. A new
/// size or density freezes the screen on a snapshot of the old picture, scaled to the new shape,
/// until the apps have drawn again, then cross-fades to them: about a second, measured on API 30.
/// The snapshot (`RotationLayer`) and the black behind the fade (`BackColorSurface`) are
/// SurfaceFlinger layers for exactly that long; the snapshot alone goes before the fade ends. A
/// change that brings no snapshot is given a few polls to show one. Four seconds at most.
pub const SETTLED: &str = "i=0; seen=0; while [ $i -lt 80 ]; do \
    if dumpsys SurfaceFlinger --list | grep -q -e RotationLayer -e BackColorSurface; then seen=1; \
    elif [ $seen = 1 ] || [ $i -ge 4 ]; then break; fi; sleep 0.04; i=$((i+1)); done";

/// The display's limits. Below the smallest edge apps stop fitting; past the widest aspect they
/// lay out as a sliver, and the pane keeps bars at its sides instead.
const MIN_EDGE: u32 = 360;
const MAX_EDGE: u32 = 2560;
const MAX_ASPECT: f64 = 2.4;
const MIN_DENSITY: u32 = 120;
const MAX_DENSITY: u32 = 640;
/// A change smaller than this, on both edges, is not worth a relayout.
const MIN_CHANGE_PX: u32 = 16;

fn number_after<'a>(text: &'a str, label: &str) -> Option<(u32, &'a str)> {
    let lower = text.to_lowercase();
    let at = lower.find(&label.to_lowercase())? + label.len();
    let rest = text[at..].trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((digits.parse().ok()?, &rest[digits.len()..]))
}

fn size_after(text: &str, label: &str) -> Option<Size> {
    let (width, rest) = number_after(text, label)?;
    let (height, _) = number_after(rest, "x")?;
    (width > 0 && height > 0).then_some(Size { width, height })
}

/// The panel, from `wm size`'s `Physical size: 1080x2340` line.
pub fn parse_physical_size(stdout: &str) -> Option<Size> {
    size_after(stdout, "Physical size:")
}

/// What the display is set to instead, from `wm size`'s `Override size: 540x1170` line, if
/// anything.
pub fn parse_override_size(stdout: &str) -> Option<Size> {
    size_after(stdout, "Override size:")
}

/// Whether the guest that gave this answer to [`ASK`] has finished booting.
fn has_booted(answer: &str) -> bool {
    number_after(answer, "booted:").is_some_and(|(booted, _)| booted == 1)
}

/// The panel's density, from `wm density`'s `Physical density: 427` line.
pub fn parse_physical_density(stdout: &str) -> Option<u32> {
    number_after(stdout, "Physical density:").map(|(density, _)| density).filter(|&density| density > 0)
}

/// The display that fills a pane of `viewport` device pixels, on a `panel` at `density`.
///
/// The pane's shape, within the limits above, and no larger than the panel: a display the panel
/// cannot show at full size would be drawn, then scaled away. Its density keeps the panel's
/// smallest width in dp, so apps lay out as on the device whatever the window's shape. Edges are
/// even, as `wm size` wants them.
pub fn resolve_display(viewport: Size, panel: Size, density: u32) -> Geometry {
    let smallest_dp = f64::from(panel.width.min(panel.height)) * 160.0 / f64::from(density.max(1));
    let mut width = viewport.width.clamp(MIN_EDGE, MAX_EDGE);
    let mut height = viewport.height.clamp(MIN_EDGE, MAX_EDGE);
    if f64::from(width) > f64::from(height) * MAX_ASPECT {
        width = (f64::from(height) * MAX_ASPECT).round() as u32;
    } else if f64::from(height) > f64::from(width) * MAX_ASPECT {
        height = (f64::from(width) * MAX_ASPECT).round() as u32;
    }
    if width > panel.width || height > panel.height {
        let scale = (f64::from(panel.width) / f64::from(width)).min(f64::from(panel.height) / f64::from(height));
        width = (f64::from(width) * scale).round() as u32;
        height = (f64::from(height) * scale).round() as u32;
    }
    let (width, height) = (width & !1, height & !1);
    let density = (f64::from(width.min(height)) * 160.0 / smallest_dp).round() as u32;
    Geometry { width, height, density: density.clamp(MIN_DENSITY, MAX_DENSITY) }
}

fn is_upright(size: Size) -> bool {
    size.height > size.width
}

impl Size {
    /// The same shape, with no more than `edge` pixels across the shorter side.
    pub fn no_sharper_than(self, edge: Option<u32>) -> Size {
        let shorter = self.width.min(self.height);
        match edge {
            Some(edge) if shorter > edge => {
                let scaled = |side: u32| (u64::from(side) * u64::from(edge) / u64::from(shorter)) as u32;
                Size { width: scaled(self.width), height: scaled(self.height) }
            }
            _ => self,
        }
    }
}

/// The shape Android's display takes in a pane of `viewport`: the pane's own, or the other one if it has
/// to be `upright`, or lying.
fn shape(viewport: Size, upright: Option<bool>) -> Size {
    match upright {
        Some(upright) if upright != is_upright(viewport) => Size { width: viewport.height, height: viewport.width },
        _ => viewport,
    }
}

/// Whether the app in front only works upright, or only lying down, from what [`windows`] prints: the windows
/// from the topmost down. As Android itself decides it, a window that does not cover the screen, such as a
/// question over an app, leaves it to the one behind it. Those that share the screen are not asked.
fn asked_shape(windows: &str) -> Option<bool> {
    let word = |line: &str, label: &str| line.split_once(label).and_then(|(_, rest)| rest.split_whitespace().next()).map(str::to_owned);
    // Whether the present window has the screen to itself, whether it covers all of it, what it asks for, and
    // whether the one above it asks for the same as this one.
    let (mut alone, mut covers, mut asks, mut behind) = (false, false, String::new(), false);
    for line in windows.lines() {
        if line.contains("* Task{") {
            alone = line.contains("mode=fullscreen");
        }
        if let Some(word) = word(line, "mOccludesParent=") {
            covers = word == "true";
        }
        // Android 14 says it by name, Android 11 by number.
        if let Some(word) = word(line, "requestedOrientation=").or_else(|| word(line, "mOrientation=")) {
            asks = word;
        }
        if !(line.contains("mVisibleRequested=true") || behind && line.contains("mVisibleRequested=")) || !alone {
            continue;
        }
        match asks.trim_start_matches("SCREEN_ORIENTATION_") {
            "PORTRAIT" | "SENSOR_PORTRAIT" | "REVERSE_PORTRAIT" | "USER_PORTRAIT" | "1" | "7" | "9" | "12" => return Some(true),
            "LANDSCAPE" | "SENSOR_LANDSCAPE" | "REVERSE_LANDSCAPE" | "USER_LANDSCAPE" | "0" | "6" | "8" | "11" => return Some(false),
            "BEHIND" | "3" => behind = true,
            _ if covers => return None,
            _ => {}
        }
    }
    None
}

/// Where Android draws a `display` on a `panel`: as Android's `LogicalDisplay` places it, scaled to
/// the panel's width or height, centred, in whole pixels.
pub fn band_of(panel: Size, display: Size) -> Band {
    let (pw, ph, dw, dh) = (u64::from(panel.width), u64::from(panel.height), u64::from(display.width.max(1)), u64::from(display.height.max(1)));
    let (width, height) = if pw * dh < ph * dw { (pw, dh * pw / dw) } else { (dw * ph / dh, ph) };
    let (width, height) = (width.min(pw) as u32, height.min(ph) as u32);
    Band { panel, x: (panel.width - width) / 2, y: (panel.height - height) / 2, width, height }
}

/// Whether going from the display shown to `next` is worth a relayout.
fn worth_applying(shown: Size, next: Geometry) -> bool {
    shown.width.abs_diff(next.width) >= MIN_CHANGE_PX || shown.height.abs_diff(next.height) >= MIN_CHANGE_PX
}

/// `frame` cut down to `band`, when it is the panel the band is on; otherwise as it came. It is a view
/// of the same bytes, from the band's first pixel to its last, or of the same texture.
pub fn crop(frame: Frame, band: Band) -> Frame {
    let fits = (frame.width, frame.height) == (band.panel.width, band.panel.height);
    if !fits || band.is_whole_panel() || band.width == 0 || band.height == 0 {
        return frame;
    }
    let pixels = match &frame.pixels {
        Pixels::Memory { rgba, stride } => {
            let row = *stride as usize;
            let first = band.y as usize * row + band.x as usize * 4;
            let end = first + (band.height as usize - 1) * row + band.width as usize * 4;
            if rgba.len() < end {
                return frame;
            }
            Pixels::Memory { rgba: rgba.slice(first..end), stride: *stride }
        }
        Pixels::Card { texture, x, y } => Pixels::Card { texture: texture.clone(), x: x + band.x, y: y + band.y },
    };
    Frame { width: band.width, height: band.height, pixels, seq: frame.seq }
}

/// `frame` as a PNG file, without its alpha: a screen is not see-through.
pub fn to_png(frame: &Frame) -> Option<Vec<u8>> {
    let rows = frame.rows()?;
    let pixels = rows.iter().flat_map(|row| row.chunks_exact(4));
    let rgb: Vec<u8> = pixels.flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect();
    let mut file = Vec::new();
    let mut encoder = png::Encoder::new(&mut file, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;
    Some(file)
}

#[derive(Default)]
struct State {
    /// Which guest this is. Bumped by [`GuestDisplay::forget`], so work still running for the last
    /// guest neither acts for the next one nor answers for it.
    guest: u64,
    /// It is being stopped, or has been: see [`GuestDisplay::leave`].
    gone: bool,
    /// Work is under way for `guest`.
    running: bool,
    /// The pane in device pixels, or `Some(None)` for the whole panel. `None` in an app that has only
    /// just opened and does not know its pane yet: an Android already running is left as it is until
    /// then, as every change lays its apps out again and can cost its home screen icons. Outlives
    /// the guest: the pane is still where it was when the next one starts.
    viewport: Option<Option<Size>>,
    /// Whether Android stays upright, or lying down, whatever the pane's shape, because it was turned
    /// by hand. `None` while it has the pane's shape.
    upright: Option<bool>,
    /// The same, because the app in front works in no other shape. It goes before what was set by hand.
    asked: Option<bool>,
    /// The guest is being listened to: see [`WATCH`].
    watching: bool,
    /// Bumped whenever one of these changes, so work under way sees that it is out of date.
    wanted: u64,
    /// When the pane last changed its size.
    resized: Option<tokio::time::Instant>,
    /// `wanted` as last carried out for `guest`.
    done: Option<u64>,
    /// The panel and its density, once the guest's window manager has said.
    panel: Option<(Size, u32)>,
    /// The display the guest shows now: an override, or the panel itself.
    shown: Option<Size>,
    /// Android has been booting since `shown` was read: it is asked again before anything else.
    stale: bool,
    /// A change of display is under way, and its frames are not to be drawn.
    holding: bool,
}

/// Told that Android moved on the panel, or that its frames can be drawn again.
pub type ChangeHandler = Arc<dyn Fn() + Send + Sync>;

/// Keeps the guest's display the shape of the pane, and says where on the panel it is.
#[derive(Clone)]
pub struct GuestDisplay {
    client: OpenEmuClient,
    state: Arc<Mutex<State>>,
    on_log: Option<MessageHandler>,
    on_change: Option<ChangeHandler>,
}

impl GuestDisplay {
    pub fn new(client: OpenEmuClient) -> GuestDisplay {
        GuestDisplay { client, state: Arc::default(), on_log: None, on_change: None }
    }

    pub fn with_log(mut self, on_log: MessageHandler) -> GuestDisplay {
        self.on_log = Some(on_log);
        self
    }

    /// Called each time the band moves, and when a change of display is over. The emulator sends a
    /// frame only when the screen changes, and the last one may have come before: a still screen
    /// would go on being cut where Android was, not where it is, or not be drawn at all.
    pub fn with_on_change(mut self, on_change: ChangeHandler) -> GuestDisplay {
        self.on_change = Some(on_change);
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn log(&self, line: &str) {
        if let Some(on_log) = &self.on_log {
            on_log(line);
        }
    }

    /// A guest is about to start: it is asked afresh.
    pub fn forget(&self) {
        self.next_guest(false);
    }

    /// The guest is about to be stopped: nothing is asked of it any more, whatever happens to the pane, until the next
    /// one starts or one is seen running. A change now would only reach its apps right before they are saved.
    pub fn leave(&self) {
        self.next_guest(true);
    }

    fn next_guest(&self, gone: bool) {
        let mut state = self.state();
        state.guest += 1;
        state.gone = gone;
        state.running = false;
        state.upright = None;
        state.asked = None;
        state.watching = false;
        state.done = None;
        state.panel = None;
        state.shown = None;
        state.stale = false;
        state.holding = false;
    }

    /// Android was seen booting inside a running emulator: restarted from its own power menu, say.
    /// Its display is asked about again once that is over, as the boot can have changed it. Until
    /// then the picture is cut where it was.
    pub fn booting(&self) -> Option<tokio::task::JoinHandle<()>> {
        {
            let mut state = self.state();
            if state.running {
                return None;
            }
            state.stale = true;
            state.done = None;
        }
        self.ensure()
    }

    /// The pane is `viewport` device pixels now, or `None` when the guest is shown in the emulator's
    /// own window and should have its whole panel. Cheap to call on every layout: the same size
    /// again changes nothing.
    pub fn follow(&self, viewport: Option<Size>) -> Option<tokio::task::JoinHandle<()>> {
        if viewport.is_some_and(|size| size.width == 0 || size.height == 0) {
            return None;
        }
        {
            let mut state = self.state();
            if state.viewport != Some(viewport) {
                state.viewport = Some(viewport);
                state.wanted += 1;
                state.resized = Some(tokio::time::Instant::now());
            }
        }
        self.work()
    }

    /// Turns Android's display from lying to upright, or back. It stays that way when the pane gets
    /// another shape, until it is turned back to the pane's. As on a phone, an app that only works in one
    /// shape keeps it. `false` when there is no pane to turn it in: the emulator's own window shows its
    /// whole panel.
    pub fn turn(&self) -> bool {
        {
            let mut state = self.state();
            let Some(Some(viewport)) = state.viewport else { return false };
            if state.asked.is_some() {
                return true;
            }
            let upright = !is_upright(shape(viewport, state.upright));
            state.upright = (upright != is_upright(viewport)).then_some(upright);
            state.wanted += 1;
        }
        self.work();
        true
    }

    /// The app in front of `guest` works only upright, only lying down, or either way.
    fn app_asks(&self, guest: u64, asked: Option<bool>) {
        {
            let mut state = self.state();
            if state.guest != guest || state.asked == asked {
                return;
            }
            state.asked = asked;
            state.wanted += 1;
        }
        self.work();
    }

    /// Listens to a guest that has booted, in the background, unless that is being done. When it ends, the
    /// next call that sees the guest starts it again.
    fn watch(&self) {
        let guest = {
            let mut state = self.state();
            if state.watching || state.stale || state.panel.is_none() {
                return;
            }
            state.watching = true;
            state.guest
        };
        let display = self.clone();
        tokio::spawn(async move {
            let (told, windows) = (display.clone(), Mutex::new(String::new()));
            let on_line = move |_, line: &str| {
                let mut windows = windows.lock().unwrap_or_else(|p| p.into_inner());
                if line == "." {
                    told.app_asks(guest, asked_shape(&std::mem::take(&mut *windows)));
                } else {
                    windows.push_str(line);
                    windows.push('\n');
                }
            };
            display.client.shell(WATCH, Arc::new(on_line), Some(WATCH_FOR)).await;
            let mut state = display.state();
            if state.guest == guest {
                state.watching = false;
            }
        });
    }

    /// Brings the running guest's display in line with the pane, in the background: cheap to call
    /// every time a booted guest is seen, as nothing starts once it is. The handle is for tests to
    /// wait on; `None` means there was nothing to start.
    pub fn ensure(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.state().gone = false;
        self.work()
    }

    fn work(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.watch();
        let guest = {
            let mut state = self.state();
            if state.gone || state.running || state.done == Some(state.wanted) {
                return None;
            }
            state.running = true;
            state.guest
        };
        let display = self.clone();
        Some(tokio::spawn(async move {
            let done = display.run(guest).await;
            let mut state = display.state();
            if state.guest == guest {
                state.running = false;
                if done.is_some() {
                    state.done = done;
                }
            }
        }))
    }

    /// Where Android is on the panel, once that is known; `None` until the guest has said.
    pub fn band(&self) -> Option<Band> {
        let state = self.state();
        let (panel, _) = state.panel?;
        Some(band_of(panel, state.shown?))
    }

    /// Whether Android is in the middle of a change of display. Its frames are not to be drawn: the
    /// picture from before the change stands until it is over. See [`SETTLED`].
    pub fn holding(&self) -> bool {
        self.state().holding
    }

    /// A frame of the panel cut down to where Android is: see [`crop`].
    pub fn crop(&self, frame: Frame) -> Frame {
        match self.band() {
            Some(band) => crop(frame, band),
            None => frame,
        }
    }

    /// A point on a cropped frame, where it is on the panel, which is where touches land.
    pub fn to_panel(&self, x: i32, y: i32) -> (i32, i32) {
        match self.band() {
            Some(band) => (x + band.x as i32, y + band.y as i32),
            None => (x, y),
        }
    }

    fn is_current(&self, guest: u64) -> bool {
        self.state().guest == guest
    }

    /// Carries out what the pane wants of `guest` until it stops changing: the `wanted` it got to,
    /// or `None` when the guest went away, never answered, or refused, which leaves it to the next
    /// call.
    async fn run(&self, guest: u64) -> Option<u64> {
        let known = {
            let state = self.state();
            state.panel.filter(|_| !state.stale)
        };
        let (panel, density) = match known {
            Some(known) => known,
            None => self.read_panel(guest).await?,
        };
        self.watch();
        // How often the pane's present shape has been asked for, and which that is.
        let (mut tries, mut tried_for) = (0, None);
        loop {
            let wanted = self.state().wanted;
            if tried_for != Some(wanted) {
                (tries, tried_for) = (0, Some(wanted));
            }
            let resized = self.state().resized;
            if let Some(resized) = resized {
                tokio::time::sleep_until(resized + SETTLE).await;
            }
            let (viewport, upright, shown) = {
                let state = self.state();
                if state.guest != guest {
                    return None;
                }
                if state.wanted != wanted {
                    continue;
                }
                (state.viewport, state.asked.or(state.upright), state.shown.unwrap_or(panel))
            };
            // Size and density in one command, so a guest never keeps one without the other: a
            // failure leaves both to the next call.
            let due = match viewport {
                None => None,
                Some(Some(viewport)) => {
                    let next = resolve_display(shape(viewport, upright), panel, density);
                    worth_applying(shown, next).then(|| {
                        let (Geometry { width, height, density }, Size { width: across, height: down }) = (next, viewport);
                        let command = format!("wm size {width}x{height} && wm density {density}");
                        (command, Size { width, height }, format!("Android at {width}x{height}, {density} dpi, for a {across}x{down} pane"))
                    })
                }
                Some(None) => (shown != panel).then(|| {
                    let said = format!("Android back at its whole {}x{} panel", panel.width, panel.height);
                    ("wm size reset && wm density reset".to_owned(), panel, said)
                }),
            };
            match due {
                Some(_) if tries == TRIES => self.log("[display] Android does not keep the pane's shape: drawn as it is"),
                Some((command, display, said)) => {
                    self.change(guest, &command, display).await?;
                    self.log(&format!("[display] {said}"));
                    tries += 1;
                    self.look_again(guest, wanted).await?;
                    continue;
                }
                None => {}
            }
            let state = self.state();
            if state.guest != guest {
                return None;
            }
            if state.wanted == wanted {
                return Some(wanted);
            }
        }
    }

    /// Runs `command` in the guest, which leaves it showing `display`, and holds the picture while
    /// Android shows the change: from before the command, as frames change while it runs, until
    /// [`SETTLED`] says it is over. Then frames are drawn again, cut where Android is now. `None` if
    /// the guest went away or refused, and then nothing has moved.
    async fn change(&self, guest: u64, command: &str, display: Size) -> Option<()> {
        {
            let mut state = self.state();
            if state.guest != guest {
                return None;
            }
            state.holding = true;
        }
        let applied = self.client.shell(&format!("{command} && {{ {SETTLED}; }}"), no_log(), None).await.success();
        {
            let mut state = self.state();
            // A guest started since has been told nothing, and holds nothing.
            if state.guest != guest {
                return None;
            }
            state.holding = false;
            if applied {
                state.shown = Some(display);
            }
        }
        self.changed();
        if !applied {
            self.log(&format!("[display] {command} failed; trying again next time the screen shows"));
            return None;
        }
        Some(())
    }

    /// Asks `guest`, a moment after a change, where Android is: see [`KEPT`]. Not once the pane has
    /// another shape, which is followed at once and looked at again in its turn.
    async fn look_again(&self, guest: u64, wanted: u64) -> Option<()> {
        for _ in 0..10 {
            tokio::time::sleep(KEPT / 10).await;
            let state = self.state();
            if state.guest != guest {
                return None;
            }
            if state.wanted != wanted {
                return Some(());
            }
        }
        let answer = self.client.shell(ASK, no_log(), None).await.stdout.join("\n");
        // Not answered, or booting again, which is noticed by itself: nothing new is known.
        let Some(panel) = parse_physical_size(&answer) else { return Some(()) };
        let display = parse_override_size(&answer).unwrap_or(panel);
        if self.state().shown == Some(display) {
            return Some(());
        }
        self.log(&format!("[display] Android went back to {}x{} by itself", display.width, display.height));
        self.show(guest, display)
    }

    /// Notes that `guest` shows a `display`, and says that Android moved.
    fn show(&self, guest: u64, display: Size) -> Option<()> {
        {
            let mut state = self.state();
            if state.guest != guest {
                return None;
            }
            state.shown = Some(display);
        }
        self.changed();
        Some(())
    }

    fn changed(&self) {
        if let Some(on_change) = &self.on_change {
            on_change();
        }
    }

    /// Waits for Android to finish booting, then notes the panel, its density and the display shown
    /// on it: an override left by the last session's pane, in a snapshot, is where Android is until
    /// it is changed.
    async fn read_panel(&self, guest: u64) -> Option<(Size, u32)> {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        let answer = loop {
            if !self.is_current(guest) {
                return None;
            }
            let answer = self.client.shell(ASK, no_log(), None).await.stdout.join("\n");
            if has_booted(&answer) && parse_physical_size(&answer).is_some() {
                break answer;
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(POLL).await;
        };
        let panel = parse_physical_size(&answer)?;
        let Some(density) = parse_physical_density(&answer) else {
            self.log("[display] wm density gave no physical density; trying again next time the screen shows");
            return None;
        };
        {
            let mut state = self.state();
            if state.guest != guest {
                return None;
            }
            state.panel = Some((panel, density));
            state.asked = asked_shape(&answer);
            state.stale = false;
        }
        self.show(guest, parse_override_size(&answer).unwrap_or(panel))?;
        Some((panel, density))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oe_engine::testing::{failed, ok, FakeEngine};

    use super::*;

    const PANEL: Size = Size { width: 1280, height: 1280 };

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    /// A booted Android on the square panel, that shows what it is told to.
    struct Android {
        /// Asked this many more times before it has booted.
        booting: usize,
        /// The display set over the panel, as `wm size` words it.
        set: Option<String>,
        /// Puts the display back to its panel after this many more changes, as Android 11 does when
        /// it finishes booting.
        undoes: usize,
    }

    type Guest = Arc<Mutex<Android>>;

    fn answer(android: &Guest, command: &str) -> oe_engine::CommandResult {
        let mut android = android.lock().unwrap();
        if command == ASK {
            if android.booting > 0 {
                android.booting -= 1;
                return failed("cmd: Can't find service: window");
            }
            let set = android.set.as_ref().map(|size| format!("Override size: {size}"));
            let lines = ["booted: 1", "Physical size: 1280x1280"].into_iter().chain(set.as_deref()).chain(["Physical density: 427"]);
            return ok(&lines.collect::<Vec<_>>());
        }
        if let Some(size) = command.strip_prefix("wm size ").and_then(|rest| rest.split(' ').next()) {
            android.set = (size != "reset" && android.undoes == 0).then(|| size.to_owned());
            android.undoes = android.undoes.saturating_sub(1);
        }
        ok(&[])
    }

    fn guest(set: Option<&str>) -> (Arc<FakeEngine>, Guest) {
        let android = Arc::new(Mutex::new(Android { booting: 0, set: set.map(str::to_owned), undoes: 0 }));
        let asked = android.clone();
        (Arc::new(FakeEngine::new().answering(move |command| answer(&asked, command))), android)
    }

    fn display(engine: &Arc<FakeEngine>) -> GuestDisplay {
        GuestDisplay::new(OpenEmuClient::new(engine.clone()))
    }

    /// What the guest was asked, apart from being listened to.
    fn shells(engine: &FakeEngine) -> Vec<String> {
        engine.shells.lock().unwrap().iter().filter(|command| *command != WATCH).cloned().collect()
    }

    /// Waits until nothing is under way any more.
    async fn settled(display: &GuestDisplay) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        while display.state().running {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A change of display as the guest is asked for it: waiting out Android's showing it.
    fn changed(command: &str) -> String {
        format!("{command} && {{ {SETTLED}; }}")
    }

    /// The changes of display the guest was asked for, without the questions in between.
    fn changes(engine: &FakeEngine) -> Vec<String> {
        shells(engine).into_iter().filter(|command| command != ASK).collect()
    }

    #[test]
    fn wm_output_is_read() {
        let size = "Physical size: 1080x2340\nOverride size: 540x1170";
        assert_eq!(parse_physical_size(size), Some(Size { width: 1080, height: 2340 }));
        assert_eq!(parse_override_size(size), Some(Size { width: 540, height: 1170 }));
        assert_eq!(parse_override_size("Physical size: 1080x2340"), None);
        assert_eq!(parse_physical_density("Physical density: 427\nOverride density: 240"), Some(427));
        assert_eq!(parse_physical_density("cmd: Can't find service: window"), None);
        assert_eq!(parse_physical_size("cmd: Can't find service: window"), None);
        assert!(has_booted("booted: 1\nPhysical size: 1080x2340"));
        assert!(!has_booted("booted:"));
        assert!(!has_booted("booted:\nPhysical size: 1080x2340"), "the next line's number is not an answer");
    }

    #[test]
    fn a_landscape_pane_gets_a_landscape_display_as_wide_as_the_panel_at_the_same_smallest_width() {
        // Measured: a 1300x834 pane, on the 1280 square that stands in for a 720x1280 phone.
        assert_eq!(size(2560, 1440).no_sharper_than(Some(720)), size(1280, 720));
        assert_eq!((size(600, 1440).no_sharper_than(Some(720)), size(2560, 1440).no_sharper_than(None)), (size(600, 1440), size(2560, 1440)));
        let display = resolve_display(size(1300, 834), PANEL, 427);
        assert_eq!((display.width, display.height), (1280, 820), "the pane's shape, no larger than the panel");
        let dp = |g: Geometry| f64::from(g.width.min(g.height)) * 160.0 / f64::from(g.density);
        assert!((dp(display) - 480.0).abs() < 2.0, "still a 480 dp phone: {display:?}");
    }

    #[test]
    fn a_pane_the_panel_holds_gets_a_display_of_its_own_pixels() {
        assert_eq!(resolve_display(size(723, 1009), PANEL, 427), Geometry { width: 722, height: 1008, density: 241 });
    }

    #[test]
    fn a_pane_past_the_widest_aspect_gets_the_widest_display_and_keeps_bars() {
        let display = resolve_display(size(1673, 655), PANEL, 427);
        assert_eq!((display.width, display.height), (1280, 532));
    }

    #[test]
    fn a_tiny_pane_still_gets_a_display_apps_fit_on() {
        let display = resolve_display(size(500, 300), PANEL, 427);
        assert_eq!((display.width, display.height), (500, 360));
        assert_eq!(display.density, MIN_DENSITY);
    }

    #[test]
    fn the_band_is_where_android_places_the_display() {
        // Measured on a 1440 square: `wm size 1440x810` reported physicalFrame=Rect(0, 315 - 1440, 1125).
        assert_eq!(band_of(size(1440, 1440), size(1440, 810)), Band { panel: size(1440, 1440), x: 0, y: 315, width: 1440, height: 810 });
        assert_eq!(band_of(PANEL, size(720, 1280)), Band { panel: PANEL, x: 280, y: 0, width: 720, height: 1280 });
        // A display smaller than the panel is scaled up to it, in whole pixels, as Android rounds.
        assert_eq!(band_of(PANEL, size(900, 560)), Band { panel: PANEL, x: 0, y: 242, width: 1280, height: 796 });
        assert!(band_of(PANEL, PANEL).is_whole_panel());
    }

    fn frame(width: u32, height: u32) -> Frame {
        let rgba: Vec<u8> = (0..width * height).flat_map(|i| [(i % width) as u8, (i / width) as u8, 0, 255]).collect();
        Frame::new(width, height, rgba.into(), 7)
    }

    /// The pixel at `x`, `y` of a frame made by [`frame`]: its own column and row.
    fn pixel(frame: &Frame, x: u32, y: u32) -> (u8, u8) {
        let rows = frame.rows().unwrap();
        let row = rows.iter().nth(y as usize).unwrap();
        (row[x as usize * 4], row[x as usize * 4 + 1])
    }

    #[test]
    fn a_frame_is_cut_down_to_the_band() {
        let panel = size(8, 8);
        let wide = crop(frame(8, 8), Band { panel, x: 0, y: 2, width: 8, height: 4 });
        assert_eq!((wide.width, wide.height, wide.rows().unwrap().iter().count(), wide.seq), (8, 4, 4, 7));
        assert_eq!(pixel(&wide, 0, 0), (0, 2), "its first row is the band's");

        let tall = crop(frame(8, 8), Band { panel, x: 3, y: 0, width: 2, height: 8 });
        assert_eq!((tall.width, tall.height, tall.rows().unwrap().iter().count()), (2, 8, 8));
        assert!(tall.rows().unwrap().iter().all(|row| row.len() == 2 * 4), "the last one too");
        assert_eq!((pixel(&tall, 1, 5), pixel(&tall, 1, 7)), ((4, 5), (4, 7)));
    }

    #[test]
    fn a_frame_that_is_not_the_bands_panel_is_left_as_it_came() {
        let band = Band { panel: size(8, 8), x: 0, y: 2, width: 8, height: 4 };
        assert_eq!(crop(frame(6, 6), band).height, 6, "a screenshot of the display, not of the panel");
        assert_eq!(crop(frame(8, 8), band_of(size(8, 8), size(8, 8))).height, 8);
    }

    #[test]
    fn a_screenshot_is_the_picture_that_is_drawn() {
        let saved = to_png(&crop(frame(8, 8), Band { panel: size(8, 8), x: 0, y: 2, width: 8, height: 4 })).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(saved)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (8, 4, png::ColorType::Rgb));
        assert_eq!(pixels[..6], [0, 2, 0, 1, 2, 0], "from the band's first row on");
    }

    #[tokio::test(start_paused = true)]
    async fn the_display_follows_the_pane_and_says_where_it_is() {
        let (engine, _) = guest(None);
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).expect("a first look").await.unwrap();
        assert_eq!(shells(&engine), [ASK, &changed("wm size 1280x820 && wm density 274"), ASK], "asked, changed, and looked at again");
        assert_eq!(display.band(), Some(Band { panel: PANEL, x: 0, y: 230, width: 1280, height: 820 }));
        assert_eq!(display.to_panel(10, 20), (10, 250), "a touch on the band lands where the band is");

        assert!(display.follow(Some(size(1300, 834))).is_none(), "the same pane again costs nothing");
        display.follow(Some(size(1290, 830))).unwrap().await.unwrap();
        assert_eq!(changes(&engine).len(), 1, "a few pixels are not worth a relayout");

        display.follow(Some(size(723, 1009))).unwrap().await.unwrap();
        assert_eq!(shells(&engine)[3..], [&changed("wm size 722x1008 && wm density 241"), ASK], "the panel is not asked again first");
        assert_eq!(display.band().map(|band| (band.x, band.width)), Some((182, 916)), "scaled up to the panel's height");
    }

    #[tokio::test(start_paused = true)]
    async fn android_turned_by_hand_stays_so_until_it_is_turned_back() {
        let (engine, android) = guest(None);
        let display = display(&engine);
        assert!(!display.turn(), "no pane yet");
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        let set = async || {
            settled(&display).await;
            android.lock().unwrap().set.clone().unwrap_or_default()
        };
        assert!(display.turn());
        assert_eq!(set().await, "820x1280", "upright in the wide pane, at the same density");
        assert_eq!(changes(&engine)[1..], [changed("wm size 820x1280 && wm density 274")]);
        display.follow(Some(size(1200, 834)));
        assert_eq!(set().await, "834x1200", "still upright when the pane is another size");
        display.follow(Some(size(834, 1300)));
        assert_eq!(set().await, "820x1280", "and it fills an upright pane");
        display.follow(Some(size(1300, 834)));
        assert_eq!(set().await, "820x1280");
        assert!(display.turn() && display.turn() && display.turn(), "three presses at once are one");
        assert_eq!(set().await, "1280x820", "turned back to the pane's shape");
        display.follow(Some(size(834, 1300)));
        assert_eq!(set().await, "820x1280", "which it follows again");
        display.turn();
        assert_eq!(set().await, "1280x820");
        display.forget();
        display.ensure().unwrap().await.unwrap();
        assert_eq!(set().await, "820x1280", "the next phone starts in the pane's shape");
        display.follow(None);
        assert_eq!(set().await, "", "the whole panel, for the emulator's own window");
        assert!(!display.turn(), "which has nothing to turn in");
    }

    /// A window as [`WATCH`] prints it on Android 14.
    fn window(covers: bool, asks: &str, visible: bool) -> String {
        let hist = "    * Hist  #0: ActivityRecord{dd68c23 u0 test.shapes/android.app.ListActivity t19}";
        format!("{hist}\n      mOccludesParent={covers}\n      requestedOrientation=SCREEN_ORIENTATION_{asks}\n      mVisibleRequested={visible} mVisible=true mClientVisible=true\n")
    }

    const TASK: &str = "  * Task{4730c3f #19 type=standard A=10155:test.shapes U=0 visible=true visibleRequested=true mode=fullscreen translucent=false sz=2}\n";

    #[test]
    fn the_topmost_window_that_covers_the_screen_decides_its_shape() {
        let (app, below) = (window(true, "SENSOR_PORTRAIT", true), window(true, "LANDSCAPE", false));
        assert_eq!(asked_shape(&format!("{TASK}{app}{below}")), Some(true));
        assert_eq!(asked_shape(&format!("{TASK}{}{TASK}{app}", window(false, "UNSPECIFIED", true))), Some(true), "a question over it");
        assert_eq!(asked_shape(&format!("{TASK}{}{app}", window(true, "NOSENSOR", true))), None, "one that works either way");
        assert_eq!(asked_shape(&format!("{TASK}{}{app}", window(true, "PORTRAIT", false))), Some(true), "one that is on its way out");
        assert_eq!(asked_shape(&format!("{TASK}{}{below}", window(true, "BEHIND", true))), Some(false), "one that takes the last one's");
        let small = TASK.replace("fullscreen", "pinned");
        assert_eq!(asked_shape(&format!("{small}{}{TASK}{app}", window(true, "LANDSCAPE", true))), Some(true), "a film in a corner");
        assert_eq!(asked_shape(&small.replace("pinned", "multi-window")), None);
        let old = "          mOccludesParent=true mOrientation=1\n          mVisibleRequested=true mVisible=true mClientVisible=true\n";
        assert_eq!(asked_shape(&format!("{TASK}{old}")), Some(true), "as Android 11 says it");
        assert_eq!(asked_shape(&format!("{TASK}{}", old.replace("mOrientation=1", "mOrientation=-1"))), None);
        assert_eq!(asked_shape(""), None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_app_that_only_works_upright_gets_an_upright_display_until_it_is_left() {
        let (_, android) = guest(None);
        let windows = Arc::new(Mutex::new(window(true, "PORTRAIT", true)));
        let (asked, shown) = (android.clone(), windows.clone());
        let engine = Arc::new(FakeEngine::new().answering(move |command| match command {
            WATCH => ok(&[TASK.trim_end(), shown.lock().unwrap().trim_end(), "."]),
            _ => answer(&asked, command),
        }));
        let display = display(&engine);
        let set = async || {
            settled(&display).await;
            android.lock().unwrap().set.clone().unwrap_or_default()
        };
        display.follow(Some(size(1300, 834)));
        assert_eq!(set().await, "820x1280");
        display.turn();
        assert_eq!(set().await, "820x1280", "it works in no other shape");
        *windows.lock().unwrap() = window(true, "UNSPECIFIED", true);
        display.ensure();
        assert_eq!(set().await, "1280x820", "the next app gets the whole pane, whatever was pressed before");
        let began = tokio::time::Instant::now();
        *windows.lock().unwrap() = window(true, "PORTRAIT", true);
        display.ensure();
        while changes(&engine).len() < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(began.elapsed() < SETTLE / 2, "at once, so the app starts in its shape: {:?}", began.elapsed());
        display.forget();
        assert_eq!(display.state().asked, None, "the next phone has its own apps");
    }

    #[tokio::test(start_paused = true)]
    async fn an_android_that_comes_back_is_left_in_the_shape_its_app_asks_for() {
        let (_, android) = guest(Some("820x1280"));
        let windows = [TASK, &window(true, "PORTRAIT", true)].concat();
        let asked = android.clone();
        let engine = Arc::new(FakeEngine::new().answering(move |command| {
            let mut answer = answer(&asked, command);
            if command == ASK {
                answer.stdout.extend(windows.lines().map(str::to_owned));
            }
            answer
        }));
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!((changes(&engine), display.state().asked), (vec![], Some(true)));
        // The user stops it, which the window hears of too.
        display.leave();
        assert!(display.follow(Some(size(1300, 834))).is_none(), "a guest that is being stopped is left alone");
        assert!(display.follow(Some(size(700, 834))).is_none());
        assert_eq!(shells(&engine), [ASK]);
        display.forget();
        display.follow(Some(size(1300, 834))).expect("the next one").await.unwrap();
        display.leave();
        display.ensure().expect("one that was seen running").await.unwrap();
        assert_eq!(shells(&engine), [ASK; 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_being_dragged_is_followed_once_it_stops() {
        let (engine, _) = guest(None);
        let display = display(&engine);
        let first = display.follow(Some(size(900, 700))).unwrap();
        for width in [1000, 1100, 1200] {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(display.follow(Some(size(width, 700))).is_none(), "work under way picks the change up");
        }
        first.await.unwrap();
        assert_eq!(changes(&engine), [changed("wm size 1200x700 && wm density 234")], "one relayout, for where the drag ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_resized_again_right_after_a_change_is_followed_at_once() {
        let (engine, _) = guest(None);
        let display = display(&engine);
        let began = tokio::time::Instant::now();
        let first = display.follow(Some(size(900, 700))).unwrap();
        tokio::time::sleep(SETTLE + Duration::from_millis(50)).await;
        assert!(display.follow(Some(size(1200, 700))).is_none());
        while changes(&engine).len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(began.elapsed() < SETTLE * 2 + KEPT / 2, "not held up by the look at the last one: {:?}", began.elapsed());
        first.await.unwrap();
        assert_eq!(display.band().map(|band| band.height), Some(746));
    }

    #[tokio::test(start_paused = true)]
    async fn each_move_of_the_band_is_told_so_a_still_screen_is_cut_again() {
        let (engine, _) = guest(Some("1280x820"));
        let moves = Arc::new(AtomicUsize::new(0));
        let count = moves.clone();
        let display = display(&engine).with_on_change(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        display.follow(Some(size(723, 1009))).unwrap().await.unwrap();
        assert_eq!(moves.load(Ordering::SeqCst), 2, "once when the guest said where Android was, once when it moved");
        display.follow(Some(size(723, 1000))).unwrap().await.unwrap();
        assert_eq!(moves.load(Ordering::SeqCst), 2, "not for a change that was not made");
    }

    #[tokio::test(start_paused = true)]
    async fn the_picture_is_held_while_android_shows_a_change_and_drawn_again_after() {
        let slot: Arc<Mutex<Option<GuestDisplay>>> = Arc::default();
        let held = Arc::new(Mutex::new(Vec::new()));
        let engine = {
            let (slot, held, (_, android)) = (slot.clone(), held.clone(), guest(None));
            Arc::new(FakeEngine::new().answering(move |command| {
                if command.starts_with("wm size ") {
                    held.lock().unwrap().push(slot.lock().unwrap().as_ref().is_some_and(GuestDisplay::holding));
                }
                answer(&android, command)
            }))
        };
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        let display = display(&engine).with_on_change(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        *slot.lock().unwrap() = Some(display.clone());
        assert!(!display.holding());
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(*held.lock().unwrap(), [true], "held while the guest changed and showed it");
        assert!(!display.holding(), "and drawn again once that was over");
        assert_eq!(told.load(Ordering::SeqCst), 2, "once for the panel, once when the change was over");
        slot.lock().unwrap().take();
    }

    #[tokio::test(start_paused = true)]
    async fn a_display_left_in_a_snapshot_is_where_android_is_until_it_changes() {
        let (engine, _) = guest(Some("1280x820"));
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(shells(&engine), [ASK], "already the pane's shape");
        assert_eq!(display.band().map(|band| band.y), Some(230));
    }

    /// It once got its whole panel back first, and the pane's shape a moment later.
    #[tokio::test(start_paused = true)]
    async fn an_app_that_has_just_opened_leaves_a_running_android_as_it_is() {
        let (engine, _) = guest(Some("1280x820"));
        let display = display(&engine);
        display.ensure().expect("it asks where Android is").await.unwrap();
        assert_eq!(display.band().map(|band| band.height), Some(820));
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(shells(&engine), [ASK], "the pane has the shape Android was left in: nothing to change");
    }

    #[tokio::test(start_paused = true)]
    async fn the_emulators_own_window_gets_the_whole_panel_back() {
        let (engine, _) = guest(Some("1280x820"));
        let display = display(&engine);
        display.follow(None).unwrap().await.unwrap();
        assert_eq!(shells(&engine), [ASK, &changed("wm size reset && wm density reset"), ASK]);
        assert_eq!(display.band().map(|band| band.is_whole_panel()), Some(true));
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_cropped_or_moved_until_the_guest_has_said_where_android_is() {
        let engine = Arc::new(FakeEngine::new().answering(|_| failed("device offline")));
        let display = display(&engine);
        assert_eq!(display.band(), None);
        assert_eq!(display.to_panel(3, 4), (3, 4));
        assert_eq!(display.crop(frame(8, 8)).height, 8);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        let asked = shells(&engine).len();
        assert!((180..=182).contains(&asked), "asked every second for 3 minutes, then stopped: {asked}");
        assert!(display.ensure().is_some(), "not done, so the next call tries again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_booting_guest_is_waited_for() {
        let (engine, android) = guest(None);
        android.lock().unwrap().booting = 2;
        display(&engine).follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(shells(&engine), [ASK, ASK, ASK, &changed("wm size 1280x820 && wm density 274"), ASK]);
    }

    /// Measured on Android 11, at the end of every boot from scratch. The app went on cutting the
    /// picture where it had put Android, so the status bar, the icons and the buttons were missing.
    #[tokio::test(start_paused = true)]
    async fn a_display_android_put_back_as_it_finished_booting_is_set_again() {
        let (engine, android) = guest(None);
        android.lock().unwrap().undoes = 1;
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        let change = changed("wm size 1280x820 && wm density 274");
        assert_eq!(shells(&engine), [ASK, &change, ASK, &change, ASK]);
        assert_eq!(display.band().map(|band| band.height), Some(820));
        assert!(display.ensure().is_none(), "and then it is done");
    }

    #[tokio::test(start_paused = true)]
    async fn a_guest_that_never_keeps_a_display_is_drawn_whole() {
        let (engine, android) = guest(None);
        android.lock().unwrap().undoes = usize::MAX;
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(changes(&engine).len(), TRIES as usize);
        assert_eq!(display.band().map(|band| band.is_whole_panel()), Some(true), "cut where Android is, not where it was told to be");
        assert!(display.ensure().is_none(), "not asked for over and over");
        display.follow(Some(size(723, 1009))).unwrap().await.unwrap();
        assert_eq!(changes(&engine).len(), 2 * TRIES as usize, "another shape gets its own tries");
    }

    #[tokio::test(start_paused = true)]
    async fn android_restarted_inside_the_emulator_gets_its_shape_again() {
        let (engine, android) = guest(None);
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        *android.lock().unwrap() = Android { booting: 5, set: None, undoes: 0 };
        let again = display.booting().expect("it is waited for");
        assert!(display.booting().is_none(), "once, however often it is seen booting");
        assert_eq!(display.band().map(|band| band.height), Some(820), "cut as before meanwhile");
        again.await.unwrap();
        assert_eq!(android.lock().unwrap().set.as_deref(), Some("1280x820"));
        assert!(display.ensure().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_size_is_tried_again() {
        let (_, android) = guest(None);
        let engine = Arc::new(FakeEngine::new().answering(move |command| match command {
            ASK => answer(&android, command),
            _ => failed("java.lang.SecurityException"),
        }));
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(display.band().map(|band| band.is_whole_panel()), Some(true), "Android is still on its whole panel");
        assert!(!display.holding(), "a refused change holds nothing back");
        assert!(display.ensure().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_guest_is_asked_afresh_and_work_for_the_last_one_does_not_answer_for_it() {
        let engine = Arc::new(FakeEngine::new().answering(|_| failed("device offline")));
        let display = display(&engine);
        let first = display.follow(Some(size(1300, 834))).unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        display.forget();
        let second = display.ensure().expect("the new guest does not wait on the old work");
        first.await.unwrap();
        assert!(display.state().running, "the old work ending did not clear the new one's flag");
        second.abort();
    }
}
