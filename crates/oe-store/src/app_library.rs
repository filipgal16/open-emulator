//! The apps installed in the guest, and what can be done with one.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::{no_log, CommandResult};

use crate::app_faces::{read_missing, AppFaces};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledApp {
    pub package_name: String,
    /// What the app calls itself, once that has been read; until then, made from its package name.
    pub label: String,
    /// Its picture, a PNG on this PC.
    pub icon: Option<PathBuf>,
}

/// What can be done with an installed app, beside opening it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    /// Ends it, for one that hangs.
    Stop,
    /// Its page in Android's own settings: permissions, notifications, storage.
    Info,
    /// Deletes everything it has saved, as if it had just been installed.
    ClearData,
    Uninstall,
}

/// Android package names are `[a-zA-Z][a-zA-Z0-9_]*` segments joined by dots. Anything else is
/// refused rather than escaped: these strings end up inside guest shell commands.
pub fn is_valid_package_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    let mut segments = name.split('.');
    let first = segments.next().unwrap_or("");
    let mut chars = first.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && segments.all(|segment| !segment.is_empty() && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// A package name as something a person recognises: `com.king.candycrushsaga` → "Candycrushsaga".
/// Crude, for as long as the app has not been read: see [`AppFaces`].
pub fn pretty_label(package_name: &str) -> String {
    let last = package_name.split('.').filter(|part| !part.is_empty()).next_back().unwrap_or(package_name);
    let mut spaced = String::new();
    let mut in_run = false;
    for c in last.chars() {
        if c == '_' || c == '-' {
            if !in_run {
                spaced.push(' ');
            }
            in_run = true;
        } else {
            spaced.push(c);
            in_run = false;
        }
    }
    let mut chars = spaced.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// Called when a name or a picture that was missing has been read.
type OnFace = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct AppLibrary {
    client: OpenEmuClient,
    faces: Option<(AppFaces, OnFace)>,
    /// One reading at a time.
    reading: Arc<AtomicBool>,
}

/// A package and where its base APK is, from a line of `pm list packages -f`.
fn package_and_apk(line: &str) -> Option<(String, String)> {
    // The place has equals signs of its own.
    let (apk, name) = line.trim().strip_prefix("package:")?.rsplit_once('=')?;
    is_valid_package_name(name).then(|| (name.to_owned(), apk.to_owned()))
}

impl AppLibrary {
    pub fn new(client: OpenEmuClient) -> AppLibrary {
        AppLibrary { client, faces: None, reading: Arc::default() }
    }

    /// Keeps the names and pictures of the apps in `dir`, and calls `on_face` as each is read.
    pub fn with_faces(mut self, dir: impl Into<PathBuf>, on_face: OnFace) -> AppLibrary {
        self.faces = Some((AppFaces::new(self.client.clone(), dir), on_face));
        self
    }

    /// `None` when Android did not answer.
    async fn packages(&self) -> Option<Vec<(String, String)>> {
        let result = self.client.shell("pm list packages -f -3", no_log(), Some(Duration::from_secs(20))).await;
        result.success().then(|| result.stdout.iter().filter_map(|line| package_and_apk(line)).collect())
    }

    /// Third-party packages installed in the guest, by name. Excludes the system image's own apps.
    /// Names and pictures not known yet are read meanwhile. `None` when Android did not answer,
    /// which is not the same as having no apps.
    pub async fn list(&self) -> Option<Vec<InstalledApp>> {
        let (mut apps, mut missing) = (Vec::new(), Vec::new());
        for (package_name, apk) in self.packages().await? {
            let kept = self.faces.as_ref().and_then(|(faces, _)| faces.kept(&apk));
            if kept.is_none() {
                missing.push((package_name.clone(), apk));
            }
            let (label, icon) = kept.map_or((None, None), |(face, icon)| (face.label, icon));
            apps.push(InstalledApp { label: label.unwrap_or_else(|| pretty_label(&package_name)), icon, package_name });
        }
        apps.sort_by_cached_key(|app| (app.label.to_lowercase(), app.package_name.clone()));
        self.read_faces(missing);
        Some(apps)
    }

    fn read_faces(&self, missing: Vec<(String, String)>) {
        let Some((faces, on_face)) = self.faces.clone() else { return };
        if missing.is_empty() || self.reading.swap(true, Ordering::AcqRel) {
            return;
        }
        let reading = self.reading.clone();
        tokio::spawn(async move {
            read_missing(&faces, missing, on_face).await;
            reading.store(false, Ordering::Release);
        });
    }

    /// Package names only: what install attribution compares before and after.
    pub async fn package_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.packages().await.unwrap_or_default().into_iter().map(|(name, _)| name).collect();
        names.sort();
        names
    }

    /// Does something with an installed app; what Android said about it when it did not work.
    pub async fn act(&self, action: AppAction, package_name: &str) -> Result<(), String> {
        if !is_valid_package_name(package_name) {
            return Err("That is not the name of an app.".to_owned());
        }
        let command = match action {
            AppAction::Stop => format!("am force-stop {package_name}"),
            AppAction::Info => format!("am start -a android.settings.APPLICATION_DETAILS_SETTINGS -d package:{package_name}"),
            AppAction::ClearData => format!("pm clear {package_name}"),
            AppAction::Uninstall => format!("pm uninstall {package_name}"),
        };
        let result = self.client.shell(&command, no_log(), Some(Duration::from_secs(60))).await;
        refusal(&result).map_or(Ok(()), Err)
    }

    pub async fn launch(&self, package_name: &str) -> bool {
        if !is_valid_package_name(package_name) {
            return false;
        }
        let command = format!("monkey -p {package_name} -c android.intent.category.LAUNCHER 1");
        self.client.shell(&command, no_log(), Some(Duration::from_secs(20))).await.success()
    }
}

/// Why Android did not do it. Its tools often say so in words and end as if all were well.
fn refusal(result: &CommandResult) -> Option<String> {
    let lines = || result.stdout.iter().chain(&result.stderr).map(|line| line.trim()).filter(|line| !line.is_empty());
    let complaint = lines().find(|line| ["Fail", "Error", "Exception"].iter().any(|word| line.starts_with(word)));
    match complaint {
        Some(line) => Some(line.to_owned()),
        None if result.success() => None,
        None => Some(lines().next().unwrap_or("Android did not answer.").to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use oe_engine::testing::{ok, FakeEngine};

    use super::*;

    #[test]
    fn package_names_are_allowlisted_not_escaped() {
        assert!(is_valid_package_name("com.king.candycrushsaga"));
        assert!(is_valid_package_name("a"));
        for hostile in ["", "com.x; reboot", "$(id)", "1com.x", "com..x", "com.x ", &"a".repeat(256)] {
            assert!(!is_valid_package_name(hostile), "{hostile}");
        }
    }

    #[test]
    fn labels_come_from_the_last_segment() {
        assert_eq!(pretty_label("com.king.candycrushsaga"), "Candycrushsaga");
        assert_eq!(pretty_label("org.my_cool--app"), "My cool app");
    }

    #[tokio::test]
    async fn the_list_is_third_party_packages_sorted_and_checked() {
        let engine = FakeEngine::new().answering(|_| {
            ok(&["package:/data/app/~~aZ==/org.zeta-x==/base.apk=org.zeta", "package:/data/app/~~b==/com.alpha-y==/base.apk=com.alpha", "package:/x=bad name", "junk"])
        });
        let library = AppLibrary::new(OpenEmuClient::new(Arc::new(engine)));
        assert_eq!(library.package_names().await, ["com.alpha", "org.zeta"]);
        let labels: Vec<String> = library.list().await.unwrap().into_iter().map(|app| app.label).collect();
        assert_eq!(labels, ["Alpha", "Zeta"], "made from the package names, as nothing was read");
    }

    #[tokio::test]
    async fn no_answer_is_not_an_empty_list() {
        let silent = CommandResult { code: Some(1), stderr: vec!["no running guest".to_owned()], ..ok(&[]) };
        let library = AppLibrary::new(OpenEmuClient::new(Arc::new(FakeEngine::new().answering(move |_| silent.clone()))));
        assert!(library.list().await.is_none());
    }

    #[test]
    fn where_an_app_is_kept_is_told_from_its_name() {
        let line = "package:/data/app/~~1Q==/com.a_b-Zw==/base.apk=com.a_b";
        assert_eq!(package_and_apk(line), Some(("com.a_b".to_owned(), "/data/app/~~1Q==/com.a_b-Zw==/base.apk".to_owned())));
        assert_eq!(package_and_apk("package:com.a_b"), None);
    }

    #[tokio::test]
    async fn what_android_says_against_it_is_passed_on() {
        let engine = Arc::new(FakeEngine::new().answering(|command| match command {
            "pm uninstall com.admin" => ok(&["Failure [DELETE_FAILED_DEVICE_POLICY_MANAGER]"]),
            _ => ok(&["Success"]),
        }));
        let library = AppLibrary::new(OpenEmuClient::new(engine.clone()));
        assert_eq!(library.act(AppAction::Uninstall, "com.alpha").await, Ok(()));
        assert_eq!(library.act(AppAction::Uninstall, "com.admin").await, Err("Failure [DELETE_FAILED_DEVICE_POLICY_MANAGER]".to_owned()));
        assert!(library.act(AppAction::ClearData, "x; reboot").await.is_err());
        assert_eq!(*engine.shells.lock().unwrap(), ["pm uninstall com.alpha", "pm uninstall com.admin"]);
    }

    #[tokio::test]
    async fn launching_refuses_a_name_that_is_not_a_package() {
        let engine = Arc::new(FakeEngine::new());
        let library = AppLibrary::new(OpenEmuClient::new(engine.clone()));
        assert!(!library.launch("x; reboot").await);
        assert!(library.launch("com.alpha").await);
        assert_eq!(*engine.shells.lock().unwrap(), ["monkey -p com.alpha -c android.intent.category.LAUNCHER 1"]);
    }
}
