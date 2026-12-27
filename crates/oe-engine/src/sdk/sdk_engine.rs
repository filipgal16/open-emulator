//! Google's SDK emulator, as a native Windows process.
//!
//! This is the port of `android/bin/open-emu` and `android/lib/common.sh`, by way of the Electron
//! app's `sdk-engine.ts`. What it inherits is the set of behaviours that were arrived at by
//! failing: the warm path that does not reboot a running guest, the one cold boot that follows a
//! restore that hung, per-AVD state, and a stop that waits while the emulator saves its snapshot.

use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use oe_formats::builder::{build_rom, read_manifest, rom_key_dir, rom_paths, rom_state, BuildOptions};
use oe_formats::bytes::{js_is_space, split_lines};
use oe_formats::recipe::RomRecipe;
use oe_formats::saved_machine::put_back_lost_interrupts;
use oe_formats::time::now_iso8601;
use tokio::process::Child;

use crate::engine::BoxFuture;
use crate::env_file::{load_device, load_profile, DeviceIdentity, GuestProfile};
use crate::host::{tune_for_host, GuestTuning, HostFacts, TuningOverrides};
use crate::input::text_command;
use crate::layout::{avd_dir, avd_state, snapshot_dir, system_image_path, SdkLayout};
use crate::process::{spawn_detached, DetachedProcess, ProcessRunner, RunOptions};
use crate::quote::posix_quote;
use crate::rom_profile::{recipe_for_profile, rom_params};
use crate::sdk::adb::Adb;
use crate::sdk::adb_wire::ShellSession;
use crate::sdk::avd::{avd_exists, create_avd, sync_advanced_features, CreateAvdInput};
use crate::sdk::avd_config::{apply_avd_config, avd_config_overrides, emulator_args, AvdConfigInput, EmulatorArgsInput};
use crate::sdk::find_process::{find_qemu_pids, find_qemu_pids_blocking, is_emulator_process};
use crate::sdk::{open_vmm, running};
use crate::sdk::provision::{provision_guest, ProvisionInput, QUICK_BOOT_SNAPSHOT};
use crate::{err, fail, CommandResult, LogHandler, LogStream, Result};

mod own;

/// Quick Boot's own snapshot name.
///
/// Not a name of our choosing: this is the one the emulator writes on a clean exit and restores on
/// the next start. A custom name saved through `adb emu avd snapshot save` and passed back as
/// `-snapshot <name>` is silently ignored by this emulator, which is why warm starts used to cost a
/// full cold boot.
const SNAPSHOT: &str = QUICK_BOOT_SNAPSHOT;

/// How long a guest asked to quit is given before it is ended.
const EXIT_GRACE: Duration = Duration::from_secs(30);
/// The same for one that hung while it was being restored, and so has nothing to lose.
const HUNG_EXIT_GRACE: Duration = Duration::from_secs(8);

/// How long "no QEMU is running" is believed. With no emulator running at all, a status poll every
/// few seconds would otherwise query the process list every few seconds.
const NOT_FOUND_FOR: Duration = Duration::from_secs(5);

const DEVICE_POLL: Duration = Duration::from_millis(1000);
/// How long a guest found running is given to answer adb before it is adopted: one restored from
/// its snapshot a moment ago may not be listed yet.
const ADOPT_WAIT: Duration = Duration::from_secs(60);
/// How long a restore is given to show its device in adb, and how long that device is then given to
/// answer. One that works takes about four seconds for both, but took 24 with its files not in
/// Windows' cache. One that hangs, although the emulator says the snapshot loaded, never shows it,
/// or comes back frozen and never answers. That is rare now that [`SdkEngine::mend_snapshot`] looks
/// first, so the wait is long: given up on too early, a slow PC would boot from scratch every time.
const RESTORE_WAIT: Duration = Duration::from_secs(120);
/// The same for a boot from scratch. Generous, because a first boot from a slow disk is slow: from
/// a USB stick it took eight minutes to boot fully, and giving up at five left a guest that was
/// about to finish.
const COLD_WAIT: Duration = Duration::from_secs(600);
const BOOT_POLL: Duration = Duration::from_millis(500);
/// Past this, a start meant to restore the snapshot was a boot from scratch, whatever it says.
const RESTORE_EXPECTED: Duration = Duration::from_secs(20);

/// A setting read at the moment it is needed, so changing it in Settings does not need a restart.
pub type Live<T> = Arc<dyn Fn() -> T + Send + Sync>;

/// What the user asked for in Settings. `None` means "decide from this machine": the measured
/// default, or the profile's own hint.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Performance {
    pub cores: Option<f64>,
    pub ram_mb: Option<f64>,
}

pub struct SdkEngineOptions {
    pub layout: SdkLayout,
    /// The tree holding `profiles/`, `devices/` and `config/`.
    pub android_root: PathBuf,
    pub profile: Option<String>,
    /// Which device identity the guest reports as.
    pub device: Option<Live<String>>,
    pub performance: Option<Live<Performance>>,
    /// The user's interface size, as a panel density. `None` keeps the device's own.
    pub density: Option<Live<Option<u32>>>,
    /// Whether a hypervisor the emulator can use is available. Decides accel and renderer.
    pub accelerated: Live<bool>,
    /// Resolves once `accelerated` can be believed. A start waits for it: until the machine has
    /// been asked, `accelerated` can only say no, and a start that believed it ran Android without
    /// acceleration and threw its snapshot away as belonging to other hardware. `None` means it
    /// can always be believed.
    pub acceleration_known: Option<Live<BoxFuture<'static, ()>>>,
    /// False forces `-no-window`; true lets the emulator paint a window we can embed.
    pub windowed: bool,
    /// True shows the emulator's own window, toolbar and all. False, the default, runs it with no
    /// window and its screen served over gRPC, for the app to draw Android itself.
    pub own_window: Option<Live<bool>>,
    /// True runs Android on our own machine, `open-vmm`, where that can. It counts from the next start.
    pub own_machine: Option<Live<bool>>,
    pub on_log: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

/// Drives one emulator. Cheap to clone: every clone is the same engine.
#[derive(Clone)]
pub struct SdkEngine {
    shared: Arc<Shared>,
}

struct Shared {
    options: SdkEngineOptions,
    adb: Adb,
    state: Mutex<State>,
    /// The guest shell input events are written into, and the serial it belongs to.
    input: tokio::sync::Mutex<Option<(String, ShellSession)>>,
}

#[derive(Default)]
struct State {
    /// The launcher this process started, while it has one.
    emulator: Option<Child>,
    emulator_pid: Option<u32>,
    serial: Option<String>,
    profile_name: Option<String>,
    not_found_until: Option<Instant>,
    /// Set while provisioning, so a start inside it that detects a ROM change does not provision
    /// a second time on its own.
    provisioning: bool,
}

/// What one attempt at a start came to.
enum Attempt {
    Done(CommandResult),
    /// The restore came to nothing and its snapshot is gone: boot again, from scratch.
    RetryCold,
}

/// A machine that has just been started, and may be about to boot.
struct Launch {
    began: Instant,
    process: DetachedProcess,
    /// Whether it is meant to come back from its snapshot.
    restoring: bool,
    /// Why Android has to be prepared once it is up, if it has to be.
    provisioning_due: Option<&'static str>,
    said: Arc<Mutex<Said>>,
}

/// Where a running phone's picture comes from, and where its input goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Channel {
    /// The gRPC service of Google's emulator.
    Grpc { port: u16, token: Option<String> },
    /// Our own machine, by its name.
    Own(String),
}

/// Where adb keeps the public half of its key, once it has run.
fn adb_key() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".android").join("adbkey.pub"))
}

/// What the emulator has said that a start acts on, or explains itself with.
#[derive(Default)]
struct Said {
    /// It would not load the snapshot.
    refused_snapshot: bool,
    /// The last thing it logged as an error.
    error: Option<String>,
}

impl SdkEngine {
    pub fn new(options: SdkEngineOptions) -> SdkEngine {
        let adb = Adb::new(options.layout.adb.clone(), Arc::new(ProcessRunner::new()));
        SdkEngine::with_adb(options, adb)
    }

    fn with_adb(options: SdkEngineOptions, adb: Adb) -> SdkEngine {
        let state = State { profile_name: options.profile.clone(), ..State::default() };
        let input = tokio::sync::Mutex::new(None);
        SdkEngine { shared: Arc::new(Shared { options, adb, state: Mutex::new(state), input }) }
    }

    pub fn layout(&self) -> &SdkLayout {
        &self.shared.options.layout
    }

    pub fn adb(&self) -> &Adb {
        &self.shared.adb
    }

    /// One shell to cross: adb takes argv directly, so only the guest's `sh` re-parses. Quoting
    /// twice here would leave the outer quotes inside the value.
    pub fn quote_guest_arg(&self, value: &str) -> String {
        posix_quote(value)
    }

    pub fn set_profile(&self, profile: Option<String>) {
        let mut state = self.state();
        state.profile_name = profile;
        // The serial belongs to whichever guest was running; it means nothing for a different AVD,
        // and nor does the input channel open to it.
        state.serial = None;
        if let Ok(mut input) = self.shared.input.try_lock() {
            *input = None;
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn log(&self, message: &str) {
        if let Some(on_log) = &self.shared.options.on_log {
            on_log(&format!("[sdk] {message}"));
        }
    }

    // ── Configuration ────────────────────────────────────────────────────────────────────────

    /// The profile that commands go to. The phone it names is the one on the machine that runs it: Google's
    /// emulator and [our own](own) keep their phones apart.
    pub fn profile(&self) -> Result<GuestProfile> {
        let name = self.state().profile_name.clone();
        let mut profile = load_profile(&self.shared.options.android_root, name.as_deref().unwrap_or("openemu"))?;
        profile.avd_name = self.phone_name(&profile);
        Ok(profile)
    }

    /// The identity the guest reports as, with the user's interface size laid over its panel.
    ///
    /// The density is the one part of the panel worth exposing. The pixels are the device's own
    /// (the app scales the whole panel to fit its window), and what is left is how many of them a
    /// button takes, which is what a person means by "make everything bigger".
    pub fn device(&self) -> Result<DeviceIdentity> {
        let options = &self.shared.options;
        let name = options.device.as_ref().map_or_else(|| "generic".to_owned(), |device| device());
        let mut device = load_device(&options.android_root, &name)?;
        if let Some(density) = options.density.as_ref().and_then(|density| density()) {
            device.lcd_density = Some(density);
        }
        Ok(device)
    }

    fn host_facts(&self) -> HostFacts {
        let options = &self.shared.options;
        HostFacts {
            cpus: std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX)),
            total_ram_mb: total_ram_mb(),
            accelerated: (options.accelerated)(),
            has_window: options.windowed,
        }
    }

    /// What a start of this profile gives the guest.
    ///
    /// Public because setup builds the ROM before there is any start, and a ROM that rewrites the
    /// ARM translator's cpuinfo has to be told the very core count this hands `hw.cpu.ncore`;
    /// deriving it anywhere else could disagree.
    ///
    /// Three voices, in order: what the user set in Settings, then the profile's own hint (RAM
    /// only), then the measured default for this machine.
    pub fn guest_tuning(&self, profile: &GuestProfile) -> GuestTuning {
        let user = self.shared.options.performance.as_ref().map(|performance| performance()).unwrap_or_default();
        tune_for_host(
            &self.host_facts(),
            TuningOverrides {
                cores: user.cores,
                ram_mb: user.ram_mb.or(self.wished_ram(profile)),
                gpu_mode: None,
            },
        )
    }

    /// The same, as if nothing were set in Settings: what "Automatic" means for this profile.
    pub fn automatic_tuning(&self, profile: &GuestProfile) -> GuestTuning {
        tune_for_host(&self.host_facts(), TuningOverrides { ram_mb: self.wished_ram(profile), ..TuningOverrides::default() })
    }

    fn wished_ram(&self, profile: &GuestProfile) -> Option<f64> {
        let wish = profile.ram_mb?;
        Some(f64::from(crate::host::spare_ram_mb(wish, self.host_facts().total_ram_mb)))
    }

    fn state_dir(&self, avd_name: &str) -> Result<PathBuf> {
        let dir = avd_state(self.layout(), avd_name);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn has_snapshot(&self, avd_name: &str) -> bool {
        if own::is_ours(avd_name) {
            return open_vmm::is_saved(&avd_dir(self.layout(), avd_name));
        }
        snapshot_dir(self.layout(), avd_name, SNAPSHOT).exists()
    }

    /// Notes that Android runs from here on with whatever snapshot there is now.
    fn note_running(&self, avd_name: &str) {
        let noted = self.state_dir(avd_name).and_then(|dir| Ok(std::fs::write(dir.join("running_since"), "")?));
        if let Err(error) = noted {
            self.log(&format!("could not note that Android is running: {error}"));
        }
    }

    /// Whether Android ran after its snapshot was saved and never saved another one, because the PC
    /// went off or the emulator was ended. Going back to that snapshot, which has the disks in it as
    /// well, would undo everything done since.
    fn ran_on_unsaved(&self, avd_name: &str) -> bool {
        let written = |path: PathBuf| std::fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let Some(since) = written(avd_state(self.layout(), avd_name).join("running_since")) else { return false };
        // Not `snapshot.pb`: the emulator writes to that one as it loads the snapshot, too.
        written(snapshot_dir(self.layout(), avd_name, SNAPSHOT).join("ram.bin")).is_none_or(|saved| saved < since)
    }

    fn pid_file(&self, avd_name: &str) -> PathBuf {
        avd_state(self.layout(), avd_name).join("emulator.pid")
    }

    // ── Is it running? ───────────────────────────────────────────────────────────────────────

    /// Is an emulator running for this AVD, including one this process did not start?
    ///
    /// The in-memory handle is not enough, and the gap is not theoretical. Close the app while
    /// Android is running and reopen it, and the handle is gone while the emulator is very much
    /// still there. Two things then go wrong: `status` reports the guest as stopped while it is
    /// plainly running, and `start` misses the warm path and launches a **second** emulator against
    /// the same AVD, which corrupts the userdata both instances are writing.
    ///
    /// So the pid file is read back and the process checked: that it is running, and that it is
    /// still an emulator rather than an unrelated program that has since been given the same pid.
    /// When the file is missing or stale, the process list is searched: the pid this app spawns is
    /// the launcher's, and the launcher dies with this app's stdio pipes while QEMU keeps running
    /// the guest. A hit is written back so the next poll is a file read again.
    pub async fn running_pid(&self, avd_name: &str) -> Option<u32> {
        if own::is_ours(avd_name) {
            return open_vmm::find(&self.machine_name(avd_name)).await.map(|machine| machine.pid);
        }
        if let Some(pid) = self.known_pid(avd_name) {
            return Some(pid);
        }
        if self.recently_not_found() {
            return None;
        }
        let found = self.own_qemu(avd_name, &find_qemu_pids(avd_name).await);
        self.remember_search(avd_name, found)
    }

    /// [`Self::running_pid`] for a caller on a worker thread: the ROM build asks it.
    fn running_pid_blocking(&self, avd_name: &str) -> Option<u32> {
        if own::is_ours(avd_name) {
            return tokio::runtime::Handle::current().block_on(self.running_pid(avd_name));
        }
        if let Some(pid) = self.known_pid(avd_name) {
            return Some(pid);
        }
        if self.recently_not_found() {
            return None;
        }
        let found = self.own_qemu(avd_name, &find_qemu_pids_blocking(avd_name));
        self.remember_search(avd_name, found)
    }

    /// Of the QEMU processes running an AVD by this name, the one running this data folder's.
    fn own_qemu(&self, avd_name: &str, candidates: &[u32]) -> Option<u32> {
        running::own_pid(candidates, &avd_dir(self.layout(), avd_name), Some(&self.emulator_home()))
    }

    /// adb's serial for the emulator running this AVD, from that emulator's own discovery file.
    /// Never the first device adb lists: that can be any emulator on the machine. See [`running`].
    async fn own_serial(&self, avd_name: &str) -> Option<String> {
        if own::is_ours(avd_name) {
            return open_vmm::find(&self.machine_name(avd_name)).await?.serial();
        }
        running::find(&avd_dir(self.layout(), avd_name), Some(&self.emulator_home()))?.serial()
    }

    /// Waits until the emulator running this AVD is listed by adb, ready for commands.
    async fn wait_for_own_serial(&self, avd_name: &str, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        self.adb().start_server(crate::no_log()).await;
        loop {
            if let Some(serial) = self.own_serial(avd_name).await {
                if self.adb().is_device(&serial).await {
                    return Some(serial);
                }
                // Google's emulator tells adb about itself. Ours leaves that to us.
                if let Some(port) = serial.strip_prefix("emulator-").and_then(|port| port.parse::<u16>().ok()).filter(|_| own::is_ours(avd_name)) {
                    self.adb().announce(port + 1).await;
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(DEVICE_POLL).await;
        }
    }

    /// The emulator's own settings folder: beside the AVDs, not in the user's profile.
    fn emulator_home(&self) -> PathBuf {
        self.layout().root.join("home").join(".android")
    }

    fn known_pid(&self, avd_name: &str) -> Option<u32> {
        self.live_child_pid().or_else(|| self.recorded_pid(avd_name))
    }

    fn live_child_pid(&self) -> Option<u32> {
        let mut state = self.state();
        let pid = state.emulator_pid?;
        let child = state.emulator.as_mut()?;
        matches!(child.try_wait(), Ok(None)).then_some(pid)
    }

    fn recently_not_found(&self) -> bool {
        self.state().not_found_until.is_some_and(|until| Instant::now() < until)
    }

    fn remember_search(&self, avd_name: &str, found: Option<u32>) -> Option<u32> {
        match found {
            Some(pid) => {
                self.record_pid(avd_name, pid);
                Some(pid)
            }
            None => {
                self.state().not_found_until = Some(Instant::now() + NOT_FOUND_FOR);
                None
            }
        }
    }

    fn recorded_pid(&self, avd_name: &str) -> Option<u32> {
        let file = self.pid_file(avd_name);
        let pid: u32 = std::fs::read_to_string(&file).ok()?.trim().parse().ok()?;
        // Being an emulator is not enough: the pid can have passed to somebody else's, which a stop
        // would then end. One whose discovery file places it in another folder is not this AVD's.
        if pid > 0 && is_emulator_process(pid) && self.own_qemu(avd_name, &[pid]).is_some() {
            return Some(pid);
        }
        // The process has exited, or the pid now belongs to something else. Clear the stale file
        // so this is not re-checked on every status poll.
        let _ = std::fs::remove_file(&file);
        None
    }

    fn record_pid(&self, avd_name: &str, pid: u32) {
        let written = self.state_dir(avd_name).and_then(|_| Ok(std::fs::write(self.pid_file(avd_name), pid.to_string())?));
        if let Err(error) = written {
            self.log(&format!("could not record the emulator's pid: {error}"));
        }
    }

    // ── Markers ──────────────────────────────────────────────────────────────────────────────

    fn provisioned_at(&self, avd_name: &str) -> Option<String> {
        read_marker(&avd_state(self.layout(), avd_name).join("provisioned_at"))
    }

    /// Records the moment provisioning finished, which is what `status` reports as
    /// `provisioned_at`, and, for our own ROM, which build it finished against.
    ///
    /// The ROM id is written here and nowhere earlier. Written before the invalidation it guards, a
    /// crash in between would leave the new id beside the old snapshot, and the mismatch that
    /// should discard that snapshot would never be seen again.
    pub fn mark_provisioned(&self, avd_name: &str) -> Result<()> {
        let dir = self.state_dir(avd_name)?;
        std::fs::write(dir.join("provisioned_at"), now_iso8601())?;
        let profile = self.profile()?;
        if let Some(recipe) = recipe_for_profile(&profile)? {
            if profile.avd_name == avd_name {
                if let Some(rom_id) = self.current_rom_id(&recipe).filter(|id| !id.is_empty()) {
                    std::fs::write(dir.join("rom_id"), rom_id)?;
                }
            }
        }
        Ok(())
    }

    // ── Our own ROM ──────────────────────────────────────────────────────────────────────────

    /// Builds the ROM if it is missing, was made from another recipe, builder, or base, or was told
    /// a different core count than this start gives the guest.
    async fn ensure_rom(&self, profile: &GuestProfile, recipe: &RomRecipe, tuning: &GuestTuning, on_log: LogHandler) -> Result<()> {
        let engine = self.clone();
        let recipe = recipe.clone();
        let avd_name = profile.avd_name.clone();
        let params = rom_params(tuning);
        let build = tokio::task::spawn_blocking(move || -> Result<()> {
            let layout = engine.layout();
            let state = rom_state(&layout.sdk_root, &recipe, None, params)?;
            if state.up_to_date {
                return Ok(());
            }
            engine.log(&format!("building {}: {}", recipe.display_name, state.reason));
            // Google's emulator and our own machine use the same image, and only one of them has this name.
            let is_running = || engine.running_pid_blocking(&avd_name).is_some() || engine.other_machine_runs(&avd_name);
            let log_line = |line: &str| on_log(LogStream::Stdout, line);
            build_rom(&BuildOptions {
                sdk_root: layout.sdk_root.clone(),
                key_dir: rom_key_dir(&layout.root),
                recipe: recipe.clone(),
                params,
                force: false,
                is_running: Some(&is_running),
                on_log: Some(&log_line),
            })?;
            Ok(())
        });
        build.await.map_err(|error| err!("the ROM build stopped unexpectedly: {error}"))?
    }

    /// Discards what an AVD remembers of a *different* ROM build: its Quick Boot snapshot, and the
    /// qcow2 overlays over `system` and `vendor`.
    ///
    /// A snapshot is RAM captured against the old `/system`; restoring it onto the new one is
    /// undefined. The overlays would mask the new base wherever the old one was written to.
    /// Userdata is kept, as an OTA keeps it: `userdata-qemu.img.qcow2` and
    /// `encryptionkey.img.qcow2` are the user's apps and keys. Runs before `sync_avd_config`, which
    /// would otherwise point the AVD at a snapshot about to be deleted.
    fn forget_stale_rom(&self, avd_name: &str, recipe: &RomRecipe) -> Result<bool> {
        let Some(current) = self.current_rom_id(recipe).filter(|id| !id.is_empty()) else { return Ok(false) };
        if self.recorded_rom_id(avd_name).as_deref() == Some(current.as_str()) || !self.has_booted(avd_name) {
            return Ok(false);
        }
        self.log(&format!(
            "ROM changed since {avd_name} was provisioned; discarding its snapshot and system overlays, keeping userdata"
        ));
        let dir = avd_dir(self.layout(), avd_name);
        remove_file_if_present(&dir.join("system.img.qcow2"))?;
        remove_file_if_present(&dir.join("vendor.img.qcow2"))?;
        self.forget_snapshot(avd_name)?;
        Ok(true)
    }

    /// Brings `advancedFeatures.ini` up to date, and treats a change on a booted AVD the way a ROM
    /// change is treated, minus the overlays: the snapshot goes and the AVD is provisioned again.
    ///
    /// The feature set is negotiated when the guest boots, GLES version included, so a snapshot
    /// taken under the old one would restore the old GL state onto a guest launched with the new
    /// flags. The cold-retry path does not cover that: a restore that succeeds with stale state
    /// refuses nothing.
    fn sync_features(&self, avd_name: &str) -> Result<bool> {
        if !avd_exists(self.layout(), avd_name) {
            return Ok(false);
        }
        // Checked before the write, which is what makes the AVD look different afterwards.
        let booted = self.has_booted(avd_name);
        if !sync_advanced_features(self.layout(), avd_name)? || !booted {
            return Ok(false);
        }
        self.log(&format!("emulator features changed for {avd_name}; discarding its snapshot, keeping userdata"));
        self.forget_snapshot(avd_name)?;
        Ok(true)
    }

    /// Drops the snapshot of an AVD whose hardware is about to change: cores, memory, the panel,
    /// the renderer.
    ///
    /// A snapshot is the guest's RAM and device state as that hardware left it, and the emulator
    /// refuses to restore one onto different hardware. The cold-retry path would then boot it, and
    /// keep the snapshot, so every later start would be refused and cold-booted the same way.
    ///
    /// Decided by comparing what `config.ini` says now with what this start is about to write, so
    /// it covers every source of change alike. Runs before `sync_avd_config`, which overwrites the
    /// evidence.
    fn forget_other_hardware(&self, profile: &GuestProfile, tuning: &GuestTuning) -> Result<bool> {
        let avd_name = &profile.avd_name;
        if !avd_exists(self.layout(), avd_name) || !self.has_booted(avd_name) {
            return Ok(false);
        }
        let device = self.device()?;
        let wanted = avd_config_overrides(&AvdConfigInput {
            profile,
            device: &device,
            tuning,
            has_snapshot: false,
            snapshot_name: SNAPSHOT,
        });
        let Ok(current) = std::fs::read_to_string(avd_dir(self.layout(), avd_name).join("config.ini")) else {
            return Ok(false);
        };
        let mut now = HashMap::new();
        for line in split_lines(&current) {
            if let Some(at) = line.find('=').filter(|&at| at > 0) {
                now.insert(line[..at].trim_matches(js_is_space), line[at + 1..].trim_matches(js_is_space));
            }
        }

        // Only the keys that describe hardware. The `fastboot.*` ones follow the snapshot's
        // presence and change on their own.
        let changed: Vec<String> = wanted
            .iter()
            .filter(|(key, value)| key.starts_with("hw.") && now.get(key.as_str()) != Some(&value.as_str()))
            .map(|(key, value)| format!("{key} {} → {value}", now.get(key.as_str()).unwrap_or(&"(unset)")))
            .collect();
        if changed.is_empty() {
            return Ok(false);
        }
        self.log(&format!(
            "hardware changed for {avd_name} ({}); discarding its snapshot, keeping userdata",
            changed.join(", ")
        ));
        self.forget_snapshot(avd_name)?;
        Ok(true)
    }

    /// A brand-new AVD has nothing to forget; recording starts at its first provision.
    fn has_booted(&self, avd_name: &str) -> bool {
        let dir = avd_dir(self.layout(), avd_name);
        ["userdata-qemu.img", "snapshots", "system.img.qcow2"].iter().any(|name| dir.join(name).exists())
    }

    /// Drops the Quick Boot snapshot and the marker that vouches for it. The marker goes too, so a
    /// re-provision that fails is retried by the next launch's background provisioning instead of
    /// the guest cold-booting forever under a marker that says it is ready.
    fn forget_snapshot(&self, avd_name: &str) -> Result<()> {
        self.drop_snapshot(avd_name)?;
        remove_file_if_present(&self.state_dir(avd_name)?.join("provisioned_at"))
    }

    /// A device whose folder is gone, deleted to make room say, comes back as a new one that nobody
    /// has prepared, whatever the marker says: it is kept elsewhere.
    fn forget_deleted_device(&self, avd_name: &str) -> Result<()> {
        if avd_dir(self.layout(), avd_name).exists() {
            return Ok(());
        }
        remove_file_if_present(&self.state_dir(avd_name)?.join("provisioned_at"))
    }

    /// Deletes the snapshot and nothing else. The guest keeps its setup, which lives in its
    /// userdata, and saves another snapshot the next time it closes.
    fn drop_snapshot(&self, avd_name: &str) -> Result<()> {
        if own::is_ours(avd_name) {
            return Ok(open_vmm::forget_saved(&avd_dir(self.layout(), avd_name))?);
        }
        match std::fs::remove_dir_all(avd_dir(self.layout(), avd_name).join("snapshots")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Deletes a phone with everything on it. The next start makes a new one from the same Android.
    pub async fn erase_phone(&self, avd_name: &str) -> Result<()> {
        if self.running_pid(avd_name).await.is_some() {
            return Err(err!("Android is running. Stop it first."));
        }
        let dir = avd_dir(self.layout(), avd_name);
        // Under another name first. If a file in it is still in use, this fails, and nothing is lost.
        let going = dir.with_extension("deleted");
        if_present(std::fs::remove_dir_all(&going))?;
        if_present(std::fs::rename(&dir, &going))?;
        self.log(&format!("{avd_name} is erased"));
        remove_file_if_present(&dir.with_extension("ini"))?;
        if_present(std::fs::remove_dir_all(avd_state(self.layout(), avd_name)))?;
        if_present(std::fs::remove_dir_all(going))
    }

    /// The phones made from a version of Android: one on Google's emulator, one on our own machine.
    pub fn phones_of(&self, profile: &GuestProfile) -> [String; 2] {
        own::both(&profile.avd_name)
    }

    /// The folders of a version of Android: its phones, and the images that no other version in `others` needs.
    pub fn folders_of(&self, profile: &GuestProfile, others: &[GuestProfile]) -> Vec<PathBuf> {
        let images = |profile: &GuestProfile| -> Vec<PathBuf> {
            let tags = [Some(&profile.image_tag), profile.base_image_tag.as_ref()].into_iter().flatten();
            tags.filter_map(|tag| Some(system_image_path(self.layout(), tag, profile.api_level).parent()?.parent()?.to_owned())).collect()
        };
        let needed: Vec<PathBuf> = others.iter().flat_map(images).collect();
        let own = images(profile).into_iter().filter(|image| !needed.contains(image));
        self.phones_of(profile).iter().map(|phone| avd_dir(self.layout(), phone)).chain(own).filter(|folder| folder.exists()).collect()
    }

    /// Puts back what the emulator lost when it saved this AVD, without which the guest would hang
    /// as it is restored. See [`oe_formats::saved_machine`].
    fn mend_snapshot(&self, avd_name: &str) {
        let Ok(files) = std::fs::read_dir(avd_dir(self.layout(), avd_name)) else { return };
        for disk in files.flatten().map(|file| file.path()).filter(|path| path.extension().is_some_and(|extension| extension == "qcow2")) {
            let file = std::fs::File::options().read(true).write(true).open(&disk);
            match file.map_err(oe_formats::Error::from).and_then(|mut file| put_back_lost_interrupts(&mut file, SNAPSHOT)) {
                // Nothing was lost, or this is one of the disks the guest itself is not saved in.
                Ok(None | Some(0)) => {}
                Ok(Some(lost)) => self.log(&format!("the snapshot was saved in the middle of {lost} interrupt(s): put them back")),
                Err(error) => self.log(&format!("could not check the snapshot in {}: {error}", disk.display())),
            }
        }
    }

    fn current_rom_id(&self, recipe: &RomRecipe) -> Option<String> {
        read_manifest(&rom_paths(&self.layout().sdk_root, recipe).image_dir).map(|manifest| manifest.rom_id)
    }

    fn recorded_rom_id(&self, avd_name: &str) -> Option<String> {
        read_marker(&avd_state(self.layout(), avd_name).join("rom_id"))
    }

    /// Whether the AVD's provisioning still stands. For our own ROM it has to have been done
    /// against *this* build: a marker left from an earlier ROM would have the app skip the one
    /// provision that brings back a fast start.
    fn is_provisioned(&self, profile: &GuestProfile, recipe: Option<&RomRecipe>) -> Option<String> {
        let at = self.provisioned_at(&profile.avd_name)?;
        let Some(recipe) = recipe else { return Some(at) };
        (self.recorded_rom_id(&profile.avd_name) == self.current_rom_id(recipe)).then_some(at)
    }

    /// Whether this start has to provision the guest once it is up, and what to say of it.
    ///
    /// Whatever drops a snapshot as out of date drops the marker with it, so the marker is all there
    /// is to ask about. It is also missing on a device nobody has prepared yet: any start button can
    /// be the first one pressed on it, and without its settings Android locks, and turns its own
    /// screen off after a while, which in the app is a black rectangle.
    fn provisioning_due(&self, avd_name: &str, rom_changed: bool, features_changed: bool, hardware_changed: bool) -> Option<&'static str> {
        if self.state().provisioning || self.provisioned_at(avd_name).is_some() {
            return None;
        }
        Some(if rom_changed {
            "provisioning again, against the new ROM"
        } else if features_changed {
            "provisioning again, with the new emulator features"
        } else if hardware_changed {
            "provisioning again, on the new hardware"
        } else {
            "provisioning: this device has not been prepared yet"
        })
    }

    /// Brings `config.ini` in line with the profile, the device, and this host's tuning.
    ///
    /// Run before every start, not only at creation: cores, RAM, and the renderer are
    /// host-dependent, and `hw.gpu.mode` in particular has to agree with the `-gpu` flag or the
    /// snapshot this boot writes cannot be loaded by the next one.
    fn sync_avd_config(&self, profile: &GuestProfile, tuning: &GuestTuning) -> Result<()> {
        let device = self.device()?;
        // An AVD is only two configuration files; avdmanager used to write them, and lived in the
        // cmdline-tools the native runtime no longer downloads.
        if !avd_exists(self.layout(), &profile.avd_name) {
            create_avd(&CreateAvdInput {
                layout: self.layout(),
                android_root: &self.shared.options.android_root,
                profile,
                device: &device,
                tuning,
                snapshot_name: SNAPSHOT,
            })?;
            self.log(&format!("created AVD {}", profile.avd_name));
            return Ok(());
        }
        let config_path = avd_dir(self.layout(), &profile.avd_name).join("config.ini");
        let overrides = avd_config_overrides(&AvdConfigInput {
            profile,
            device: &device,
            tuning,
            has_snapshot: self.has_snapshot(&profile.avd_name),
            snapshot_name: SNAPSHOT,
        });
        let current = std::fs::read_to_string(&config_path)?;
        std::fs::write(&config_path, apply_avd_config(&current, &overrides))?;
        Ok(())
    }

    // ── Lifecycle ────────────────────────────────────────────────────────────────────────────

    /// Starts the guest, or adopts the one already running. `cold` boots from scratch instead of
    /// restoring the snapshot.
    pub async fn start(&self, on_log: LogHandler, cold: bool) -> CommandResult {
        if let Some(known) = &self.shared.options.acceleration_known {
            known().await;
        }
        let mut cold = cold;
        loop {
            match self.start_once(on_log.clone(), cold).await {
                Ok(Attempt::Done(result)) => return result,
                Ok(Attempt::RetryCold) if !cold => cold = true,
                Ok(Attempt::RetryCold) => return failed("the emulator refused to boot"),
                Err(error) => return failed(error.0),
            }
        }
    }

    async fn start_once(&self, on_log: LogHandler, cold: bool) -> Result<Attempt> {
        let profile = self.profile()?;
        let avd_name = profile.avd_name.clone();
        let tuning = self.guest_tuning(&profile);
        let recipe = recipe_for_profile(&profile)?;
        let emulator = self.layout().emulator.clone();

        if !emulator.exists() {
            return done_failing(format!("emulator not installed: expected {}", emulator.display()));
        }

        if own::is_ours(&avd_name) {
            self.wait_until_saved(&avd_name).await;
        }

        // Warm path: a guest that is already up is not rebooted. Reconnecting to it is the whole
        // reason `start` is safe to call from a button. Adopted on a live pid, not on holding the
        // child handle: after an app restart the handle is gone but the emulator is not, and
        // starting a second one against the same AVD corrupts the userdata both write. Reached by
        // its own serial: whichever device adb lists first may be another emulator entirely.
        if self.running_pid(&avd_name).await.is_some() {
            let Some(existing) = self.wait_for_own_serial(&avd_name, ADOPT_WAIT).await else {
                return done_failing(format!("{} is already running but does not answer adb: stop it and start again", profile.name));
            };
            self.log(&format!("already running on {existing}: warm path, no reboot"));
            let result = ok(vec![format!("adb_device={existing}")]);
            self.state().serial = Some(existing.clone());
            if own::is_ours(&avd_name) {
                self.catch_up(&avd_name, &existing).await;
            }
            return Ok(Attempt::Done(result));
        }

        // Our own ROM is built here as well as by setup: this is the one moment the guest is known
        // to be stopped, so an app update that changed the recipe lands at the next start rather
        // than needing Android closed at exactly the time setup happens to run.
        if let Some(recipe) = &recipe {
            if let Err(error) = self.ensure_rom(&profile, recipe, &tuning, on_log.clone()).await {
                return done_failing(format!("could not build {}: {}", profile.name, error.0));
            }
        }
        if !system_image_path(self.layout(), &profile.image_tag, profile.api_level).exists() {
            return done_failing(format!("the {} system image is not downloaded yet", profile.name));
        }

        let launch = if own::is_ours(&avd_name) {
            self.launch_own(&profile, recipe.as_ref(), &tuning, cold, on_log.clone()).await?
        } else {
            self.launch_google(&profile, recipe.as_ref(), &tuning, cold, on_log.clone()).await?
        };
        let Launch { began, process: launched, restoring: use_snapshot, provisioning_due, said } = launch;
        // Why the emulator closed, in its own words where it gave any.
        let closed = |before: &str| {
            let why = match own::is_ours(&avd_name) {
                true => self.last_words(&avd_name),
                false => said.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).error.clone(),
            };
            done_failing(format!("the emulator closed before {before}{}", why.map(|why| format!(": {why}")).unwrap_or_default()))
        };
        let pid = launched.pid;
        {
            let mut state = self.state();
            state.emulator = Some(launched.child);
            state.emulator_pid = pid;
        }
        if let Some(pid) = pid.filter(|_| !own::is_ours(&avd_name)) {
            self.record_pid(&avd_name, pid);
        }

        // Its own serial, named in the discovery file it writes as it starts: other emulators may
        // already be listed by adb, and one of them answering is no sign this one has started.
        let mut restoring = use_snapshot;
        let serial = loop {
            let wait = if restoring { RESTORE_WAIT } else { COLD_WAIT };
            let (found, ended) = tokio::select! {
                found = self.wait_for_own_serial(&avd_name, wait) => (found, false),
                () = self.launch_ended(&avd_name) => (None, true),
            };
            let refused = said.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).refused_snapshot;
            match found {
                Some(serial) => {
                    restoring &= !refused;
                    break serial;
                }
                // It is booting from scratch instead, which takes as long as it takes.
                None if restoring && refused && !ended => restoring = false,
                None if restoring && ended && self.can_go_on_later(&avd_name) => return closed("Android went on"),
                None if restoring => {
                    let what = if ended { "closed the emulator".to_owned() } else { format!("hung: no device after {}s", wait.as_secs()) };
                    return Ok(self.give_up_restore(&avd_name, &what, on_log).await);
                }
                None if ended => return closed("Android started"),
                None => return done_failing("the emulator started but no adb device appeared"),
            }
        };
        self.state().serial = Some(serial.clone());

        // Swap the launcher's pid for QEMU's. The launcher does not survive this app; QEMU does,
        // and it is QEMU that the next app instance has to find, adopt, and embed.
        if !own::is_ours(&avd_name) {
            if let Some(qemu) = self.own_qemu(&avd_name, &find_qemu_pids(&avd_name).await) {
                self.record_pid(&avd_name, qemu);
            }
        }

        loop {
            let wait = if restoring { RESTORE_WAIT } else { boot_wait(tuning.accel) };
            let (booted, ended) = tokio::select! {
                booted = self.adb().wait_for_boot(&serial, wait, BOOT_POLL) => (booted, false),
                () = self.launch_ended(&avd_name) => (None, true),
            };
            match booted {
                Some(true) => break,
                // It is booting from scratch instead, without a word about it.
                Some(false) if restoring => restoring = false,
                None if restoring => {
                    let what = if ended { "closed the emulator".to_owned() } else { format!("hung: no answer from {serial} in {}s", wait.as_secs()) };
                    return Ok(self.give_up_restore(&avd_name, &what, on_log).await);
                }
                None if ended => return closed("Android finished booting"),
                _ => return done_failing("Android did not finish booting"),
            }
        }

        // Timed, because the quick start is the point of the snapshot, and the emulator does not
        // always say when it has quietly done without.
        let took = began.elapsed();
        self.log(&format!(
            "booted on {serial} after {}s ({})",
            took.as_secs(),
            match use_snapshot {
                true if took > RESTORE_EXPECTED => "meant to restore the snapshot, but this slow it was probably a boot from scratch",
                true => "from the snapshot",
                false => "from scratch",
            }
        ));
        if let Some(why) = provisioning_due {
            self.log(why);
            let provisioned = self.provision_boxed(on_log).await;
            // The guest is up either way, and the next start tries again: nothing was recorded.
            if !provisioned.success() {
                self.log(&format!("provisioning failed: {}", provisioned.stderr.join(" ")));
            }
        }
        if own::is_ours(&avd_name) {
            if use_snapshot {
                self.set_clock(&serial).await;
            }
            self.set_time_zone(&serial).await;
            self.join_wifi(&serial).await;
        }
        Ok(Attempt::Done(ok(vec![format!("adb_device={serial}"), "boot_completed=1".into()])))
    }

    /// Starts Google's emulator for this profile's AVD, brought up to date with what is about to run on it.
    async fn launch_google(&self, profile: &GuestProfile, recipe: Option<&RomRecipe>, tuning: &GuestTuning, cold: bool, on_log: LogHandler) -> Result<Launch> {
        let avd_name = profile.avd_name.clone();
        // A start that just threw away a stale snapshot provisions again once booted, so the update
        // costs one slow start rather than turning every later one into a cold boot. All of these
        // run before `sync_avd_config`, which decides from the snapshot's presence whether to point
        // the AVD at it, and before the marker they clear is looked at.
        let rom_changed = match recipe {
            Some(recipe) => self.forget_stale_rom(&avd_name, recipe)?,
            None => false,
        };
        let features_changed = self.sync_features(&avd_name)?;
        let hardware_changed = self.forget_other_hardware(profile, tuning)?;
        self.forget_deleted_device(&avd_name)?;
        let provisioning_due = self.provisioning_due(&avd_name, rom_changed, features_changed, hardware_changed);
        // The snapshot has the disks in it as well: going back to it later would undo all that happens from now on.
        if cold && !self.state().provisioning {
            self.drop_snapshot(&avd_name)?;
        }

        if self.has_snapshot(&avd_name) && self.ran_on_unsaved(&avd_name) {
            self.log("Android did not get to save itself the last time. Its snapshot is from before that, so it boots from scratch");
            self.drop_snapshot(&avd_name)?;
        }

        self.sync_avd_config(profile, tuning)?;

        let has_snapshot = self.has_snapshot(&avd_name);
        let use_snapshot = !cold && has_snapshot && tuning.accel;
        if use_snapshot {
            self.mend_snapshot(&avd_name);
        }
        let device = self.device()?;
        let args = emulator_args(&EmulatorArgsInput {
            avd_name: &avd_name,
            tuning,
            device: &device,
            use_snapshot: use_snapshot.then_some(SNAPSHOT),
            // Provisioning is here to replace the snapshot.
            keep_snapshot: has_snapshot && !self.state().provisioning,
            headless: !self.shared.options.windowed,
            writable_system: false,
            native_display: (!self.shared.options.own_window.as_ref().is_some_and(|own| own()))
                .then(crate::grpc::free_port)
                .flatten(),
        });

        self.log(&format!(
            "starting emulator ({}, gpu={}, accel={})",
            if use_snapshot { "snapshot" } else { "cold" },
            tuning.gpu_mode.name(),
            if tuning.accel { "on" } else { "off" }
        ));

        // The emulator registers with adb at spawn. If the server is not already listening on
        // 5037, it logs "Unable to connect to adb daemon" and the serial stays `offline` forever.
        self.adb().start_server(on_log.clone()).await;

        let said = Arc::new(Mutex::new(Said::default()));
        let (heard, forward, engine) = (said.clone(), on_log, self.clone());
        let watch: LogHandler = Arc::new(move |stream, line| {
            let mut heard = heard.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Only said, not acted on. The emulator boots from scratch by itself and saves a new
            // snapshot as it closes; ending it to do the same from here would be two boots, and
            // would leave the snapshot it refused to be refused again by the next start.
            if is_snapshot_refusal(line) && !std::mem::replace(&mut heard.refused_snapshot, true) {
                engine.log("the emulator would not load the snapshot: it is booting from scratch, and saves a new one as it closes");
            }
            if let Some(error) = emulator_error(line) {
                heard.error = Some(error.to_owned());
            }
            drop(heard);
            forward(stream, line);
        });
        let layout = self.layout();
        let options = RunOptions::args(&args)
            .env("ANDROID_SDK_ROOT", &layout.sdk_root)
            .env("ANDROID_HOME", &layout.sdk_root)
            .env("ANDROID_AVD_HOME", &layout.avd_home)
            // Its settings and crash reports: beside the AVDs, not in the user's profile.
            .env("ANDROID_EMULATOR_HOME", self.emulator_home())
            .on_log(watch);
        // The emulator does not create its home: without it, it cannot write the discovery
        // file the app reads the gRPC address from, and quietly falls back to the profile.
        let emulator_home = self.emulator_home();
        let _ = std::fs::create_dir_all(&emulator_home);
        // adb on Windows always keeps its key pair in the user's profile (it ignores every
        // variable), and the emulator hands the guest the public half from its own home. Without
        // a copy there, Android never trusts adb, which then sees the device `offline` for good.
        if let Some(key) = adb_key() {
            if let Err(error) = std::fs::copy(&key, emulator_home.join("adbkey.pub")) {
                self.log(&format!("Android may refuse adb: its key {} could not be copied ({error})", key.display()));
            }
        }
        let process = spawn_detached(&layout.emulator, options)?;
        self.note_running(&avd_name);
        Ok(Launch { began: Instant::now(), process, restoring: use_snapshot, provisioning_due, said })
    }

    /// Closes a guest that did not come back from its snapshot, and drops the snapshot: whatever is
    /// wrong with it would be wrong at every later start too.
    async fn give_up_restore(&self, avd_name: &str, what: &str, on_log: LogHandler) -> Attempt {
        self.log(&format!("restoring the snapshot {what}; dropping it and booting from scratch"));
        self.stop_within(on_log, HUNG_EXIT_GRACE).await;
        // Windows can hold on to the files of a process for a moment after ending it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(error) = self.drop_snapshot(avd_name) {
            if Instant::now() >= deadline {
                // Not worth failing the start over: the next one is from scratch either way.
                self.log(&format!("could not delete the snapshot: {error}"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Attempt::RetryCold
    }

    /// Stops the guest: asked first, ended only if it will not go.
    pub async fn stop(&self, on_log: LogHandler) -> CommandResult {
        self.stop_within(on_log, EXIT_GRACE).await
    }

    async fn stop_within(&self, on_log: LogHandler, grace: Duration) -> CommandResult {
        let profile = match self.profile() {
            Ok(profile) => profile,
            Err(error) => return failed(error.0),
        };
        let avd_name = profile.avd_name;
        if own::is_ours(&avd_name) {
            self.stop_own(&avd_name, on_log, grace).await;
        } else {
            self.stop_google(&avd_name, on_log, grace).await;
        }
        {
            let mut state = self.state();
            state.emulator = None;
            state.emulator_pid = None;
            state.serial = None;
        }
        *self.shared.input.lock().await = None;
        ok(vec!["emulator=stopped".into()])
    }

    async fn stop_google(&self, avd_name: &str, on_log: LogHandler, grace: Duration) {
        // Ask first. A hard kill can interrupt qcow2 or snapshot writes still in flight, which is
        // exactly how the warm-boot path used to destroy its own snapshot. Asked by its own serial,
        // looked up afresh: `emu kill` sent to another serial shuts down someone else's emulator.
        let serial = self.own_serial(avd_name).await;
        if let Some(serial) = &serial {
            self.adb().emu_kill(serial, on_log, grace).await;
        }

        let had_child = self.state().emulator.is_some();
        // With no serial there was no way to ask, and waiting would only put off the end.
        let grace = if serial.is_some() { grace } else { Duration::ZERO };
        if had_child && !self.wait_for_child_exit(grace).await {
            self.log(&format!("emulator still alive after {}s; terminating", grace.as_secs()));
            self.kill_child();
            self.wait_for_child_exit(Duration::from_secs(5)).await;
        }

        // A guest this process did not start has no child handle, so it is found by its pid, and
        // given the same grace a child gets once asked to quit, since ending it at once would
        // interrupt the very writes asking was meant to protect. One this process did start can
        // outlast its launcher too: QEMU is the launcher's child, not this app's.
        if let Some(pid) = self.running_pid(avd_name).await {
            let gone = serial.is_some() && !had_child && wait_for_pid_exit(pid, grace).await;
            if !gone && !(end_process(pid) && wait_for_pid_exit(pid, Duration::from_secs(5)).await) {
                self.log(&format!("could not end the emulator process {pid}"));
            }
        }
        let _ = std::fs::remove_file(self.pid_file(avd_name));
    }

    /// Resolves when the emulator just launched has closed: its launcher has exited and there is no
    /// QEMU of this AVD's left behind. A start waits beside this, or an emulator that gives up at
    /// once, over a full disk say, is waited for as long as the slowest boot.
    async fn launch_ended(&self, avd_name: &str) {
        loop {
            tokio::time::sleep(DEVICE_POLL).await;
            let left_behind = async { !own::is_ours(avd_name) && self.own_qemu(avd_name, &find_qemu_pids(avd_name).await).is_some() };
            if self.child_has_exited() && !left_behind.await {
                return;
            }
        }
    }

    async fn wait_for_child_exit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.child_has_exited() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn child_has_exited(&self) -> bool {
        match self.state().emulator.as_mut() {
            None => true,
            Some(child) => !matches!(child.try_wait(), Ok(None)),
        }
    }

    fn kill_child(&self) {
        if let Some(child) = self.state().emulator.as_mut() {
            let _ = child.start_kill();
        }
    }

    /// The `key=value` lines the UI reads.
    ///
    /// Shaped to match what `open-emu status` printed, and read by a parser that is deliberately
    /// tolerant of lines that are absent: a missing line leaves a field at its default rather than
    /// reporting "not provisioned" and sending someone through a re-provision they did not need.
    pub async fn status(&self, _on_log: LogHandler) -> CommandResult {
        let (profile, recipe) = match self.profile().and_then(|profile| Ok((recipe_for_profile(&profile)?, profile))) {
            Ok((recipe, profile)) => (profile, recipe),
            Err(error) => return failed(error.0),
        };
        let avd_name = &profile.avd_name;

        let mut lines = vec![format!("avd={avd_name}")];
        // From the pid file, not just the in-memory handle: otherwise a guest that outlived an app
        // restart is reported as stopped while it is plainly running.
        let pid = self.running_pid(avd_name).await;
        lines.push(format!("emulator={}", if pid.is_some() { "running" } else { "stopped" }));
        if let Some(pid) = pid {
            lines.push(format!("pid={pid}"));
        }

        // Only this AVD's own emulator, and only while it runs: any other device adb lists is not
        // this guest, and reporting it as this one is what sends provisioning to the wrong place.
        let serial = if pid.is_some() { self.own_serial(avd_name).await } else { None };
        let is_found = {
            let mut state = self.state();
            std::mem::replace(&mut state.serial, serial.clone()).is_none() && state.emulator.is_none()
        };
        lines.push(format!("adb_device={}", serial.as_deref().unwrap_or("none")));

        if let Some(serial) = serial {
            let adb = self.adb();
            let (boot, release, sdk) = tokio::join!(
                adb.getprop(&serial, "sys.boot_completed"),
                adb.getprop(&serial, "ro.build.version.release"),
                adb.getprop(&serial, "ro.build.version.sdk"),
            );
            if is_found && own::is_ours(avd_name) && boot.as_deref() == Some("1") {
                self.catch_up(avd_name, &serial).await;
            }
            lines.push(format!("boot_completed={}", boot.as_deref().unwrap_or("unknown")));
            lines.push(format!(
                "android={} api={}",
                release.as_deref().unwrap_or("unknown"),
                sdk.as_deref().unwrap_or("unknown")
            ));
        }

        if own::is_ours(avd_name) {
            lines.push("machine=own".into());
            if let Some(why) = self.why_it_ended(avd_name).filter(|_| pid.is_none()) {
                lines.push(format!("ended={why}"));
            }
        }
        lines.push(format!("snapshot={SNAPSHOT} present={}", if self.has_snapshot(avd_name) { "yes" } else { "no" }));
        if let Some(recipe) = &recipe {
            if let Some(manifest) = read_manifest(&rom_paths(&self.layout().sdk_root, recipe).image_dir) {
                let id: String = manifest.rom_id.chars().take(16).collect();
                lines.push(format!("rom={}/{} id={id}", manifest.recipe_id, manifest.recipe_version));
            }
        }
        if let Some(at) = self.is_provisioned(&profile, recipe.as_ref()) {
            lines.push(format!("provisioned_at={at}"));
        }
        ok(lines)
    }

    pub async fn doctor(&self, on_log: LogHandler) -> CommandResult {
        let status = self.status(on_log).await;
        let layout = self.layout();
        let present = |path: &Path| if path.exists() { "present" } else { "missing" };
        let mut lines = status.stdout;
        lines.push(format!("emulator_binary={}", present(&layout.emulator)));
        lines.push(format!("adb_binary={}", present(&layout.adb)));
        lines.push(format!(
            "acceleration={}",
            if (self.shared.options.accelerated)() { "available" } else { "missing: the guest will be very slow" }
        ));
        ok(lines)
    }

    /// First boot, guest tuning, then a snapshot so later starts are quick. Safe to re-run.
    pub async fn provision(&self, on_log: LogHandler) -> CommandResult {
        let profile = match self.profile() {
            Ok(profile) => profile,
            Err(error) => return failed(error.0),
        };

        // Marks the start below as part of a provision, so a ROM change it detects does not make
        // it provision a second time on its own.
        let _provisioning = Provisioning::begin(self);

        // Provisioning rewrites settings and saves a snapshot, so it only ever goes to this AVD's
        // own emulator, checked afresh: started here if it is not running, adopted if it is.
        let known = self.state().serial.clone();
        let own = self.own_serial(&profile.avd_name).await;
        if known.is_none() || known != own {
            let started = self.start(on_log.clone(), true).await;
            if !started.success() {
                return started;
            }
        }
        let serial = self.state().serial.clone();
        let Some(serial) = serial else { return failed("no guest to provision") };
        // One found running rather than started here may still be booting. Settings written to it
        // would be lost, and the snapshot would be of a half-started Android.
        let accelerated = (self.shared.options.accelerated)();
        if self.adb().wait_for_boot(&serial, boot_wait(accelerated), BOOT_POLL).await != Some(true) {
            return failed("Android did not finish booting");
        }

        let log = |message: &str| self.log(message);
        let result = provision_guest(ProvisionInput {
            adb: self.adb(),
            serial: &serial,
            profile: &profile,
            accelerated,
            save_snapshot: !own::is_ours(&profile.avd_name),
            on_log,
            log: &log,
        })
        .await;
        if result.success() {
            if let Err(error) = self.mark_provisioned(&profile.avd_name) {
                self.log(&format!("could not record the provisioning: {}", error.0));
            }
            // It has just saved its snapshot, and runs on. What is done from here on is not in it.
            if !own::is_ours(&profile.avd_name) {
                self.note_running(&profile.avd_name);
            }
        }
        result
    }

    /// `provision`, boxed: a start can provision and a provision can start, and a future that
    /// contains itself has no size.
    fn provision_boxed(&self, on_log: LogHandler) -> Pin<Box<dyn Future<Output = CommandResult> + Send + '_>> {
        Box::pin(self.provision(on_log))
    }

    // ── Guest access ─────────────────────────────────────────────────────────────────────────

    async fn require_serial(&self) -> Option<String> {
        let known = self.state().serial.clone();
        if known.is_some() {
            return known;
        }
        let avd_name = self.profile().ok()?.avd_name;
        let found = self.own_serial(&avd_name).await;
        self.state().serial = found.clone();
        found
    }

    /// `adb shell <command>`. The caller quotes its own arguments, with [`Self::quote_guest_arg`].
    pub async fn shell(&self, command: &str, on_log: LogHandler, timeout: Duration) -> CommandResult {
        let Some(serial) = self.require_serial().await else { return failed("no running guest") };
        settle(self.adb().shell(&serial, command, on_log, timeout).await)
    }

    /// Types a string into the guest's focused field without putting it on a command line.
    ///
    /// There is only one shell between here and the guest, the guest's own, so the value is
    /// quoted once for that. It goes to the adb server over its socket, so no process on this
    /// machine ever has it on its command line, which is the property that matters.
    pub async fn type_secret(&self, value: &str, on_log: LogHandler, timeout: Duration) -> CommandResult {
        let Some(serial) = self.require_serial().await else { return failed("no running guest") };
        let Some(command) = text_command(value, posix_quote) else { return failed("this text cannot be typed into Android") };
        settle(self.adb().shell(&serial, &command, on_log, timeout).await)
    }

    /// Sends one `input …` command down a guest shell that stays open between taps.
    ///
    /// The Electron app started `adb.exe shell input …` for every tap: a process start on the
    /// host before the guest saw anything, and a place in the command queue behind whatever else
    /// was running, an install included. The shell is opened once and reopened if it has closed;
    /// only when no shell can be opened at all does a command go the slow way, on its own.
    pub async fn send_input(&self, command: &str) -> bool {
        let Some(serial) = self.require_serial().await else { return false };
        let mut channel = self.shared.input.lock().await;
        for _attempt in 0..2 {
            let reusable = matches!(&*channel, Some((open_to, session)) if *open_to == serial && session.is_open());
            if !reusable {
                *channel = self.adb().open_shell(&serial, "").await.ok().map(|session| (serial.clone(), session));
            }
            let Some((_, session)) = channel.as_mut() else { break };
            if session.send(command).await.is_ok() {
                return true;
            }
            *channel = None;
        }
        drop(channel);
        self.shell(command, crate::no_log(), Duration::from_secs(10)).await.success()
    }

    /// A command in the guest that reads line after line, for as long as the session is kept.
    pub async fn open_command(&self, command: &str) -> Option<ShellSession> {
        let serial = self.require_serial().await?;
        self.adb().open_shell(&serial, command).await.ok()
    }

    /// Installs an APK from a path on the Windows filesystem. The path is one argv entry, so spaces
    /// and quotes in it need no escaping at all.
    pub async fn install_apk(&self, host_path: &str, on_log: LogHandler, timeout: Duration) -> CommandResult {
        let Some(serial) = self.require_serial().await else { return failed("no running guest") };
        let args: Vec<String> = ["install", "-r", "-g", "-d", host_path].iter().map(|s| (*s).to_owned()).collect();
        settle(self.adb().exec(&serial, &args, on_log, timeout).await)
    }

    /// Installs one app delivered as several APKs, base first, in a single session.
    pub async fn install_apks(&self, host_paths: &[String], on_log: LogHandler, timeout: Duration) -> CommandResult {
        let Some(serial) = self.require_serial().await else { return failed("no running guest") };
        settle(self.adb().install_multiple(&serial, host_paths, on_log, timeout).await)
    }

    /// Copies a host file to an absolute path in the guest.
    pub async fn push_file(&self, host_path: &str, guest_path: &str, on_log: LogHandler, timeout: Duration) -> CommandResult {
        let Some(serial) = self.require_serial().await else { return failed("no running guest") };
        settle(self.adb().push(&serial, host_path, guest_path, on_log, timeout).await)
    }

    /// Copies a file or a folder of the guest's into a folder of this PC.
    pub async fn pull_files(&self, guest_path: &str, host_path: &str, on_log: LogHandler, timeout: Duration) -> CommandResult {
        let Some(serial) = self.require_serial().await else { return failed("no running guest") };
        settle(self.adb().pull(&serial, guest_path, host_path, on_log, timeout).await)
    }

    /// The emulator process, whose window is the guest's real GPU-rendered screen. `None` when
    /// launched headless: there is no window to show, so the caller mirrors instead.
    ///
    /// The pid may be the launcher's; the window belongs to a process it started, which is why the
    /// window is found by walking the process tree rather than by pid alone.
    pub async fn display_pid(&self) -> Option<u32> {
        if !self.shared.options.windowed {
            return None;
        }
        let profile = self.profile().ok()?;
        // Our own machine has no window.
        if own::is_ours(&profile.avd_name) {
            return None;
        }
        self.running_pid(&profile.avd_name).await
    }

    /// The way to the picture and the input of the phone that is running. `None` while there is none, or if it has
    /// a window of its own instead.
    pub fn channel(&self) -> Option<Channel> {
        let avd_name = self.profile().ok()?.avd_name;
        if own::is_ours(&avd_name) {
            let name = self.machine_name(&avd_name);
            return open_vmm::is_running(&name).then_some(Channel::Own(name));
        }
        let (port, token) = crate::grpc::discover(&avd_dir(self.layout(), &avd_name), Some(&self.emulator_home()))?;
        Some(Channel::Grpc { port, token })
    }

    /// One PNG of the guest's screen, for the mirror. Outside the command queue on purpose.
    pub async fn screencap(&self) -> Result<Vec<u8>> {
        self.read_output("screencap -p", Duration::from_secs(20)).await
    }

    /// What a command in the guest prints, byte for byte.
    pub async fn read_output(&self, command: &str, timeout: Duration) -> Result<Vec<u8>> {
        let serial = self.state().serial.clone();
        let Some(serial) = serial else { fail!("no running guest") };
        self.adb().read_output(&serial, command, timeout).await
    }
}

/// Lowers the provisioning flag however the provision ends, cancelled included.
struct Provisioning<'a>(&'a SdkEngine);

impl<'a> Provisioning<'a> {
    fn begin(engine: &'a SdkEngine) -> Provisioning<'a> {
        engine.state().provisioning = true;
        Provisioning(engine)
    }
}

impl Drop for Provisioning<'_> {
    fn drop(&mut self) {
        self.0.state().provisioning = false;
    }
}

fn ok(stdout: Vec<String>) -> CommandResult {
    CommandResult::synthetic(0, stdout, Vec::new())
}

fn failed(message: impl Into<String>) -> CommandResult {
    CommandResult::synthetic(1, Vec::new(), vec![message.into()])
}

fn done_failing(message: impl Into<String>) -> Result<Attempt> {
    Ok(Attempt::Done(failed(message)))
}

/// A command that could not run at all reads as a failed one, with the reason as its output.
fn settle(result: Result<CommandResult>) -> CommandResult {
    result.unwrap_or_else(|error| failed(error.0))
}

/// How long Android is given to finish booting. Without a hypervisor it is many times slower.
fn boot_wait(accelerated: bool) -> Duration {
    Duration::from_secs(if accelerated { 900 } else { 1800 })
}

/// What a line the emulator logged as an error says: `FATAL        | Not enough disk space`.
fn emulator_error(line: &str) -> Option<&str> {
    let (level, message) = line.split_once('|')?;
    matches!(level.trim(), "ERROR" | "FATAL").then(|| message.trim())
}

fn is_snapshot_refusal(line: &str) -> bool {
    let line = line.to_lowercase();
    line.contains("cannot load snapshot") || line.contains("failed to load snapshot")
}

fn read_marker(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim_matches(js_is_space);
    (!text.is_empty()).then(|| text.to_owned())
}

/// That there was nothing there is as good.
fn if_present(done: std::io::Result<()>) -> Result<()> {
    match done {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Installed memory in MiB, rounded as `Math.round(os.totalmem() / 1048576)` rounded it.
fn total_ram_mb() -> u64 {
    #[cfg(windows)]
    let bytes = oe_win::system::total_memory_bytes().unwrap_or(8 << 30);
    #[cfg(not(windows))]
    let bytes: u64 = 8 << 30;
    (bytes + (1 << 19)) >> 20
}

async fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !is_emulator_process(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Ends a process, only ever one already checked to be the emulator.
fn end_process(pid: u32) -> bool {
    #[cfg(windows)]
    {
        oe_win::process::terminate(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::avd_state;

    pub(super) fn android_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../android")
    }

    #[derive(Default, Clone)]
    pub(super) struct Settings {
        device: Option<&'static str>,
        cores: Option<f64>,
        ram_mb: Option<f64>,
        density: Option<u32>,
    }

    fn engine_in(dir: &Path, settings: Settings) -> SdkEngine {
        SdkEngine::new(options_in(dir, settings))
    }

    pub(super) fn options_in(dir: &Path, settings: Settings) -> SdkEngineOptions {
        let device = settings.device.unwrap_or("generic");
        SdkEngineOptions {
            layout: SdkLayout::new(dir),
            android_root: android_root(),
            profile: Some("openemu".into()),
            device: Some(Arc::new(move || device.to_owned())),
            performance: Some(Arc::new(move || Performance { cores: settings.cores, ram_mb: settings.ram_mb })),
            density: Some(Arc::new(move || settings.density)),
            accelerated: Arc::new(|| true),
            acceleration_known: None,
            windowed: true,
            own_window: None,
            own_machine: None,
            on_log: None,
        }
    }

    /// What happened once: another emulator was running, adb listed only it, and a new device's
    /// first-boot setup ran on it, then shut it down. None of this engine's calls may reach it.
    #[tokio::test]
    async fn another_running_emulator_is_never_taken_for_this_one() {
        use crate::sdk::adb_wire::fake::{self, Reply};
        let server = fake::serve("emulator-5554\tdevice\n", |_| Reply::Shell(vec![fake::stdout("1\n"), fake::exit(0)])).await;
        let dir = tempfile::tempdir().unwrap();
        let adb = Adb::new(SdkLayout::new(dir.path()).adb, Arc::new(ProcessRunner::new())).with_server_port(server.port);
        let engine = SdkEngine::with_adb(options_in(dir.path(), Settings::default()), adb);

        let status = engine.status(crate::no_log()).await;
        assert!(status.stdout.iter().any(|line| line == "adb_device=none"), "{:?}", status.stdout);
        assert!(!engine.shell("echo hi", crate::no_log(), Duration::from_secs(5)).await.success());
        assert!(!engine.send_input("input tap 1 1").await);
        assert!(engine.screencap().await.is_err());
        // Its own emulator is not installed here, so there is nothing it may provision.
        assert!(!engine.provision(crate::no_log()).await.success());

        let requests = server.requests.lock().unwrap().clone();
        assert!(!requests.iter().any(|request| request.contains("emulator-5554")), "the other emulator was used: {requests:?}");
    }

    fn openemu() -> GuestProfile {
        load_profile(&android_root(), "openemu").unwrap()
    }

    pub(super) fn compat() -> GuestProfile {
        load_profile(&android_root(), "openemu-compat").unwrap()
    }

    /// What the engine itself would decide on the machine running the test, with nothing set.
    fn measured() -> GuestTuning {
        let facts = HostFacts {
            cpus: std::thread::available_parallelism().unwrap().get() as u32,
            total_ram_mb: total_ram_mb(),
            accelerated: true,
            has_window: true,
        };
        tune_for_host(&facts, TuningOverrides::default())
    }

    /// An AVD that has started before: it has userdata, a snapshot, and the marker that vouches
    /// for it.
    fn booted_avd(dir: &Path, engine: &SdkEngine, profile: &GuestProfile) -> (PathBuf, PathBuf) {
        let layout = SdkLayout::new(dir);
        create_avd(&CreateAvdInput {
            layout: &layout,
            android_root: &android_root(),
            profile,
            device: &engine.device().unwrap(),
            tuning: &engine.guest_tuning(profile),
            snapshot_name: SNAPSHOT,
        })
        .unwrap();
        let avd = avd_dir(&layout, &profile.avd_name);
        std::fs::write(avd.join("userdata-qemu.img"), "").unwrap();
        std::fs::create_dir_all(avd.join("snapshots").join(SNAPSHOT)).unwrap();
        let state = avd_state(&layout, &profile.avd_name);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("provisioned_at"), now_iso8601()).unwrap();
        (avd, state)
    }

    // ── What a start uses ────────────────────────────────────────────────────────────────────

    #[test]
    fn with_nothing_set_a_start_uses_the_measured_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let tuning = engine_in(dir.path(), Settings::default()).guest_tuning(&openemu());
        assert_eq!(tuning.cores, measured().cores);
        assert_eq!(tuning.ram_mb, measured().ram_mb);
    }

    #[test]
    fn cores_and_memory_from_settings_reach_the_guest() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings { cores: Some(3.0), ram_mb: Some(5120.0), ..Settings::default() };
        let tuning = engine_in(dir.path(), settings).guest_tuning(&openemu());
        assert_eq!((tuning.cores, tuning.ram_mb), (3, 5120));
    }

    #[test]
    fn the_users_memory_wins_over_a_profiles_hint_and_the_hint_wins_over_the_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(compat().ram_mb, Some(4096), "the shipped compat profile asks for 4 GB");
        assert_eq!(engine_in(dir.path(), Settings::default()).guest_tuning(&compat()).ram_mb, 4096);
        let more = Settings { ram_mb: Some(6144.0), ..Settings::default() };
        assert_eq!(engine_in(dir.path(), more).guest_tuning(&compat()).ram_mb, 6144);
        let cores = Settings { cores: Some(2.0), ..Settings::default() };
        assert_eq!(engine_in(dir.path(), cores).guest_tuning(&compat()).ram_mb, 4096, "setting cores leaves memory to the hint");
    }

    #[test]
    fn automatic_is_what_a_start_would_use_if_nothing_were_set_whatever_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings { cores: Some(2.0), ram_mb: Some(8192.0), ..Settings::default() });
        assert_eq!(engine.automatic_tuning(&openemu()).cores, measured().cores);
        assert_eq!(engine.automatic_tuning(&openemu()).ram_mb, measured().ram_mb);
        assert_eq!(engine.automatic_tuning(&compat()).ram_mb, 4096);
    }

    #[test]
    fn the_interface_size_replaces_the_devices_density_and_nothing_else_about_it() {
        let dir = tempfile::tempdir().unwrap();
        let stock = engine_in(dir.path(), Settings::default()).device().unwrap();
        let larger = engine_in(dir.path(), Settings { density: Some(320), ..Settings::default() }).device().unwrap();
        assert_eq!(stock.lcd_density, Some(240), "the generic device ships at 240 dpi");
        assert_eq!(larger.lcd_density, Some(320));
        assert_eq!((larger.lcd_width, larger.lcd_height), (stock.lcd_width, stock.lcd_height));
        assert_eq!(larger.props, stock.props);
    }

    // ── A snapshot does not outlive the hardware it was taken on ─────────────────────────────

    #[test]
    fn a_start_on_the_same_hardware_keeps_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let profile = openemu();
        let (avd, state) = booted_avd(dir.path(), &engine, &profile);
        assert!(!engine.forget_other_hardware(&profile, &engine.guest_tuning(&profile)).unwrap());
        assert!(avd.join("snapshots").join(SNAPSHOT).exists());
        assert!(state.join("provisioned_at").exists());
    }

    #[test]
    fn other_hardware_drops_the_snapshot_and_the_marker_and_keeps_the_users_data() {
        for (what, change) in [
            ("more cores", Settings { cores: Some(2.0), ..Settings::default() }),
            ("more memory", Settings { ram_mb: Some(6144.0), ..Settings::default() }),
            ("another interface size", Settings { density: Some(320), ..Settings::default() }),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let profile = openemu();
            let (avd, state) = booted_avd(dir.path(), &engine_in(dir.path(), Settings::default()), &profile);
            let changed = engine_in(dir.path(), change);
            assert!(changed.forget_other_hardware(&profile, &changed.guest_tuning(&profile)).unwrap(), "{what}");
            assert!(!avd.join("snapshots").exists(), "{what}: the snapshot would be refused on this hardware");
            assert!(!state.join("provisioned_at").exists(), "{what}: so the start provisions again and saves a new one");
            assert!(avd.join("userdata-qemu.img").exists(), "{what}: apps and files are not hardware");
        }
    }

    #[test]
    fn a_start_provisions_a_device_that_was_never_prepared() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let fast = load_profile(&android_root(), "fast").unwrap();
        let due = || engine.provisioning_due(&fast.avd_name, false, false, false);
        assert!(due().is_some(), "a device that does not exist yet is created by the start");
        {
            let _provisioning = Provisioning::begin(&engine);
            assert_eq!(due(), None, "the start belongs to a provision already");
        }
        let (avd, state) = booted_avd(dir.path(), &engine, &fast);
        assert_eq!(due(), None);
        std::fs::remove_file(state.join("provisioned_at")).unwrap();
        assert!(due().is_some());

        booted_avd(dir.path(), &engine, &fast);
        engine.forget_deleted_device(&fast.avd_name).unwrap();
        assert_eq!(due(), None);
        std::fs::remove_dir_all(&avd).unwrap();
        engine.forget_deleted_device(&fast.avd_name).unwrap();
        assert!(due().is_some(), "the device was deleted, and the one made in its place is new");
    }

    #[test]
    fn an_avd_that_has_never_started_has_nothing_to_forget() {
        let dir = tempfile::tempdir().unwrap();
        let profile = openemu();
        let first = engine_in(dir.path(), Settings::default());
        create_avd(&CreateAvdInput {
            layout: first.layout(),
            android_root: &android_root(),
            profile: &profile,
            device: &first.device().unwrap(),
            tuning: &first.guest_tuning(&profile),
            snapshot_name: SNAPSHOT,
        })
        .unwrap();
        let changed = engine_in(dir.path(), Settings { cores: Some(2.0), ..Settings::default() });
        assert!(!changed.forget_other_hardware(&profile, &changed.guest_tuning(&profile)).unwrap());
        let fast = load_profile(&android_root(), "fast").unwrap();
        assert!(!changed.forget_other_hardware(&fast, &measured()).unwrap(), "nor does one that does not exist");
    }

    #[test]
    fn the_comparison_is_on_hardware_alone_not_the_snapshot_keys() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let profile = openemu();
        let (avd, _) = booted_avd(dir.path(), &engine, &profile);
        let config = avd.join("config.ini");
        // What a start writes once a snapshot exists.
        let text = std::fs::read_to_string(&config).unwrap();
        let rewritten: Vec<String> = split_lines(&text)
            .into_iter()
            .map(|line| match line {
                l if l.starts_with("fastboot.forceColdBoot=") => "fastboot.forceColdBoot=no".to_owned(),
                l if l.starts_with("fastboot.forceFastBoot=") => "fastboot.forceFastBoot=yes".to_owned(),
                l => l.to_owned(),
            })
            .collect();
        std::fs::write(&config, rewritten.join("\n")).unwrap();
        assert!(!engine.forget_other_hardware(&profile, &engine.guest_tuning(&profile)).unwrap());
    }

    // ── Starting ─────────────────────────────────────────────────────────────────────────────

    /// Everything a start of `fast` looks for on disk, around an emulator that closes at once.
    fn installed(dir: &Path) -> (SdkLayout, GuestProfile) {
        let layout = SdkLayout::new(dir);
        let fast = load_profile(&android_root(), "fast").unwrap();
        let image = system_image_path(&layout, &fast.image_tag, fast.api_level);
        for file in [&layout.emulator, &image] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        }
        std::fs::write(&image, "").unwrap();
        let name = if cfg!(windows) { "test_child.exe" } else { "test_child" };
        let exe = std::env::current_exe().unwrap();
        let child = exe.ancestors().map(|dir| dir.join("examples").join(name)).find(|path| path.exists());
        std::fs::copy(child.expect("cargo test builds examples/test_child"), &layout.emulator).unwrap();
        (layout, fast)
    }

    /// What happened to a start clicked in the app's first second: the machine had not been asked
    /// yet, so Android ran without acceleration and its snapshot was thrown away.
    #[tokio::test]
    async fn a_start_waits_to_know_about_acceleration_before_it_judges_the_snapshot() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let (_, fast) = installed(dir.path());
        let (_, state) = booted_avd(dir.path(), &engine_in(dir.path(), Settings::default()), &fast);

        let answer = Arc::new(AtomicBool::new(false));
        let (read, ask) = (answer.clone(), answer.clone());
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let lines = log.clone();
        let engine = SdkEngine::new(SdkEngineOptions {
            profile: Some("fast".into()),
            accelerated: Arc::new(move || read.load(Ordering::SeqCst)),
            acceleration_known: Some(Arc::new(move || {
                let ask = ask.clone();
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    ask.store(true, Ordering::SeqCst);
                })
            })),
            on_log: Some(Arc::new(move |line| lines.lock().unwrap().push(line.to_owned()))),
            ..options_in(dir.path(), Settings::default())
        });
        assert!(!engine.start(crate::no_log(), false).await.success(), "this emulator closes at once");
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("starting emulator (snapshot, gpu=host, accel=on)"), "{log}");
        assert!(!log.contains("hardware changed"), "{log}");
        assert!(state.join("provisioned_at").exists());
    }

    /// With a snapshot, the first suspect is the snapshot: one damaged enough to crash the emulator
    /// would crash every start. It is dropped, and the boot from scratch that follows is judged.
    #[tokio::test]
    async fn an_emulator_that_closes_at_once_ends_the_start_instead_of_being_waited_for() {
        for with_snapshot in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (_, fast) = installed(dir.path());
            let engine = SdkEngine::new(SdkEngineOptions { profile: Some("fast".into()), ..options_in(dir.path(), Settings::default()) });
            if with_snapshot {
                booted_avd(dir.path(), &engine, &fast);
            }
            let began = Instant::now();
            let started = engine.start(crate::no_log(), false).await;
            assert!(!started.success());
            assert!(started.stderr.join(" ").contains("closed before Android started"), "{:?}", started.stderr);
            assert!(began.elapsed() < Duration::from_secs(60), "took {:?}", began.elapsed());
            assert!(!engine.has_snapshot(&fast.avd_name), "with_snapshot={with_snapshot}");
        }
    }

    /// Else the next start would go back to it, and undo everything that was done in Android since.
    #[tokio::test]
    async fn a_restart_throws_away_what_was_saved_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_, fast) = installed(dir.path());
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let lines = log.clone();
        let engine = SdkEngine::new(SdkEngineOptions {
            profile: Some("fast".into()),
            on_log: Some(Arc::new(move |line| lines.lock().unwrap().push(line.to_owned()))),
            ..options_in(dir.path(), Settings::default())
        });
        let (_, state) = booted_avd(dir.path(), &engine, &fast);
        assert!(!engine.start(crate::no_log(), true).await.success(), "this emulator closes at once");
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("starting emulator (cold"), "{log}");
        assert!(!engine.has_snapshot(&fast.avd_name) && state.join("provisioned_at").exists());
    }

    #[test]
    fn the_emulators_own_errors_explain_why_it_closed() {
        assert_eq!(emulator_error("FATAL        | Not enough space | on C:"), Some("Not enough space | on C:"));
        assert_eq!(emulator_error("ERROR        | The emulator hardware cannot load snapshot: default_boot"), Some("The emulator hardware cannot load snapshot: default_boot"));
        assert_eq!(emulator_error("WARNING      | Please update the emulator"), None);
        assert_eq!(emulator_error("WHPX on Windows 10.0.26300 detected."), None);
    }

    #[test]
    fn what_was_lost_when_the_guest_was_saved_is_put_back_before_it_is_restored() {
        use oe_formats::testing::{snapshot_disk, SavedProcessor};
        let saved = |handling: &[u8], waiting: &[u8], requests| snapshot_disk(SNAPSHOT, Some(&[SavedProcessor { handling, waiting, requests }]));
        let dir = tempfile::tempdir().unwrap();
        let said = Arc::new(Mutex::new(Vec::new()));
        let mut options = options_in(dir.path(), Settings::default());
        options.on_log = Some(Arc::new({
            let said = said.clone();
            move |line: &str| said.lock().unwrap().push(line.to_owned())
        }));
        let engine = SdkEngine::new(options);
        let (avd, _) = booted_avd(dir.path(), &engine, &openemu());
        // Every disk has the snapshot. One of them has the guest itself.
        std::fs::write(avd.join("cache.img.qcow2"), saved(&[34], &[40], 0)).unwrap();
        std::fs::write(avd.join("userdata-qemu.img.qcow2"), snapshot_disk(SNAPSHOT, None)).unwrap();
        for _ in 0..2 {
            engine.mend_snapshot(&openemu().avd_name);
            assert!(std::fs::read(avd.join("cache.img.qcow2")).unwrap() == saved(&[], &[34, 40], 2));
        }
        let said = said.lock().unwrap();
        assert!(matches!(&said[..], [once] if once.contains("in the middle of 1 interrupt")), "{said:?}");
    }

    /// The PC went off, or the emulator was ended, with Android running.
    #[tokio::test]
    async fn a_snapshot_from_before_the_last_run_is_not_gone_back_to() {
        for saved_since in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (_, fast) = installed(dir.path());
            let log = Arc::new(Mutex::new(Vec::<String>::new()));
            let lines = log.clone();
            let engine = SdkEngine::new(SdkEngineOptions {
                profile: Some("fast".into()),
                on_log: Some(Arc::new(move |line| lines.lock().unwrap().push(line.to_owned()))),
                ..options_in(dir.path(), Settings::default())
            });
            booted_avd(dir.path(), &engine, &fast);
            let ram = snapshot_dir(engine.layout(), &fast.avd_name, SNAPSHOT).join("ram.bin");
            let write = |path: &Path, seconds_ago| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let file = std::fs::File::create(path).unwrap();
                file.set_modified(std::time::SystemTime::now() - Duration::from_secs(seconds_ago)).unwrap();
            };
            write(&engine.state_dir(&fast.avd_name).unwrap().join("running_since"), 100);
            write(&ram, if saved_since { 50 } else { 200 });
            let _ = engine.start(crate::no_log(), false).await;
            let log = log.lock().unwrap().join("\n");
            assert_eq!(log.contains("starting emulator (snapshot"), saved_since, "{log}");
        }
    }

    #[test]
    fn dropping_a_snapshot_that_hung_keeps_the_setup_that_is_not_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let (avd, state) = booted_avd(dir.path(), &engine, &openemu());
        engine.drop_snapshot(&openemu().avd_name).unwrap();
        assert!(!avd.join("snapshots").exists());
        assert!(state.join("provisioned_at").exists(), "or every hung restore would mean setting Android up again");
        assert!(avd.join("userdata-qemu.img").exists());
        engine.drop_snapshot(&openemu().avd_name).expect("nothing to drop is not an error");
    }

    // ── Markers ──────────────────────────────────────────────────────────────────────────────

    #[test]
    fn a_stale_pid_file_is_cleared_rather_than_believed() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let file = engine.pid_file("Some_AVD");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // This test's own pid: certainly running, and certainly not an emulator.
        std::fs::write(&file, std::process::id().to_string()).unwrap();
        assert_eq!(engine.recorded_pid("Some_AVD"), None, "a pid held by another program is not the guest");
        assert!(!file.exists(), "and the file is cleared so it is not re-checked on every poll");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "not a pid").unwrap();
        assert_eq!(engine.recorded_pid("Some_AVD"), None);
    }

    /// Windows hands a closed emulator's pid to whatever starts next, another emulator included.
    /// Going by the recorded pid alone, Stop would have ended that one.
    #[cfg(windows)]
    #[test]
    fn a_recorded_pid_that_now_runs_an_avd_of_another_folder_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let (layout, _) = installed(dir.path());
        let mut other = std::process::Command::new(&layout.emulator).args(["sleep", "20000"]).spawn().unwrap();
        let file = engine.pid_file("Some_AVD");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, other.id().to_string()).unwrap();
        let unplaced = engine.recorded_pid("Some_AVD");

        let running = engine.emulator_home().join("avd").join("running");
        std::fs::create_dir_all(&running).unwrap();
        let discovery = "avd.name=Some_AVD\navd.dir=C:\\Elsewhere\\avd\\Some_AVD.avd\nport.serial=5556\n";
        std::fs::write(running.join(format!("pid_{}.ini", other.id())), discovery).unwrap();
        let elsewhere = engine.recorded_pid("Some_AVD");
        let _ = other.kill();
        let _ = other.wait();

        assert_eq!(unplaced, Some(other.id()), "an emulator that has not said where it runs yet is taken at the file's word");
        assert_eq!(elsewhere, None);
        assert!(!file.exists());
    }

    #[test]
    fn provisioning_stands_for_a_stock_image_on_the_marker_alone() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let fast = load_profile(&android_root(), "fast").unwrap();
        assert_eq!(engine.is_provisioned(&fast, None), None);
        let state = avd_state(engine.layout(), &fast.avd_name);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("provisioned_at"), "2026-08-24T10:00:00.000Z\n").unwrap();
        assert_eq!(engine.is_provisioned(&fast, None).as_deref(), Some("2026-08-24T10:00:00.000Z"));
    }

    #[test]
    fn for_our_rom_provisioning_must_have_been_against_this_build() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_in(dir.path(), Settings::default());
        let profile = openemu();
        let recipe = recipe_for_profile(&profile).unwrap().expect("openemu is built from a recipe");
        let state = avd_state(engine.layout(), &profile.avd_name);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("provisioned_at"), "2026-08-24T10:00:00.000Z").unwrap();
        // No ROM built and no id recorded: the two agree on "none", as they did in the TypeScript.
        assert!(engine.is_provisioned(&profile, Some(&recipe)).is_some());
        std::fs::write(state.join("rom_id"), "an-older-build").unwrap();
        assert_eq!(engine.is_provisioned(&profile, Some(&recipe)), None, "a marker from another build does not count");
    }

    #[test]
    fn a_snapshot_refusal_is_recognised_in_either_wording() {
        assert!(is_snapshot_refusal("WARNING | Cannot load snapshot default_boot"));
        assert!(is_snapshot_refusal("ERROR: failed to load snapshot"));
        assert!(!is_snapshot_refusal("INFO | Successfully loaded snapshot 'default_boot'"));
    }
}
