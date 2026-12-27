//! Everything the SDK engine needs on disk, acquired in one pass.
//!
//! Replaces `fetch_android.sh`, which downloaded a JDK and `cmdline-tools` in order to run
//! `sdkmanager`, which then downloaded the packages one at a time. Here the packages come straight
//! from the manifest, three at a time, resumable, and the JRE and command-line tools stop being
//! needed at all.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::download::{download_all, no_answer, DigestAlgorithm, DownloadOptions, DownloadSpec, ProgressHandler};
use crate::env_file::GuestProfile;
use crate::layout::SdkLayout;
use crate::sdk::licenses::is_accepted;
use crate::sdk::repository::{parse_repository, sys_img_manifest_for, HostOs, SdkArchive, SdkLicense, REPOSITORY_URL};
use crate::{err, fail, LogHandler, LogStream, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyPlan {
    pub archives: Vec<SdkArchive>,
    /// The licences Google gives these packages out under.
    pub licenses: Vec<SdkLicense>,
    pub total_bytes: u64,
}

/// A licence nobody has agreed to on this PC yet, and the packages that come under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenLicense {
    pub license: SdkLicense,
    pub packages: Vec<String>,
}

impl DependencyPlan {
    /// `licenses` may have more than these packages come under; the rest is left out.
    fn of(archives: Vec<SdkArchive>, mut licenses: Vec<SdkLicense>) -> DependencyPlan {
        licenses.retain(|license| archives.iter().any(|archive| archive.license_id.as_ref() == Some(&license.id)));
        let total_bytes = archives.iter().map(|a| a.size_bytes).sum();
        DependencyPlan { archives, licenses, total_bytes }
    }

    /// This plan without what is already on this PC: what there is to download.
    ///
    /// Another Android version needs its own image and nothing else. Fetching the emulator and adb
    /// again cost half a gigabyte, and then every such switch failed: the app's own adb server runs
    /// from that folder for as long as Windows does, and Windows does not let a running program's
    /// folder be replaced.
    pub fn missing_from(self, layout: &SdkLayout) -> DependencyPlan {
        DependencyPlan::of(self.archives.into_iter().filter(|archive| !is_installed(layout, &archive.path)).collect(), self.licenses)
    }

    /// The licences somebody has to agree to before any of this is downloaded: those with no
    /// agreement to these very words on record.
    pub fn open_licenses(&self, layout: &SdkLayout) -> Result<Vec<OpenLicense>> {
        let mut open = Vec::new();
        for license in &self.licenses {
            if !is_accepted(&layout.sdk_root, license)? {
                let under_it = self.archives.iter().filter(|archive| archive.license_id.as_ref() == Some(&license.id));
                open.push(OpenLicense { license: license.clone(), packages: under_it.map(|archive| archive.display_name.clone()).collect() });
            }
        }
        Ok(open)
    }

    /// The room downloading and unpacking this still takes. An archive stays until it is unpacked,
    /// and Google's unpack to about two and a half times their size. What has been downloaded
    /// already, on an earlier try, takes no more.
    fn room_needed(&self, layout: &SdkLayout) -> u64 {
        let here: u64 = self
            .archives
            .iter()
            .filter_map(|archive| archive_paths(layout, archive).ok())
            .map(|(zip, _)| [with_suffix(&zip, ".part"), zip].iter().filter_map(|file| file.metadata().ok()).map(|file| file.len()).max().unwrap_or(0))
            .sum();
        (self.total_bytes / 2 * 7).saturating_sub(here)
    }
}

/// Whether a package is in the SDK. Its folder appears only once it is whole (see
/// [`extract_into`]), so the file the app looks for elsewhere stands for all of it.
fn is_installed(layout: &SdkLayout, path: &str) -> bool {
    match path {
        "platform-tools" => layout.adb.exists(),
        "emulator" => layout.emulator.exists(),
        // Every one of Google's packages says what it is in `source.properties`.
        path => {
            let sign = if path.starts_with("system-images;") { "system.img" } else { "source.properties" };
            package_dir(layout, path).is_ok_and(|dir| dir.join(sign).exists())
        }
    }
}

/// The packages a profile needs, as Google's lists name them.
///
/// `platform-tools` carries adb; `emulator` is the emulator itself; the platform and the system
/// image are what the AVD is created against.
fn packages_of(profile: &GuestProfile) -> [String; 4] {
    // A derived image (`openemu`) is built here, not downloaded; what the repository has to supply
    // is the stock image it is built from, at the profile's API level, which is also the base's.
    let image_tag = profile.base_image_tag.as_deref().unwrap_or(&profile.image_tag);
    let api = profile.api_level;
    [
        "platform-tools".to_owned(),
        "emulator".to_owned(),
        format!("platforms;android-{api}"),
        format!("system-images;android-{api};{image_tag};x86_64"),
    ]
}

/// About how much `profile` still has to download on this PC, in bytes, without asking Google: what
/// its packages weighed in December 2026. They change by a few per cent from release to release.
pub fn download_size(layout: &SdkLayout, profile: &GuestProfile) -> u64 {
    let weight = |path: &str| match path {
        "platform-tools" => 8_000_000,
        "emulator" => 457_000_000,
        "system-images;android-30;default;x86_64" => 676_000_000,
        "system-images;android-30;google_apis;x86_64" => 1_438_000_000,
        "system-images;android-30;google_apis_playstore;x86_64" => 1_404_000_000,
        "system-images;android-34;google_apis;x86_64" => 1_564_000_000,
        image if image.starts_with("system-images;") => 1_500_000_000,
        _platform => 60_000_000,
    };
    packages_of(profile).iter().filter(|path| !is_installed(layout, path)).map(|path| weight(path)).sum()
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String> {
    let response = client.get(url).send().await.map_err(|error| err!("{}", no_answer(url, &error)))?;
    if !response.status().is_success() {
        fail!("{url} answered with status {}", response.status().as_u16());
    }
    response.text().await.map_err(|error| err!("could not read {url}: {error}"))
}

/// The packages a profile needs, picked out of the two manifests.
pub fn plan_from_manifests(profile: &GuestProfile, main_xml: &str, sys_xml: &str, host: HostOs) -> Result<DependencyPlan> {
    let image_tag = profile.base_image_tag.as_deref().unwrap_or(&profile.image_tag);
    let main = parse_repository(main_xml, host, REPOSITORY_URL);
    let sys = parse_repository(sys_xml, host, sys_img_manifest_for(image_tag));

    let (mut archives, mut licenses) = (Vec::new(), Vec::new());
    for coordinate in packages_of(profile) {
        let source = if coordinate.starts_with("system-images;") { &sys } else { &main };
        // Naming the missing coordinate matters: "the download failed" sends someone to check
        // their network, when the real cause is a manifest that no longer carries this API level.
        let Some(archive) = source.packages.get(&coordinate) else {
            fail!("the SDK manifest has no package \"{coordinate}\" for {}", host.name());
        };
        // Nobody can agree to a licence that cannot be shown, so one without its words is no
        // reason to go on without it.
        if let Some(id) = &archive.license_id {
            let Some(license) = source.licenses.get(id) else {
                fail!("the SDK manifest does not have the licence \"{id}\" that \"{coordinate}\" comes under");
            };
            if !licenses.contains(license) {
                licenses.push(license.clone());
            }
        }
        archives.push(archive.clone());
    }
    Ok(DependencyPlan::of(archives, licenses))
}

/// Which packages this profile needs, with URLs and digests resolved. The system image lives in a
/// *different* manifest per image tag, which is why two documents are fetched.
pub async fn resolve_dependencies(profile: &GuestProfile, client: &reqwest::Client) -> Result<DependencyPlan> {
    let image_tag = profile.base_image_tag.as_deref().unwrap_or(&profile.image_tag);
    let (main, sys) = tokio::try_join!(fetch_text(client, REPOSITORY_URL), fetch_text(client, sys_img_manifest_for(image_tag)))?;
    plan_from_manifests(profile, &main, &sys, HostOs::current())
}

fn sanitize_segment(segment: &str) -> Result<&str> {
    // Coordinates come from Google's manifest, but they become filesystem paths, so they are
    // matched rather than trusted.
    if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-') {
        fail!("unsafe package segment: {segment}");
    }
    Ok(segment)
}

/// The directory a package must end up as.
///
/// A package coordinate maps directly onto the SDK's directory layout: `platforms;android-30`
/// becomes `platforms/android-30`, and `system-images;android-30;default;x86_64` becomes the
/// matching four-deep path. `platform-tools` and `emulator` have a single segment.
fn package_dir(layout: &SdkLayout, path: &str) -> Result<PathBuf> {
    let mut dir = layout.sdk_root.clone();
    for segment in path.split(';') {
        dir.push(sanitize_segment(segment)?);
    }
    Ok(dir)
}

/// Where a package's zip lands, and the directory it must end up as.
fn archive_paths(layout: &SdkLayout, archive: &SdkArchive) -> Result<(PathBuf, PathBuf)> {
    let name = archive.url.rsplit('/').next().filter(|n| !n.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("{}.zip", archive.path));
    let zip = layout.root.join("downloads").join(sanitize_segment(&name)?);
    Ok((zip, package_dir(layout, &archive.path)?))
}

/// How often a download goes on in all, however far each time gets.
const MOST_TRIES: usize = 50;
/// How many seconds after an interruption a download goes on, the first time, the second and so on.
const RETRY_AFTER: [u64; 7] = [3, 5, 10, 20, 30, 60, 60];

fn free_space(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        oe_win::system::free_space(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Why a plan does not fit on the drive, when it does not. Said before the download: found out
/// halfway, it has cost the download and filled the drive.
fn no_room(needed: u64, free: Option<u64>, folder: &Path) -> Option<String> {
    let free = free.filter(|free| *free < needed)?;
    Some(format!(
        "There is not enough free space for this: it takes about {} and the drive with {} has {} left. Make some room, then try again.",
        format_bytes(needed),
        folder.display(),
        format_bytes(free)
    ))
}

/// Downloads everything in the plan, several at once, to the folder [`unpack_dependencies`] takes
/// it from.
///
/// Nothing the app uses is touched, so this can be stopped at any point, by dropping it: what has
/// arrived is kept, and the next download goes on from there. It refuses to start while one of the
/// plan's licences is [open](DependencyPlan::open_licenses): asking is the caller's part.
pub async fn download_dependencies(layout: &SdkLayout, plan: &DependencyPlan, on_progress: Option<ProgressHandler>, on_log: LogHandler) -> Result<()> {
    if !plan.open_licenses(layout)?.is_empty() {
        fail!("Nobody has agreed to Google's licence yet, so nothing was downloaded.");
    }
    if let Some(reason) = no_room(plan.room_needed(layout), free_space(&layout.root), &layout.root) {
        fail!("{reason}");
    }
    let mut specs = Vec::new();
    for archive in &plan.archives {
        let (zip, _) = archive_paths(layout, archive)?;
        specs.push(DownloadSpec::new(&archive.url, zip).digest(DigestAlgorithm::Sha1, &archive.sha1).size(archive.size_bytes));
    }
    on_log(LogStream::Stdout, &format!("downloading {} packages ({})", specs.len(), format_bytes(plan.total_bytes)));

    let log = on_log.clone();
    let options = DownloadOptions {
        on_progress,
        on_log: Some(Arc::new(move |message: &str| log(LogStream::Stdout, message))),
        ..DownloadOptions::default()
    };
    let (mut tries, mut all_tries) = (0, 0);
    loop {
        let began = Instant::now();
        let result = download_all(specs.clone(), options.clone(), 3).await;
        if result.failures.is_empty() {
            return Ok(());
        }
        // One that ran for a while has got somewhere: the next interruption is a new one.
        if began.elapsed() > Duration::from_secs(60) {
            tries = 0;
        }
        let passing = result.failures.iter().all(|(_, error)| error.retryable);
        if let Some(wait) = RETRY_AFTER.get(tries).filter(|_| passing && all_tries < MOST_TRIES) {
            tries += 1;
            all_tries += 1;
            let why = &result.failures[0].1.message;
            on_log(LogStream::Stdout, &format!("the download was interrupted ({why}); going on with it in {wait} seconds"));
            tokio::time::sleep(Duration::from_secs(*wait)).await;
            continue;
        }
        let detail: Vec<String> = result
            .failures
            .iter()
            .map(|(url, error)| format!("{}: {}", url.rsplit('/').next().unwrap_or(url), error.message))
            .collect();
        fail!("could not download {} package(s): {}", result.failures.len(), detail.join("; "));
    }
}

/// Unpacks what [`download_dependencies`] fetched to where it belongs, in turn: unzipping three
/// archives at once on one disk is slower than one after the other.
///
/// Each archive is deleted once it is unpacked. Others stay: they are what another Android version
/// had downloaded when it was stopped, and it was promised to go on from there.
pub async fn unpack_dependencies(layout: &SdkLayout, plan: &DependencyPlan, on_log: LogHandler) -> Result<()> {
    for archive in &plan.archives {
        let (zip, dest) = archive_paths(layout, archive)?;
        on_log(LogStream::Stdout, &format!("extracting {}", archive.display_name));
        let (zip_for_task, dest_for_task) = (zip.clone(), dest.clone());
        tokio::task::spawn_blocking(move || extract_into(&zip_for_task, &dest_for_task))
            .await
            .map_err(|error| err!("extraction did not finish: {error}"))??;
        // Only after the extraction it belongs to has succeeded. Deleting eagerly would mean a
        // failure here costs the whole download again.
        let _ = std::fs::remove_file(&zip);
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut text = path.as_os_str().to_owned();
    text.push(suffix);
    PathBuf::from(text)
}

/// Unpacks an SDK archive and puts it exactly where the SDK layout requires.
///
/// Every one of these zips already contains a single top-level directory, and its name is **not**
/// always the name the destination needs:
///
/// ```text
/// platform-tools                            zip has `platform-tools/`  → platform-tools
/// emulator                                  zip has `emulator/`        → emulator
/// platforms;android-30                      zip has `android-11/`      → platforms/android-30
/// system-images;android-30;default;x86_64   zip has `x86_64/`          → …/default/x86_64
/// ```
///
/// So extracting straight into the destination is wrong twice over: it nests a redundant level
/// (`…/default/x86_64/x86_64/system.img`) and it leaves the platform under its version name rather
/// than its API level. It is extracted aside and renamed instead, as `sdkmanager` does.
pub fn extract_into(zip: &Path, dest: &Path) -> Result<()> {
    if !zip.exists() {
        fail!("archive not found: {}", zip.display());
    }
    let staging = with_suffix(dest, ".staging");
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;

    let outcome = (|| -> Result<()> {
        oe_formats::zip_archive::extract_all(zip, &staging, |_| {})
            .map_err(|error| err!("extracting {} failed: {error}", zip.display()))?;
        let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&staging)?.collect::<std::io::Result<_>>()?;
        // One directory and nothing else is the shape every SDK archive has. Anything else means
        // the packaging changed, and guessing which part to promote would put files somewhere
        // arbitrary.
        let source = match entries.as_slice() {
            [only] if only.file_type()?.is_dir() => only.path(),
            _ => staging.clone(),
        };
        put_in_place(&source, dest)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    outcome
}

/// Moves a freshly unpacked folder to where it belongs, in place of what is there.
///
/// The old folder is moved aside first and deleted last, so whatever goes wrong it is still there,
/// whole: it is part of the Android the user already has.
fn put_in_place(source: &Path, dest: &Path) -> Result<()> {
    let old = with_suffix(dest, ".old");
    let _ = std::fs::remove_dir_all(&old);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let replacing = dest.exists();
    if replacing {
        oe_formats::builder::rename_patiently(dest, &old).map_err(|error| err!("{} is in use and could not be replaced: {error}", dest.display()))?;
    }
    if let Err(error) = oe_formats::builder::rename_patiently(source, dest) {
        if replacing {
            let _ = std::fs::rename(&old, dest);
        }
        fail!("could not move the new files to {}: {error}", dest.display());
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed: Vec<PathBuf>,
    pub bytes_freed: u64,
}

/// Makes room, when asked to in Settings.
///
/// Every path here is safe to remove at any time: an archive that is still there belongs to a
/// download that was stopped or failed, which then starts again from nothing, and the SDK's own
/// scratch directories are rebuilt on demand.
pub fn cleanup(layout: &SdkLayout, drop_jre: bool) -> CleanupReport {
    let mut targets = vec![
        layout.root.join("downloads"),
        // The SDK tooling leaves these behind; they are caches, not state.
        layout.sdk_root.join(".temp"),
        layout.sdk_root.join(".downloadIntermediates"),
    ];
    // The JRE is only needed while `sdkmanager` is, which is no longer at all, but it is removed
    // explicitly rather than silently, because an installation that predates the direct-download
    // path may still have one.
    if drop_jre {
        targets.push(layout.jre_root.clone());
    }

    let mut report = CleanupReport::default();
    for target in targets {
        if !target.exists() {
            continue;
        }
        report.bytes_freed += size_of(&target);
        let _ = std::fs::remove_dir_all(&target);
        report.removed.push(target);
    }
    // Partial downloads anywhere under the root.
    for stale in find_by_extension(&layout.root, ".part", 4) {
        report.bytes_freed += size_of(&stale);
        let _ = std::fs::remove_file(&stale);
        report.removed.push(stale);
    }
    report
}

/// The bytes under a path, file or directory. Unreadable parts count as nothing.
pub fn size_of(target: &Path) -> u64 {
    let Ok(metadata) = std::fs::symlink_metadata(target) else { return 0 };
    if metadata.is_file() {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const SPARSE: u32 = 0x200;
            // Android's disks are longer than what is on them.
            if metadata.file_attributes() & SPARSE != 0 {
                return oe_win::system::size_on_disk(target).unwrap_or(metadata.len());
            }
        }
        return metadata.len();
    }
    if !metadata.is_dir() {
        return 0;
    }
    std::fs::read_dir(target)
        .map(|entries| entries.filter_map(|e| e.ok()).map(|e| size_of(&e.path())).sum())
        .unwrap_or(0)
}

fn find_by_extension(root: &Path, extension: &str, depth: i32) -> Vec<PathBuf> {
    if depth < 0 {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut found = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            found.extend(find_by_extension(&path, extension, depth - 1));
        } else if entry.file_name().to_string_lossy().ends_with(extension) {
            found.push(path);
        }
    }
    found
}

pub fn format_bytes(bytes: u64) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use oe_formats::testing::{make_zip, ZipFile};

    #[test]
    fn a_zip_whose_top_level_directory_has_a_different_name_is_renamed_into_place() {
        let root = tempfile::tempdir().unwrap();
        let zip = root.path().join("platform-30_r03.zip");
        std::fs::write(&zip, make_zip(&[ZipFile::stored("android-11/", b""), ZipFile::deflated("android-11/android.jar", b"jar")], false))
            .unwrap();
        let dest = root.path().join("sdk").join("platforms").join("android-30");
        extract_into(&zip, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("android.jar")).unwrap(), b"jar");
        assert!(!with_suffix(&dest, ".staging").exists(), "no staging directory is left behind");
    }

    #[test]
    fn a_system_image_lands_at_the_path_the_emulator_looks_for_not_one_level_deeper() {
        let root = tempfile::tempdir().unwrap();
        let zip = root.path().join("x86_64-30_r10.zip");
        std::fs::write(&zip, make_zip(&[ZipFile::deflated("x86_64/system.img", b"img")], false)).unwrap();
        let dest = root.path().join("system-images").join("android-30").join("default").join("x86_64");
        extract_into(&zip, &dest).unwrap();
        assert!(dest.join("system.img").exists());
        assert!(!dest.join("x86_64").exists());
    }

    fn archive(path: &str, file: &str, size_bytes: u64) -> SdkArchive {
        SdkArchive {
            path: path.into(),
            display_name: path.into(),
            url: format!("https://dl.google.com/android/repository/{file}"),
            size_bytes,
            sha1: "ab".into(),
            license_id: Some(format!("licence of {path}")),
        }
    }

    fn license(id: &str, text: &str) -> SdkLicense {
        SdkLicense { id: id.into(), text: text.into() }
    }

    fn put(file: &Path, words: &str) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, words).unwrap();
    }

    #[test]
    fn another_version_downloads_only_what_this_pc_does_not_have() {
        let root = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(root.path());
        let image = "system-images;android-30;google_apis;x86_64";
        let archives = vec![
            archive("platform-tools", "platform-tools.zip", 8),
            archive("emulator", "emulator.zip", 450),
            archive("platforms;android-30", "platform-30.zip", 50),
            archive(image, "x86_64-30.zip", 1400),
        ];
        let licenses = archives.iter().map(|archive| license(archive.license_id.as_ref().unwrap(), "words")).collect();
        let plan = DependencyPlan::of(archives, licenses);
        let left = |plan: &DependencyPlan| plan.clone().missing_from(&layout).archives.into_iter().map(|a| a.path).collect::<Vec<_>>();
        assert_eq!(plan.clone().missing_from(&layout), plan, "a first install needs all of it");

        // As another version leaves things: the tools, the platform, and an image of its own.
        put(&layout.adb, "adb");
        put(&layout.emulator, "emulator");
        put(&layout.sdk_root.join("platforms/android-30/source.properties"), "Pkg.Revision=3");
        put(&layout.sdk_root.join("system-images/android-30/default/x86_64/system.img"), "img");
        assert_eq!(left(&plan), [image]);
        let switch = plan.clone().missing_from(&layout);
        assert_eq!((switch.total_bytes, switch.licenses), (1400, vec![license(&format!("licence of {image}"), "words")]));

        // A tool that has gone missing is fetched again, whatever else is there.
        std::fs::remove_file(&layout.emulator).unwrap();
        assert_eq!(left(&plan), ["emulator", image]);

        put(&layout.emulator, "emulator");
        put(&layout.sdk_root.join("system-images/android-30/google_apis/x86_64/system.img"), "img");
        assert!(left(&plan).is_empty());
    }

    /// Google's lists as the "Play Store" version finds them: its image comes under a licence of its
    /// own, and both lists have the one for the rest.
    #[tokio::test]
    async fn nothing_is_downloaded_before_every_licence_it_comes_under_is_agreed_to() {
        let entry = |path: &str, license: &str| {
            format!(
                r#"<remotePackage path="{path}"><display-name>Name of {path}</display-name><uses-license ref="{license}"/><archives><archive><complete>
                <size>10</size><checksum type="sha1">ab</checksum><url>http://127.0.0.1:9/{license}.zip</url></complete></archive></archives></remotePackage>"#
            )
        };
        let tools = ["platform-tools", "emulator", "platforms;android-30"].map(|path| entry(path, "sdk")).concat();
        let main = format!(r#"<license id="sdk">All words</license><license id="preview">Not for these</license>{tools}"#);
        let image = entry("system-images;android-30;google_apis_playstore;x86_64", "arm");
        let sys = format!(r#"<license id="sdk">All words</license><license id="arm">Words for Arm</license>{image}"#);

        let play = crate::env_file::load_profile(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../android"), "play").unwrap();
        let plan = plan_from_manifests(&play, &main, &sys, HostOs::Windows).unwrap();
        let root = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(root.path());
        let open = plan.open_licenses(&layout).unwrap();
        assert_eq!(open.iter().map(|open| open.license.clone()).collect::<Vec<_>>(), [license("sdk", "All words"), license("arm", "Words for Arm")]);
        assert_eq!(open[0].packages, ["Name of platform-tools", "Name of emulator", "Name of platforms;android-30"]);
        assert_eq!(open[1].packages, ["Name of system-images;android-30;google_apis_playstore;x86_64"]);

        // One of two is not enough.
        crate::sdk::licenses::accept_all(&layout.sdk_root, &[license("sdk", "All words")]).unwrap();
        assert_eq!(plan.open_licenses(&layout).unwrap(), open[1..]);
        let refused = download_dependencies(&layout, &plan, None, crate::no_log()).await.unwrap_err();
        assert!(refused.0.contains("agreed to Google's licence"), "{refused}");
        assert!(!layout.root.join("downloads").exists());

        crate::sdk::licenses::accept_all(&layout.sdk_root, &[license("arm", "Words for Arm")]).unwrap();
        assert!(plan.open_licenses(&layout).unwrap().is_empty());
        let reworded = plan_from_manifests(&play, &main.replace("All words", "All new words"), &sys, HostOs::Windows).unwrap();
        assert_eq!(reworded.open_licenses(&layout).unwrap()[0].license, license("sdk", "All new words"), "other words are asked about again");

        let unsaid = plan_from_manifests(&play, &main, &image, HostOs::Windows).unwrap_err();
        assert!(unsaid.0.contains("does not have the licence \"arm\""), "{unsaid}");
    }

    #[test]
    fn what_a_version_costs_is_what_this_pc_is_missing_of_it() {
        let android = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../android");
        let root = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(root.path());
        let size = |id: &str| format_bytes(download_size(&layout, &crate::env_file::load_profile(&android, id).unwrap()));
        let all = || ["openemu", "openemu-compat", "fast", "full", "play"].map(size);
        assert_eq!(all(), ["1.1 GB", "1.9 GB", "1.1 GB", "1.8 GB", "1.8 GB"], "a first download, tools and all");

        put(&layout.adb, "adb");
        put(&layout.emulator, "emulator");
        put(&layout.sdk_root.join("platforms/android-30/source.properties"), "Pkg.Revision=3");
        put(&layout.sdk_root.join("system-images/android-30/default/x86_64/system.img"), "img");
        assert_eq!(all(), ["1 KB", "1.5 GB", "1 KB", "1.3 GB", "1.3 GB"], "only an image, and for another Android its platform");
        let fast = crate::env_file::load_profile(&android, "fast").unwrap();
        assert_eq!(download_size(&layout, &fast), 0);
    }

    #[test]
    fn a_drive_without_the_room_is_said_before_the_download_and_names_both_numbers() {
        let root = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(root.path());
        let plan = DependencyPlan::of(vec![archive("emulator", "emulator.zip", 1_000_000)], vec![]);
        assert_eq!(plan.room_needed(&layout), 3_500_000);
        // What an earlier try left counts as room already taken.
        put(&layout.root.join("downloads").join("emulator.zip.part"), &"x".repeat(500_000));
        assert_eq!(plan.room_needed(&layout), 3_000_000);

        const GB: u64 = 1024 * 1024 * 1024;
        let folder = Path::new("C:/data");
        assert_eq!(no_room(6 * GB, Some(6 * GB), folder), None);
        assert_eq!(no_room(6 * GB, None, folder), None, "unknown is not a reason to refuse");
        let reason = no_room(6 * GB, Some(2 * GB), folder).unwrap();
        assert!(reason.contains("about 6.0 GB") && reason.contains("has 2.0 GB left"), "{reason}");
        #[cfg(windows)]
        assert!(free_space(&root.path().join("not").join("there").join("yet")).is_some_and(|free| free > 0));
    }

    #[test]
    fn a_new_folder_takes_the_place_of_the_old_one_and_leaves_nothing_beside_it() {
        let root = tempfile::tempdir().unwrap();
        let zip = root.path().join("emulator.zip");
        std::fs::write(&zip, make_zip(&[ZipFile::deflated("emulator/new.txt", b"new")], false)).unwrap();
        let dest = root.path().join("sdk").join("emulator");
        put(&dest.join("old.txt"), "old");
        put(&with_suffix(&dest, ".old").join("left-behind.txt"), "from a run that was cut short");
        extract_into(&zip, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("new.txt")).unwrap(), b"new");
        assert!(!dest.join("old.txt").exists());
        let beside: Vec<_> = std::fs::read_dir(dest.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(beside, ["emulator"]);
    }

    /// What happened to everyone who switched versions: adb runs from the folder being replaced.
    /// The folder used to be emptied as far as Windows allowed before the failure.
    #[cfg(windows)]
    #[test]
    fn a_folder_in_use_stays_whole_when_it_cannot_be_replaced() {
        let root = tempfile::tempdir().unwrap();
        let zip = root.path().join("platform-tools.zip");
        std::fs::write(&zip, make_zip(&[ZipFile::deflated("platform-tools/adb.exe", b"new")], false)).unwrap();
        let dest = root.path().join("sdk").join("platform-tools");
        put(&dest.join("adb.exe"), "running");
        put(&dest.join("AdbWinApi.dll"), "needed by it");
        let running = std::fs::File::open(dest.join("adb.exe")).unwrap();
        let error = extract_into(&zip, &dest).unwrap_err();
        assert!(error.0.contains("platform-tools is in use"), "{error}");
        assert_eq!(std::fs::read(dest.join("AdbWinApi.dll")).unwrap(), b"needed by it");
        assert_eq!(std::fs::read(dest.join("adb.exe")).unwrap(), b"running");
        assert!(!with_suffix(&dest, ".staging").exists());
        drop(running);
        extract_into(&zip, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("adb.exe")).unwrap(), b"new");
    }

    #[tokio::test]
    async fn unpacking_one_version_leaves_what_another_has_downloaded_so_far() {
        let root = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(root.path());
        let downloads = layout.root.join("downloads");
        put(&downloads.join("x86_64-30_r10-windows.zip.part"), "stopped halfway");
        std::fs::write(downloads.join("x86_64-30_r16.zip"), make_zip(&[ZipFile::deflated("x86_64/system.img", b"img")], false)).unwrap();
        let plan = DependencyPlan::of(vec![archive("system-images;android-30;google_apis;x86_64", "x86_64-30_r16.zip", 1)], vec![]);
        unpack_dependencies(&layout, &plan, crate::no_log()).await.unwrap();
        assert!(layout.sdk_root.join("system-images/android-30/google_apis/x86_64/system.img").exists());
        let left: Vec<_> = std::fs::read_dir(&downloads).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["x86_64-30_r10-windows.zip.part"]);
    }

    #[test]
    fn extracting_a_missing_archive_fails_clearly_and_leaves_no_staging_directory() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("dest");
        assert!(extract_into(&root.path().join("nope.zip"), &dest).unwrap_err().0.contains("archive not found"));
        let broken = root.path().join("broken.zip");
        std::fs::write(&broken, b"not a zip").unwrap();
        assert!(extract_into(&broken, &dest).is_err());
        assert!(!with_suffix(&dest, ".staging").exists());
    }

    #[test]
    fn cleanup_removes_archives_scratch_dirs_and_orphaned_part_files_but_keeps_the_jre_unless_asked() {
        let root = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(root.path());
        std::fs::create_dir_all(layout.root.join("downloads")).unwrap();
        std::fs::write(layout.root.join("downloads").join("a.zip"), vec![0u8; 1000]).unwrap();
        std::fs::create_dir_all(layout.sdk_root.join(".temp")).unwrap();
        std::fs::create_dir_all(layout.sdk_root.join("emulator")).unwrap();
        std::fs::write(layout.sdk_root.join("emulator").join("x.zip.part"), vec![0u8; 24]).unwrap();
        std::fs::create_dir_all(&layout.jre_root).unwrap();

        let report = cleanup(&layout, false);
        assert_eq!(report.bytes_freed, 1024);
        assert!(!layout.root.join("downloads").exists());
        assert!(!layout.sdk_root.join("emulator").join("x.zip.part").exists());
        assert!(layout.sdk_root.join("emulator").exists(), "the SDK itself is untouched");
        assert!(layout.jre_root.exists(), "the JRE is only removed when explicitly asked for");
        cleanup(&layout, true);
        assert!(!layout.jre_root.exists());

        let untouched = tempfile::tempdir().unwrap();
        assert_eq!(cleanup(&SdkLayout::new(untouched.path()), false), CleanupReport::default());
    }

    #[test]
    fn a_missing_package_names_the_coordinate_rather_than_blaming_the_network() {
        let profile = crate::env_file::load_profile(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../android"), "fast").unwrap();
        let empty = "<sdk:sdk-repository></sdk:sdk-repository>";
        let error = plan_from_manifests(&profile, empty, empty, HostOs::Windows).unwrap_err();
        assert!(error.0.contains("no package \"platform-tools\" for windows"), "{error}");
    }

    #[test]
    fn byte_sizes_read_for_humans() {
        assert_eq!(format_bytes(1_610_612_736), "1.5 GB");
        assert_eq!(format_bytes(52_428_800), "50 MB");
        assert_eq!(format_bytes(10), "1 KB");
    }
}
