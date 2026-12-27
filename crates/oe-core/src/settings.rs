//! Everything the user can change, kept in `settings.json` in the same shape the Electron app wrote.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use oe_engine::host::MAX_CORES;
use oe_engine::profiles::ProfileId;
use oe_engine::sdk::dependencies::size_of;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

/// The device identities a guest can report as: the file names in `android/devices/`.
///
/// Not cosmetic: stock images identify as brand "Android", model "mainline", and plenty of apps
/// treat that as an emulator and refuse to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DeviceId {
    #[default]
    #[serde(rename = "generic")]
    Generic,
    #[serde(rename = "pixel_5")]
    Pixel5,
    #[serde(rename = "redmi_note_11")]
    RedmiNote11,
}

impl DeviceId {
    pub const ALL: [DeviceId; 3] = [DeviceId::Generic, DeviceId::Pixel5, DeviceId::RedmiNote11];

    pub fn id(self) -> &'static str {
        match self {
            DeviceId::Generic => "generic",
            DeviceId::Pixel5 => "pixel_5",
            DeviceId::RedmiNote11 => "redmi_note_11",
        }
    }

    pub fn parse(value: &str) -> Option<DeviceId> {
        DeviceId::ALL.into_iter().find(|device| device.id() == value)
    }

    pub fn label(self) -> &'static str {
        match self {
            DeviceId::Generic => "Default",
            DeviceId::Pixel5 => "Pixel 5",
            DeviceId::RedmiNote11 => "Redmi Note 11",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            DeviceId::Generic => "Reports whatever the Android image says. The honest option.",
            DeviceId::Pixel5 => "Reports as a Google Pixel 5. Helps with apps that refuse to run on an emulator.",
            DeviceId::RedmiNote11 => "Reports as a Xiaomi handset. Some games gate features on the manufacturer.",
        }
    }
}

/// `cores` and `ram_mb` are `None` by default, meaning "decide from this machine". `density` is
/// how large Android draws everything; `None` keeps the device's own. The display follows the window,
/// and [`Settings::picture_edge`] only limits how sharp it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub theme: ThemeChoice,
    /// Where the SDK and system images are downloaded. `None` is the default under %LOCALAPPDATA%.
    pub download_root: Option<PathBuf>,
    pub device: DeviceId,
    pub cores: Option<u32>,
    pub ram_mb: Option<u32>,
    pub density: Option<u32>,
    /// Let the emulator show its own window, toolbar and all, instead of keeping it hidden and
    /// showing Android inside ours. Off by default.
    pub emulator_window: bool,
    /// Run Android on our own machine, `open-vmm`, instead of Google's emulator. Off while it is being tried out.
    pub own_machine: bool,
    /// Whether setup has asked, through Windows, to turn hardware acceleration on. It does so once;
    /// after that there is a button for it.
    pub acceleration_asked: bool,
    /// Whether closing the window stops Android too. `None` asks each time.
    pub stop_on_close: Option<bool>,
    /// The most pixels Android draws across the shorter side of its screen. `None` is as many as the window has.
    /// Fewer are less work for the graphics card, and a little less sharp.
    pub picture_edge: Option<u32>,
    /// Show how many pictures a second Android draws.
    pub show_rate: bool,
}

/// What [`Settings::picture_edge`] can be.
pub const PICTURE_EDGES: [u32; 2] = [1080, 720];

/// The ranges the controls offer. A hand-edited file is clamped to a little more, not refused.
pub const RAM_MIN_MB: u32 = 2048;
pub const RAM_MAX_MB: u32 = 16_384;
pub const RAM_STEP_MB: u32 = 512;
/// Windows keeps this much for itself however the slider is set.
pub const RAM_HOST_RESERVE_MB: u32 = 2048;
/// Android's own density buckets run from 160 (large tablets) to 480 (small, sharp phones).
pub const DENSITY_MIN: u32 = 160;
pub const DENSITY_MAX: u32 = 480;
pub const DENSITY_STEP: u32 = 40;

fn clamp_number(value: Option<&Value>, min: u32, max: u32) -> Option<u32> {
    let parsed = match value? {
        Value::Null => return None,
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => {
            let digits: String = text.trim().chars().enumerate().take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && *c == '-')).map(|(_, c)| c).collect();
            digits.parse::<f64>().ok()?
        }
        _ => return None,
    };
    parsed.is_finite().then(|| oe_formats::js_round(parsed).clamp(f64::from(min), f64::from(max)) as u32)
}

fn sanitize_root(value: Option<&Value>) -> Option<PathBuf> {
    let trimmed = value?.as_str()?.trim();
    let path = Path::new(trimmed);
    (!trimmed.is_empty() && (path.is_absolute() || path.has_root())).then(|| path.components().collect())
}

/// Reads whatever is on disk into valid settings: a bad value falls back rather than being kept.
pub fn sanitize(raw: &Value) -> Settings {
    let field = |name: &str| raw.get(name);
    Settings {
        theme: field("theme").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default(),
        download_root: sanitize_root(field("downloadRoot")),
        device: field("device").and_then(Value::as_str).and_then(DeviceId::parse).unwrap_or_default(),
        cores: clamp_number(field("cores"), 1, MAX_CORES),
        ram_mb: clamp_number(field("ramMb"), 1024, 16_384),
        density: clamp_number(field("density"), 120, 640),
        emulator_window: field("emulatorWindow").and_then(Value::as_bool).unwrap_or(false),
        own_machine: field("ownMachine").and_then(Value::as_bool).unwrap_or(false),
        acceleration_asked: field("accelerationAsked").and_then(Value::as_bool).unwrap_or(false),
        stop_on_close: field("stopOnClose").and_then(Value::as_bool),
        picture_edge: field("pictureEdge").and_then(Value::as_u64).and_then(|edge| PICTURE_EDGES.into_iter().find(|known| u64::from(*known) == edge)),
        show_rate: field("showRate").and_then(Value::as_bool).unwrap_or(false),
    }
}

pub struct SettingsStore {
    file: PathBuf,
    current: Mutex<Settings>,
}

impl SettingsStore {
    pub fn new(file: impl Into<PathBuf>) -> SettingsStore {
        let file = file.into();
        let current = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|raw| sanitize(&raw))
            .unwrap_or_default();
        SettingsStore { file, current: Mutex::new(current) }
    }

    pub fn get(&self) -> Settings {
        self.current.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Applies a change, re-checks every value, and saves. A failed write keeps the change for this
    /// session rather than losing it.
    pub fn update(&self, change: impl FnOnce(&mut Settings)) -> Settings {
        let mut settings = self.get();
        change(&mut settings);
        let settings = sanitize(&serde_json::to_value(&settings).unwrap_or(Value::Null));
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = settings.clone();
        if let Ok(text) = serde_json::to_string_pretty(&settings) {
            if let Some(dir) = self.file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = self.file.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &self.file);
            }
        }
        settings
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveResult {
    pub ok: bool,
    /// What happened, in a sentence the UI can show directly.
    pub message: String,
    pub moved_bytes: u64,
}

fn move_bytes_text(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1} GB", value / GB)
    } else if value >= MB {
        format!("{} MB", oe_formats::js_round(value / MB))
    } else {
        format!("{} KB", oe_formats::js_round(value / 1024.0).max(1.0))
    }
}

/// Copies a file, and leaves out what was never written in it: Android's disks are files of many
/// gigabytes, nearly all of them holes, which a plain copy would fill in.
fn copy_file(from: &Path, to: &Path, copied: &dyn Fn(u64)) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
        const PIECE: usize = 64 * 1024;
        let about = std::fs::metadata(from)?;
        if about.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
            let (mut source, mut target) = (std::fs::File::open(from)?, std::fs::File::create(to)?);
            // Not every drive can have holes. There the file takes its full size.
            let _ = oe_win::system::make_sparse(&target);
            target.set_len(about.len())?;
            let mut buffer = vec![0; 16 * PIECE];
            loop {
                let read = source.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                for piece in buffer[..read].chunks(PIECE) {
                    if piece.iter().all(|byte| *byte == 0) {
                        target.seek(SeekFrom::Current(piece.len() as i64))?;
                    } else {
                        target.write_all(piece)?;
                    }
                }
                copied(read as u64);
            }
            return target.set_modified(about.modified()?);
        }
    }
    copied(std::fs::copy(from, to)?);
    Ok(())
}

fn copy_dir_all(from: &Path, to: &Path, copied: &dyn Fn(u64)) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target, copied)?;
        } else {
            copy_file(&entry.path(), &target, copied)?;
        }
    }
    Ok(())
}

/// Deletes what it can of `dir`. Windows keeps the files of a program that is running, and the app's
/// own adb runs from the download folder.
fn remove_what_goes(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_what_goes(&entry.path());
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// Moves to another drive, which only a copy reaches. The old files go once all of them are in the
/// new folder: from then on the move is done, whatever Windows keeps of the old one. A copy that
/// fails, or that the app was closed in the middle of, leaves the old folder as it was, and the new
/// one free to be chosen again.
fn move_across_drives(from: &Path, to: &Path, copied: &dyn Fn(u64), arrived: &dyn Fn()) -> std::io::Result<()> {
    let mut unfinished = to.as_os_str().to_owned();
    unfinished.push(".moving");
    let unfinished = PathBuf::from(unfinished);
    if unfinished.exists() {
        std::fs::remove_dir_all(&unfinished)?;
    }
    if let Err(error) = copy_dir_all(from, &unfinished, copied).and_then(|()| oe_formats::builder::rename_patiently(&unfinished, to)) {
        let _ = std::fs::remove_dir_all(&unfinished);
        return Err(error);
    }
    arrived();
    remove_what_goes(from);
    Ok(())
}

/// Moves the download folder: a rename where it can, a copy across drives where it cannot. Refuses
/// a destination that already holds files rather than mixing two trees.
///
/// `progress` is told the bytes copied and the bytes there are. `arrived` is called once `to` is the
/// folder to use, and before anything is deleted from `from`: the app may be closed at any moment.
pub fn move_download_root(from: &Path, to: &Path, progress: &dyn Fn(u64, u64), arrived: &dyn Fn()) -> MoveResult {
    let done = |ok: bool, message: String, moved_bytes: u64| MoveResult { ok, message, moved_bytes };
    if std::path::absolute(from).ok() == std::path::absolute(to).ok() {
        return done(true, "That is already the current location.".into(), 0);
    }
    if !from.exists() {
        arrived();
        return done(true, "Nothing had been downloaded yet, so there was nothing to move.".into(), 0);
    }
    let bytes = size_of(from);
    if std::fs::read_dir(to).is_ok_and(|mut entries| entries.next().is_some()) {
        return done(false, format!("{} already contains files. Choose an empty folder.", to.display()), 0);
    }
    if let Some(parent) = to.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // An empty destination folder would make the rename fail; it is replaced, not merged into.
    let _ = std::fs::remove_dir(to);
    match std::fs::rename(from, to) {
        Ok(()) => {
            arrived();
            return done(true, format!("Moved {} to {}.", move_bytes_text(bytes), to.display()), bytes);
        }
        // ERROR_NOT_SAME_DEVICE: another drive, which only a copy crosses.
        Err(error) if error.raw_os_error() != Some(17) && error.raw_os_error() != Some(18) => {
            return done(false, format!("Could not move the files: {error}"), 0);
        }
        Err(_) => {}
    }
    let so_far = std::cell::Cell::new(0);
    let copied = |more| {
        so_far.set(so_far.get() + more);
        progress(so_far.get(), bytes);
    };
    match move_across_drives(from, to, &copied, arrived) {
        Ok(()) => {
            let left = match from.exists() {
                true => format!(" A few files in use were left in {}; they are no longer needed.", from.display()),
                false => String::new(),
            };
            done(true, format!("Moved {} to {}.{left}", move_bytes_text(bytes), to.display()), bytes)
        }
        Err(error) => done(false, format!("Could not copy the files: {error}"), 0),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorageUsage {
    /// Where the runtime keeps the SDK, images, and per-guest state.
    pub root: PathBuf,
    pub total_bytes: u64,
    /// Archives and scratch that freeing space would remove.
    pub reclaimable_bytes: u64,
    /// The versions of Android that are here, and how much would be free without each: its phones and its images.
    pub versions: Vec<(ProfileId, u64)>,
}

pub fn storage_usage(root: &Path, reclaimable: &[PathBuf], versions: &[(ProfileId, Vec<PathBuf>)]) -> StorageUsage {
    let sum = |paths: &[PathBuf]| paths.iter().map(|path| size_of(path)).sum();
    StorageUsage {
        root: root.to_owned(),
        total_bytes: size_of(root),
        reclaimable_bytes: sum(reclaimable),
        versions: versions.iter().map(|(profile, folders)| (*profile, sum(folders))).filter(|(_, bytes)| *bytes > 0).collect(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_missing_or_broken_file_gives_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(SettingsStore::new(dir.path().join("settings.json")).get(), Settings::default());
        std::fs::write(dir.path().join("broken.json"), "{not json").unwrap();
        assert_eq!(SettingsStore::new(dir.path().join("broken.json")).get(), Settings::default());
    }

    #[test]
    fn out_of_range_values_are_clamped_and_unknown_ones_fall_back() {
        let settings = sanitize(&json!({
            "theme": "purple", "device": "pixel_5", "cores": 99, "ramMb": "3000", "density": 12.6, "downloadRoot": "relative\\path"
        }));
        assert_eq!(settings.theme, ThemeChoice::System);
        assert_eq!(settings.device, DeviceId::Pixel5);
        assert_eq!(settings.cores, Some(MAX_CORES));
        assert_eq!(settings.ram_mb, Some(3000));
        assert_eq!(settings.density, Some(120));
        assert_eq!(settings.download_root, None, "only an absolute folder is a place to download to");
    }

    #[test]
    fn the_emulators_own_window_stays_hidden_unless_switched_on() {
        assert!(!sanitize(&json!({})).emulator_window, "off by default");
        assert!(!sanitize(&json!({ "emulatorWindow": "yes" })).emulator_window, "only a real true switches it on");
        assert!(sanitize(&json!({ "emulatorWindow": true })).emulator_window);
        assert!(!sanitize(&json!({})).own_machine, "off until it is as good");
        assert!(sanitize(&json!({ "ownMachine": true })).own_machine);
    }

    #[test]
    fn changes_are_saved_in_the_electron_apps_shape_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let store = SettingsStore::new(&file);
        store.update(|settings| {
            settings.theme = ThemeChoice::Dark;
            settings.cores = Some(4);
            settings.download_root = Some(PathBuf::from(r"D:\Android"));
        });
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"theme\": \"dark\"") && text.contains("\"ramMb\": null") && text.contains("\"device\": \"generic\""), "{text}");
        let reread = SettingsStore::new(&file).get();
        assert_eq!((reread.theme, reread.cores), (ThemeChoice::Dark, Some(4)));
    }

    #[test]
    fn moving_the_download_folder_refuses_a_full_destination_and_moves_into_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("old");
        std::fs::create_dir_all(from.join("sdk")).unwrap();
        std::fs::write(from.join("sdk").join("a.bin"), vec![0u8; 2048]).unwrap();
        let full = dir.path().join("full");
        std::fs::create_dir_all(&full).unwrap();
        std::fs::write(full.join("x"), "x").unwrap();
        let arrivals = std::cell::Cell::new(0);
        let move_to = |from: &Path, to: &Path| move_download_root(from, to, &|_, _| {}, &|| arrivals.set(arrivals.get() + 1));
        assert!(!move_to(&from, &full).ok);
        assert_eq!(arrivals.get(), 0);

        let to = dir.path().join("new");
        std::fs::create_dir_all(&to).unwrap();
        let moved = move_to(&from, &to);
        assert!(moved.ok, "{}", moved.message);
        assert_eq!(arrivals.get(), 1);
        assert_eq!(moved.moved_bytes, 2048);
        assert!(to.join("sdk").join("a.bin").exists() && !from.exists());
        assert!(move_to(&dir.path().join("never"), &dir.path().join("x")).message.contains("nothing to move"));
    }

    #[cfg(windows)]
    mod to_another_drive {
        use std::os::windows::fs::OpenOptionsExt;

        use super::*;

        const FILES: [&str; 3] = ["avd/userdata.img", "sdk/platform-tools/adb.exe", "state/provisioned_at"];

        fn a_download(root: &Path) -> bool {
            FILES.iter().all(|file| {
                std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
                std::fs::write(root.join(file), file).is_ok()
            })
        }

        fn held(file: PathBuf, share: u32) -> std::fs::File {
            std::fs::OpenOptions::new().read(true).share_mode(share).open(file).unwrap()
        }

        /// A move to another drive deleted the device from the old folder until it came to a file it
        /// could not delete, then said that nothing had been copied, and the app went on without it.
        #[test]
        fn a_move_to_another_drive_is_done_once_everything_is_copied() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("old"), dir.path().join("new"));
            assert!(a_download(&from));
            const FILE_SHARE_READ: u32 = 1;
            let _running = held(from.join(FILES[1]), FILE_SHARE_READ);
            let copied = std::cell::Cell::new(0);
            let whole = || assert!(FILES.iter().all(|file| from.join(file).exists() && to.join(file).exists()), "nothing is deleted yet");
            move_across_drives(&from, &to, &|more| copied.set(copied.get() + more), &whole).unwrap();
            assert_eq!(copied.get(), FILES.map(str::len).iter().sum::<usize>() as u64);
            assert!(FILES.iter().all(|file| std::fs::read_to_string(to.join(file)).unwrap() == *file));
            assert_eq!(FILES.map(|file| from.join(file).exists()), [false, true, false], "only what is in use is left");
        }

        #[test]
        fn a_copy_that_fails_leaves_the_old_folder_whole_and_the_new_one_free() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("old"), dir.path().join("new"));
            assert!(a_download(&from));
            let unreadable = held(from.join(FILES[2]), 0);
            // What a copy left that the app was closed in the middle of.
            std::fs::create_dir_all(dir.path().join("new.moving/sdk")).unwrap();
            let never = || panic!("it has not arrived");
            assert!(move_across_drives(&from, &to, &|_| {}, &never).is_err());
            drop(unreadable);
            assert!(FILES.iter().all(|file| from.join(file).exists()) && !to.exists());
            assert!(move_across_drives(&from, &to, &|_| {}, &|| {}).is_ok() && !from.exists(), "and then it can be tried again");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "nothing is left beside it");
        }

        #[test]
        fn the_holes_of_a_disk_stay_holes() {
            use std::io::{Seek, SeekFrom, Write};
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("userdata.img"), dir.path().join("copy.img"));
            const SIZE: u64 = 3 << 30;
            {
                let mut disk = std::fs::File::create(&from).unwrap();
                oe_win::system::make_sparse(&disk).unwrap();
                disk.set_len(SIZE).unwrap();
                for (at, what) in [(0, b"first"), (70_000, b"again"), (SIZE - 5, b"last!")] {
                    disk.seek(SeekFrom::Start(at)).unwrap();
                    disk.write_all(what).unwrap();
                }
            }
            let free = oe_win::system::free_space(dir.path()).unwrap();
            copy_file(&from, &to, &|_| {}).unwrap();
            let taken = free.saturating_sub(oe_win::system::free_space(dir.path()).unwrap());
            assert!(taken < SIZE / 2, "{taken} bytes were taken");
            assert_eq!(std::fs::metadata(&to).unwrap().len(), SIZE);
            let mut copy = std::fs::File::open(&to).unwrap();
            for (at, what) in [(0, b"first"), (70_000, b"again"), (SIZE - 5, b"last!")] {
                let mut read = [0; 5];
                copy.seek(SeekFrom::Start(at)).unwrap();
                std::io::Read::read_exact(&mut copy, &mut read).unwrap();
                assert_eq!(&read, what);
            }
        }
    }
}
