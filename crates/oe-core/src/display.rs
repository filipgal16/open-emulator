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
//! The display follows the pane for as long as the app draws it. Where the emulator's own window
//! shows the guest, there is nothing to crop, and the display goes back to the whole panel.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::download::MessageHandler;
use oe_engine::grpc::Frame;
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

/// How often a guest whose window manager is not up yet is asked again.
const POLL: Duration = Duration::from_secs(2);
/// How long a booting guest is waited for. Past this, the next call starts over.
const PATIENCE: Duration = Duration::from_secs(180);
/// How long the pane has to keep its size before the display follows it. Each change re-lays out
/// every app on the screen, so a window being dragged is followed once it stops.
const SETTLE: Duration = Duration::from_millis(250);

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

/// `frame` cut down to `band`, when it is the panel the band is on; otherwise as it came. A band
/// across the panel's whole width is a run of whole rows, so that is a view of the same bytes; a
/// band across its height is copied out row by row.
pub fn crop(frame: Frame, band: Band) -> Frame {
    let stride = frame.width as usize * 4;
    let fits = (frame.width, frame.height) == (band.panel.width, band.panel.height) && frame.rgba.len() == stride * frame.height as usize;
    if !fits || band.is_whole_panel() || band.width == 0 || band.height == 0 {
        return frame;
    }
    let (x, y, width, height) = (band.x as usize, band.y as usize, band.width as usize, band.height as usize);
    let rgba = if x == 0 && width == frame.width as usize {
        frame.rgba.slice(y * stride..(y + height) * stride)
    } else {
        let mut out = Vec::with_capacity(width * height * 4);
        for row in y..y + height {
            let start = row * stride + x * 4;
            out.extend_from_slice(&frame.rgba[start..start + width * 4]);
        }
        out.into()
    };
    Frame { width: band.width, height: band.height, rgba, seq: frame.seq }
}

#[derive(Default)]
struct State {
    /// Which guest this is. Bumped by [`GuestDisplay::forget`], so work still running for the last
    /// guest neither acts for the next one nor answers for it.
    guest: u64,
    /// Work is under way for `guest`.
    running: bool,
    /// The pane in device pixels, or `None` for the whole panel. Outlives the guest: the pane is
    /// still where it was when the next one starts.
    viewport: Option<Size>,
    /// Bumped whenever `viewport` changes, so work under way sees that it is out of date.
    wanted: u64,
    /// `wanted` as last carried out for `guest`.
    done: Option<u64>,
    /// The panel and its density, once the guest's window manager has said.
    panel: Option<(Size, u32)>,
    /// The display the guest shows now: an override, or the panel itself.
    shown: Option<Size>,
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

    /// A guest is about to start, or has stopped: the next one is asked afresh.
    pub fn forget(&self) {
        let mut state = self.state();
        state.guest += 1;
        state.running = false;
        state.done = None;
        state.panel = None;
        state.shown = None;
        state.holding = false;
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
            if state.viewport != viewport {
                state.viewport = viewport;
                state.wanted += 1;
            }
        }
        self.ensure()
    }

    /// Brings the running guest's display in line with the pane, in the background: cheap to call
    /// every time a booted guest is seen, as nothing starts once it is. The handle is for tests to
    /// wait on; `None` means there was nothing to start.
    pub fn ensure(&self) -> Option<tokio::task::JoinHandle<()>> {
        let guest = {
            let mut state = self.state();
            if state.running || state.done == Some(state.wanted) {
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
        let known = self.state().panel;
        let (panel, density) = match known {
            Some(known) => known,
            None => self.read_panel(guest).await?,
        };
        loop {
            let wanted = self.state().wanted;
            tokio::time::sleep(SETTLE).await;
            let (viewport, shown) = {
                let state = self.state();
                if state.guest != guest {
                    return None;
                }
                if state.wanted != wanted {
                    continue;
                }
                (state.viewport, state.shown.unwrap_or(panel))
            };
            // Size and density in one command, so a guest never keeps one without the other: a
            // failure leaves both to the next call.
            match viewport {
                Some(viewport) => {
                    let next = resolve_display(viewport, panel, density);
                    if worth_applying(shown, next) {
                        let command = format!("wm size {}x{} && wm density {}", next.width, next.height, next.density);
                        self.change(guest, &command, Size { width: next.width, height: next.height }).await?;
                        self.log(&format!(
                            "[display] Android at {}x{}, {} dpi, for a {}x{} pane",
                            next.width, next.height, next.density, viewport.width, viewport.height
                        ));
                    }
                }
                None if shown != panel => {
                    self.change(guest, "wm size reset && wm density reset", panel).await?;
                    self.log(&format!("[display] Android back at its whole {}x{} panel", panel.width, panel.height));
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

    /// Waits for the guest's window manager, which answers only a while after the emulator process
    /// appears on a cold boot, then notes the panel, its density and the display shown on it: an
    /// override left by the last session's pane, in a snapshot, is where Android is until it is
    /// changed.
    async fn read_panel(&self, guest: u64) -> Option<(Size, u32)> {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        let size = loop {
            if !self.is_current(guest) {
                return None;
            }
            let answer = self.client.shell("wm size", no_log(), None).await.stdout.join("\n");
            if parse_physical_size(&answer).is_some() {
                break answer;
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(POLL).await;
        };
        let density = self.client.shell("wm density", no_log(), None).await.stdout.join("\n");
        let panel = parse_physical_size(&size)?;
        let Some(density) = parse_physical_density(&density) else {
            self.log("[display] wm density gave no physical density; trying again next time the screen shows");
            return None;
        };
        {
            let mut state = self.state();
            if state.guest != guest {
                return None;
            }
            state.panel = Some((panel, density));
        }
        self.show(guest, parse_override_size(&size).unwrap_or(panel))?;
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

    fn square_guest(left_over: Option<&'static str>) -> Arc<FakeEngine> {
        Arc::new(FakeEngine::new().answering(move |command| match command {
            "wm size" => match left_over {
                Some(line) => ok(&["Physical size: 1280x1280", line]),
                None => ok(&["Physical size: 1280x1280"]),
            },
            "wm density" => ok(&["Physical density: 427"]),
            _ => ok(&[]),
        }))
    }

    fn display(engine: &Arc<FakeEngine>) -> GuestDisplay {
        GuestDisplay::new(OpenEmuClient::new(engine.clone()))
    }

    fn shells(engine: &FakeEngine) -> Vec<String> {
        engine.shells.lock().unwrap().clone()
    }

    /// A change of display as the guest is asked for it: waiting out Android's showing it.
    fn changed(command: &str) -> String {
        format!("{command} && {{ {SETTLED}; }}")
    }

    fn strings<const N: usize>(commands: [&str; N]) -> Vec<String> {
        commands.iter().map(|command| command.to_string()).collect()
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
    }

    #[test]
    fn a_landscape_pane_gets_a_landscape_display_as_wide_as_the_panel_at_the_same_smallest_width() {
        // Measured: a 1300x834 pane, on the 1280 square that stands in for a 720x1280 phone.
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
        Frame { width, height, rgba: rgba.into(), seq: 7 }
    }

    /// The pixel at `x`, `y` of a frame made by [`frame`]: its own column and row.
    fn pixel(frame: &Frame, x: u32, y: u32) -> (u8, u8) {
        let at = ((y * frame.width + x) * 4) as usize;
        (frame.rgba[at], frame.rgba[at + 1])
    }

    #[test]
    fn a_frame_is_cut_down_to_the_band() {
        let panel = size(8, 8);
        let wide = crop(frame(8, 8), Band { panel, x: 0, y: 2, width: 8, height: 4 });
        assert_eq!((wide.width, wide.height, wide.rgba.len(), wide.seq), (8, 4, 8 * 4 * 4, 7));
        assert_eq!(pixel(&wide, 0, 0), (0, 2), "its first row is the band's");

        let tall = crop(frame(8, 8), Band { panel, x: 3, y: 0, width: 2, height: 8 });
        assert_eq!((tall.width, tall.height, tall.rgba.len()), (2, 8, 2 * 8 * 4));
        assert_eq!(pixel(&tall, 1, 5), (4, 5));
    }

    #[test]
    fn a_frame_that_is_not_the_bands_panel_is_left_as_it_came() {
        let band = Band { panel: size(8, 8), x: 0, y: 2, width: 8, height: 4 };
        assert_eq!(crop(frame(6, 6), band).height, 6, "a screenshot of the display, not of the panel");
        assert_eq!(crop(frame(8, 8), band_of(size(8, 8), size(8, 8))).height, 8);
    }

    #[tokio::test(start_paused = true)]
    async fn the_display_follows_the_pane_and_says_where_it_is() {
        let engine = square_guest(None);
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).expect("a first look").await.unwrap();
        assert_eq!(shells(&engine), [strings(["wm size", "wm density"]), vec![changed("wm size 1280x820 && wm density 274")]].concat());
        assert_eq!(display.band(), Some(Band { panel: PANEL, x: 0, y: 230, width: 1280, height: 820 }));
        assert_eq!(display.to_panel(10, 20), (10, 250), "a touch on the band lands where the band is");

        assert!(display.follow(Some(size(1300, 834))).is_none(), "the same pane again costs nothing");
        display.follow(Some(size(1290, 830))).unwrap().await.unwrap();
        assert_eq!(shells(&engine).len(), 3, "a few pixels are not worth a relayout");

        display.follow(Some(size(723, 1009))).unwrap().await.unwrap();
        assert_eq!(shells(&engine)[3..], [changed("wm size 722x1008 && wm density 241")], "the panel is not asked again");
        assert_eq!(display.band().map(|band| (band.x, band.width)), Some((182, 916)), "scaled up to the panel's height");
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_being_dragged_is_followed_once_it_stops() {
        let engine = square_guest(None);
        let display = display(&engine);
        let first = display.follow(Some(size(900, 700))).unwrap();
        for width in [1000, 1100, 1200] {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(display.follow(Some(size(width, 700))).is_none(), "work under way picks the change up");
        }
        first.await.unwrap();
        let sized: Vec<String> = shells(&engine).into_iter().filter(|c| c.starts_with("wm size ")).collect();
        assert_eq!(sized, [changed("wm size 1200x700 && wm density 234")], "one relayout, for where the drag ended");
    }

    #[tokio::test(start_paused = true)]
    async fn each_move_of_the_band_is_told_so_a_still_screen_is_cut_again() {
        let engine = square_guest(Some("Override size: 1280x820"));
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
            let (slot, held) = (slot.clone(), held.clone());
            Arc::new(FakeEngine::new().answering(move |command| {
                if command.starts_with("wm size ") {
                    held.lock().unwrap().push(slot.lock().unwrap().as_ref().is_some_and(GuestDisplay::holding));
                }
                match command {
                    "wm size" => ok(&["Physical size: 1280x1280"]),
                    "wm density" => ok(&["Physical density: 427"]),
                    _ => ok(&[]),
                }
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
        let engine = square_guest(Some("Override size: 1280x820"));
        let display = display(&engine);
        display.follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(shells(&engine), ["wm size", "wm density"], "already the pane's shape");
        assert_eq!(display.band().map(|band| band.y), Some(230));
    }

    #[tokio::test(start_paused = true)]
    async fn the_emulators_own_window_gets_the_whole_panel_back() {
        let engine = square_guest(Some("Override size: 1280x820"));
        let display = display(&engine);
        display.follow(None).unwrap().await.unwrap();
        assert_eq!(shells(&engine), [strings(["wm size", "wm density"]), vec![changed("wm size reset && wm density reset")]].concat());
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
        assert!((90..=92).contains(&asked), "asked every 2 s for 3 minutes, then stopped: {asked}");
        assert!(display.ensure().is_some(), "not done, so the next call tries again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_booting_guest_is_waited_for() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let engine = Arc::new(FakeEngine::new().answering(move |command| match command {
            "wm size" if count.fetch_add(1, Ordering::SeqCst) < 2 => failed("cmd: Can't find service: window"),
            "wm size" => ok(&["Physical size: 1280x1280"]),
            "wm density" => ok(&["Physical density: 427"]),
            _ => ok(&[]),
        }));
        display(&engine).follow(Some(size(1300, 834))).unwrap().await.unwrap();
        assert_eq!(shells(&engine), [strings(["wm size", "wm size", "wm size", "wm density"]), vec![changed("wm size 1280x820 && wm density 274")]].concat());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_size_is_tried_again() {
        let engine = Arc::new(FakeEngine::new().answering(|command| match command {
            "wm size" => ok(&["Physical size: 1280x1280"]),
            "wm density" => ok(&["Physical density: 427"]),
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
