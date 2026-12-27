//! A gamepad on this PC, as Windows knows the Xbox kind, which most others can act as.

/// What is pressed and pushed on a gamepad now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PadState {
    /// Windows' own bits: see [`BUTTONS`].
    pub buttons: u16,
    /// From 0 to 255.
    pub triggers: (u8, u8),
    /// From -32768 to 32767, right and up.
    pub left: (i16, i16),
    pub right: (i16, i16),
}

/// The bit of each button, and the name it has in key maps.
pub const BUTTONS: [(u16, &str); 14] = [
    (0x1000, "PadA"),
    (0x2000, "PadB"),
    (0x4000, "PadX"),
    (0x8000, "PadY"),
    (0x0100, "PadLB"),
    (0x0200, "PadRB"),
    (0x0020, "PadBack"),
    (0x0010, "PadStart"),
    (0x0040, "PadL3"),
    (0x0080, "PadR3"),
    (0x0001, "PadUp"),
    (0x0002, "PadDown"),
    (0x0004, "PadLeft"),
    (0x0008, "PadRight"),
];

#[cfg(windows)]
pub use watch::PadWatch;

#[cfg(windows)]
mod watch {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};

    use super::PadState;

    /// How often a gamepad is looked at. Without one, only now and then whether there is one yet.
    const LOOK: Duration = Duration::from_millis(8);
    const LOOK_FOR_ONE: Duration = Duration::from_secs(2);

    fn read(slot: u32) -> Option<PadState> {
        let mut state = XINPUT_STATE::default();
        // SAFETY: `state` is a place for the answer.
        (unsafe { XInputGetState(slot, &raw mut state) } == 0).then(|| {
            let pad = state.Gamepad;
            PadState {
                buttons: pad.wButtons,
                triggers: (pad.bLeftTrigger, pad.bRightTrigger),
                left: (pad.sThumbLX, pad.sThumbLY),
                right: (pad.sThumbRX, pad.sThumbRY),
            }
        })
    }

    /// Watches the first gamepad there is, for as long as this is held.
    pub struct PadWatch {
        over: Arc<AtomicBool>,
        task: Option<JoinHandle<()>>,
    }

    impl PadWatch {
        /// Hands `look` the gamepad as it is, again and again, with the time since the last one, from
        /// a thread of its own; `None` once when it is gone, or not there to begin with.
        pub fn start(look: impl Fn(Option<PadState>, Duration) + Send + 'static) -> Option<PadWatch> {
            let over = Arc::new(AtomicBool::new(false));
            let until = over.clone();
            let task = std::thread::Builder::new()
                .name("gamepad".into())
                .spawn(move || {
                    let mut found: Option<u32> = None;
                    let mut last = Instant::now();
                    // It may have been there the last time that anybody watched.
                    let mut is_first = true;
                    while !until.load(Ordering::Relaxed) {
                        let (slot, pad) = match found {
                            Some(slot) => (slot, read(slot)),
                            None => match (0..4).find_map(|slot| read(slot).map(|pad| (slot, pad))) {
                                Some((slot, pad)) => (slot, Some(pad)),
                                None => {
                                    if std::mem::take(&mut is_first) {
                                        look(None, Duration::ZERO);
                                    }
                                    std::thread::park_timeout(LOOK_FOR_ONE);
                                    continue;
                                }
                            },
                        };
                        is_first = false;
                        found = pad.is_some().then_some(slot);
                        look(pad, last.elapsed());
                        last = Instant::now();
                        std::thread::park_timeout(LOOK);
                    }
                })
                .ok()?;
            Some(PadWatch { over, task: Some(task) })
        }
    }

    impl Drop for PadWatch {
        fn drop(&mut self) {
            self.over.store(true, Ordering::Relaxed);
            if let Some(task) = self.task.take() {
                task.thread().unpark();
                // So `look` is not called any more after this.
                let _ = task.join();
            }
        }
    }
}
