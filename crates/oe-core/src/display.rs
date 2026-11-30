//! Android's display, kept at its own panel.
//!
//! The app draws the emulator's framebuffer, and that framebuffer is the AVD's panel: `hw.lcd.*`
//! in its config, fixed while the guest runs (the emulator's gRPC service cannot resize the
//! primary display). A `wm size` override inside the guest does not change it. SurfaceFlinger
//! letterboxes the overridden display inside the panel instead, so Android shows as a small strip
//! in a black frame, and the strip is all that grows with the window. With no override, every
//! frame is all Android, and the device pane scales it to fit.
//!
//! Earlier versions did set `wm size` and `wm density` to follow the window (the Electron app,
//! and this one while it still embedded the emulator's own window), and a guest's quick-boot
//! snapshot keeps whatever was set when it was saved. [`GuestDisplay::restore_panel`] clears such
//! an override once per guest. A density override on its own is left alone: that is Android's own
//! Settings > Display size, the user's choice, not ours.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::download::MessageHandler;
use oe_engine::no_log;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// How often a guest whose window manager is not up yet is asked again.
const POLL: Duration = Duration::from_secs(2);
/// How long a booting guest is waited for. Past this, the next call starts over.
const PATIENCE: Duration = Duration::from_secs(180);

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

/// What the display is forced to instead, from `wm size`'s `Override size: 540x1170` line, if
/// anything.
pub fn parse_override_size(stdout: &str) -> Option<Size> {
    size_after(stdout, "Override size:")
}

/// Whether `wm density` reports an `Override density:` line.
pub fn has_density_override(stdout: &str) -> bool {
    number_after(stdout, "Override density:").is_some()
}

#[derive(Default)]
struct State {
    /// Which guest this is. Bumped by [`GuestDisplay::forget`], so a check still running for the
    /// last guest neither acts for the next one nor answers for it.
    guest: u64,
    /// A check is under way for `guest`.
    checking: bool,
    /// `guest` shows its whole panel: an override was cleared, or there never was one.
    settled: bool,
}

/// Clears a display size a previous version left in the guest, once per guest.
#[derive(Clone)]
pub struct GuestDisplay {
    client: OpenEmuClient,
    state: Arc<Mutex<State>>,
    on_log: Option<MessageHandler>,
}

impl GuestDisplay {
    pub fn new(client: OpenEmuClient) -> GuestDisplay {
        GuestDisplay { client, state: Arc::default(), on_log: None }
    }

    pub fn with_log(mut self, on_log: MessageHandler) -> GuestDisplay {
        self.on_log = Some(on_log);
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

    /// A guest is about to start, or has stopped: the next one is checked afresh.
    pub fn forget(&self) {
        let mut state = self.state();
        state.guest += 1;
        state.checking = false;
        state.settled = false;
    }

    /// Makes sure the running guest shows its whole panel: in the background, once per guest, and
    /// cheap to call every time the screen is shown. It waits for the guest's window manager, then
    /// clears a display size left behind by an earlier version. The handle is for tests to wait
    /// on; `None` means there was nothing to start.
    pub fn restore_panel(&self) -> Option<tokio::task::JoinHandle<()>> {
        let guest = {
            let mut state = self.state();
            if state.checking || state.settled {
                return None;
            }
            state.checking = true;
            state.guest
        };
        let display = self.clone();
        Some(tokio::spawn(async move {
            let settled = display.check(guest).await;
            let mut state = display.state();
            if state.guest == guest {
                state.checking = false;
                state.settled = settled;
            }
        }))
    }

    fn is_current(&self, guest: u64) -> bool {
        self.state().guest == guest
    }

    /// True once `guest` shows its whole panel. False leaves it to the next call: the guest never
    /// answered, went away, or refused the reset.
    async fn check(&self, guest: u64) -> bool {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        // `wm` answers with the panel only once the window manager is up, which on a cold boot is
        // a while after the emulator process appears.
        let size = loop {
            if !self.is_current(guest) {
                return false;
            }
            let answer = self.client.shell("wm size", no_log(), None).await.stdout.join("\n");
            if parse_physical_size(&answer).is_some() {
                break answer;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(POLL).await;
        };
        let (Some(panel), Some(forced)) = (parse_physical_size(&size), parse_override_size(&size)) else {
            return true;
        };
        // The versions that forced the size forced the density with it; a density override is
        // only ours to clear when it came with one.
        let density = self.client.shell("wm density", no_log(), None).await.stdout.join("\n");
        let mut commands = vec!["wm size reset"];
        if has_density_override(&density) {
            commands.push("wm density reset");
        }
        for command in commands {
            if !self.is_current(guest) {
                return false;
            }
            if !self.client.shell(command, no_log(), None).await.success() {
                self.log(&format!("[display] {command} failed; trying again next time the screen shows"));
                return false;
            }
        }
        self.log(&format!(
            "[display] cleared a {}x{} display size an earlier version left in this guest: Android fills its {}x{} panel again",
            forced.width, forced.height, panel.width, panel.height
        ));
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oe_engine::testing::{failed, ok, FakeEngine};

    use super::*;

    const LEFT_OVER: [&str; 2] = ["Physical size: 720x1280", "Override size: 1302x848"];
    const LEFT_OVER_DENSITY: [&str; 2] = ["Physical density: 240", "Override density: 283"];

    fn display(engine: &Arc<FakeEngine>) -> GuestDisplay {
        GuestDisplay::new(OpenEmuClient::new(engine.clone()))
    }

    fn shells(engine: &FakeEngine) -> Vec<String> {
        engine.shells.lock().unwrap().clone()
    }

    #[test]
    fn wm_output_is_read() {
        let size = "Physical size: 1080x2340\nOverride size: 540x1170";
        assert_eq!(parse_physical_size(size), Some(Size { width: 1080, height: 2340 }));
        assert_eq!(parse_override_size(size), Some(Size { width: 540, height: 1170 }));
        assert_eq!(parse_override_size("Physical size: 1080x2340"), None);
        assert!(has_density_override("Physical density: 440\nOverride density: 220"));
        assert!(!has_density_override("Physical density: 440"));
        assert_eq!(parse_physical_size("cmd: Can't find service: window"), None);
    }

    #[tokio::test]
    async fn a_left_over_size_is_cleared_once_per_guest() {
        let engine = Arc::new(FakeEngine::new().answering(|command| match command {
            "wm size" => ok(&LEFT_OVER),
            "wm density" => ok(&LEFT_OVER_DENSITY),
            _ => ok(&[]),
        }));
        let display = display(&engine);
        display.restore_panel().expect("a first check").await.unwrap();
        assert_eq!(shells(&engine), ["wm size", "wm density", "wm size reset", "wm density reset"]);
        assert!(display.restore_panel().is_none(), "settled: showing the screen again costs nothing");

        display.forget();
        display.restore_panel().expect("the next guest is checked afresh").await.unwrap();
        assert_eq!(shells(&engine).len(), 8);
    }

    #[tokio::test]
    async fn a_guest_at_its_panel_is_left_alone_and_so_is_androids_own_display_size() {
        let engine = Arc::new(FakeEngine::new().answering(|command| match command {
            "wm size" => ok(&["Physical size: 720x1280"]),
            "wm density" => ok(&LEFT_OVER_DENSITY),
            _ => ok(&[]),
        }));
        let display = display(&engine);
        display.restore_panel().unwrap().await.unwrap();
        assert_eq!(shells(&engine), ["wm size"], "no reset, so no relayout, and a density-only override is the user's");
        assert!(display.restore_panel().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_booting_guest_is_waited_for() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let engine = Arc::new(FakeEngine::new().answering(move |command| match command {
            "wm size" if count.fetch_add(1, Ordering::SeqCst) < 2 => failed("cmd: Can't find service: window"),
            "wm size" => ok(&LEFT_OVER),
            _ => ok(&[]),
        }));
        display(&engine).restore_panel().unwrap().await.unwrap();
        assert_eq!(shells(&engine), ["wm size", "wm size", "wm size", "wm density", "wm size reset"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_guest_that_never_answers_is_given_up_on_until_the_next_call() {
        let engine = Arc::new(FakeEngine::new().answering(|_| failed("device offline")));
        let display = display(&engine);
        display.restore_panel().unwrap().await.unwrap();
        let asked = shells(&engine).len();
        assert!((90..=92).contains(&asked), "asked every 2 s for 3 minutes, then stopped: {asked}");
        assert!(display.restore_panel().is_some(), "not settled, so the next call tries again");
    }

    #[tokio::test]
    async fn a_refused_reset_is_tried_again() {
        let engine = Arc::new(FakeEngine::new().answering(|command| match command {
            "wm size" => ok(&LEFT_OVER),
            "wm size reset" => failed("java.lang.SecurityException"),
            _ => ok(&[]),
        }));
        let display = display(&engine);
        display.restore_panel().unwrap().await.unwrap();
        assert!(display.restore_panel().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_for_a_guest_that_went_away_neither_acts_nor_answers_for_the_next() {
        let engine = Arc::new(FakeEngine::new().answering(|_| failed("device offline")));
        let display = display(&engine);
        let first = display.restore_panel().unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        display.forget();
        let second = display.restore_panel().expect("the new guest does not wait on the old check");
        first.await.unwrap();
        assert!(display.state().checking, "the old check ending did not clear the new one's flag");
        second.abort();
    }
}
