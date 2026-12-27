//! The names and pictures of the apps installed in Android, read from the apps themselves and kept
//! on this PC.
//!
//! Android has no command that gives either, so they come out of each app's APK, a few files of it,
//! once: where Android keeps an app has a new name after every update, and that name is what a
//! face is kept under.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::no_log;
use oe_formats::apk::{read_face, AppFace, Part};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// How many pixels a picture has each way: enough for a tile on a screen at 200 %.
const PIXELS: u32 = 144;
/// For one file out of an APK. The table of a large app has some 10 MB.
const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// The most of one that is read: the table of a very large app fits.
const MOST_READ: usize = 64 << 20;
/// Faces of apps that are gone are kept until there are this many in all.
const MOST_KEPT: usize = 600;

/// What is kept of an app beside its picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Face {
    /// What the app calls itself.
    pub label: Option<String>,
    /// Whether it has a picture that could be read.
    icon: bool,
}

#[derive(Clone)]
pub struct AppFaces {
    client: OpenEmuClient,
    dir: PathBuf,
}

impl AppFaces {
    pub fn new(client: OpenEmuClient, dir: impl Into<PathBuf>) -> AppFaces {
        AppFaces { client, dir: dir.into() }
    }

    fn file(&self, apk: &str, extension: &str) -> PathBuf {
        let digest = Sha256::digest(apk.as_bytes());
        let name: String = digest.iter().take(16).map(|byte| format!("{byte:02x}")).collect();
        self.dir.join(format!("{name}.{extension}"))
    }

    /// The face kept for the app whose base APK this is, and its picture's file.
    pub fn kept(&self, apk: &str) -> Option<(Face, Option<PathBuf>)> {
        let face: Face = serde_json::from_slice(&std::fs::read(self.file(apk, "json")).ok()?).ok()?;
        let icon = face.icon.then(|| self.file(apk, "png"));
        Some((face, icon))
    }

    /// Reads the face of an app out of Android and keeps it. False when Android did not answer, so
    /// that it is asked again another time.
    pub async fn read(&self, package_name: &str, apk: &str) -> bool {
        let Ok(Some(manifest)) = self.file_of(apk, "AndroidManifest.xml").await else { return false };
        let Some(parts) = self.parts(package_name).await.filter(|parts| parts.iter().any(|part| part == apk)) else { return false };
        let mut apks = vec![apk.to_owned()];
        apks.extend(parts.into_iter().filter(|path| holds_pictures(path)));
        let mut tables = Vec::new();
        for apk in &apks {
            let Ok(table) = self.file_of(apk, "resources.arsc").await else { return false };
            tables.push(table.unwrap_or_default());
        }
        let (faces, base) = (self.clone(), apk.to_owned());
        let runtime = tokio::runtime::Handle::current();
        let package_name = package_name.to_owned();
        // Reading asks Android for one file after another, and drawing takes a while.
        let done = tokio::task::spawn_blocking(move || {
            // A face with something missing would be kept as if there were no more to the app.
            let cut_off = AtomicBool::new(false);
            let read = |apk: &str, path: &str| {
                if cut_off.load(Ordering::Relaxed) {
                    return None;
                }
                runtime.block_on(faces.file_of(apk, path)).unwrap_or_else(|()| {
                    cut_off.store(true, Ordering::Relaxed);
                    None
                })
            };
            let readers: Vec<_> = apks.iter().map(|apk| |path: &str| read(apk, path)).collect();
            let parts: Vec<Part<'_>> = tables.iter().zip(&readers).map(|(table, read)| Part { table, read }).collect();
            let face = read_face(&manifest, &parts);
            // Uninstalled or updated while it was read, its files were gone as well.
            let still_there = !cut_off.load(Ordering::Relaxed) && runtime.block_on(faces.parts(&package_name)).is_some_and(|parts| parts.contains(&base));
            still_there && faces.keep(&base, &face)
        });
        done.await.unwrap_or(false)
    }

    /// The APKs an app is made of, if Android says.
    async fn parts(&self, package_name: &str) -> Option<Vec<String>> {
        let listed = self.client.shell(&format!("pm path {package_name}"), no_log(), Some(READ_TIMEOUT)).await;
        listed.success().then(|| listed.stdout.iter().filter_map(|line| line.trim().strip_prefix("package:")).map(str::to_owned).collect())
    }

    /// One file out of an APK in Android, if it is in there and not far too large. An error is no answer.
    async fn file_of(&self, apk: &str, path: &str) -> Result<Option<Vec<u8>>, ()> {
        let engine = self.client.engine();
        // A small file can unpack to more than this PC has memory for.
        let command = format!("unzip -p {} {} 2>/dev/null | head -c {}", engine.quote_guest_arg(apk), engine.quote_guest_arg(path), MOST_READ + 1);
        let bytes = engine.read_output(&command, READ_TIMEOUT).await.map_err(|_| ())?;
        Ok((1..=MOST_READ).contains(&bytes.len()).then_some(bytes))
    }

    fn keep(&self, apk: &str, face: &AppFace) -> bool {
        let picture = face.icon.as_deref().and_then(draw);
        if std::fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        // The picture first: a face that says it has one, has one.
        let icon = picture.is_some_and(|png| std::fs::write(self.file(apk, "png"), png).is_ok());
        let Ok(face) = serde_json::to_vec(&Face { label: face.label.clone(), icon }) else { return false };
        std::fs::write(self.file(apk, "json"), face).is_ok()
    }

    /// Throws away the faces read longest ago once there are very many.
    pub fn tidy(&self) {
        let Ok(files) = std::fs::read_dir(&self.dir) else { return };
        let mut files: Vec<_> = files.flatten().filter_map(|file| Some((file.metadata().ok()?.modified().ok()?, file.path()))).collect();
        if files.len() <= MOST_KEPT * 2 {
            return;
        }
        files.sort();
        for (_, path) in &files[..files.len() - MOST_KEPT] {
            // Both files of a face, or the other one would say something that is not so.
            for extension in ["json", "png"] {
                let _ = std::fs::remove_file(path.with_extension(extension));
            }
        }
    }
}

/// Whether one of the APKs an app is split into can have its picture or its English name.
fn holds_pictures(path: &str) -> bool {
    let name = Path::new(path).file_stem().and_then(|name| name.to_str()).unwrap_or("");
    name.starts_with("split_") && (name.ends_with("dpi") || name.ends_with(".en"))
}

/// An SVG as a PNG.
fn draw(svg: &str) -> Option<Vec<u8>> {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).ok()?;
    let mut picture = resvg::tiny_skia::Pixmap::new(PIXELS, PIXELS)?;
    let size = tree.size();
    let scale = resvg::tiny_skia::Transform::from_scale(PIXELS as f32 / size.width(), PIXELS as f32 / size.height());
    resvg::render(&tree, scale, &mut picture.as_mut());
    // Nothing drawn at all is no picture.
    if picture.pixels().iter().all(|pixel| pixel.alpha() == 0) {
        return None;
    }
    picture.encode_png().ok()
}

/// Reads the faces that are missing, a few apps at a time, and calls `after_each` as they come in.
pub async fn read_missing(faces: &AppFaces, missing: Vec<(String, String)>, after_each: Arc<dyn Fn() + Send + Sync>) {
    const AT_ONCE: usize = 3;
    let mut waiting = missing.into_iter();
    let mut reading = tokio::task::JoinSet::new();
    loop {
        while reading.len() < AT_ONCE {
            let Some((package_name, apk)) = waiting.next() else { break };
            let faces = faces.clone();
            reading.spawn(async move { faces.read(&package_name, &apk).await });
        }
        match reading.join_next().await {
            Some(read) => {
                if read.unwrap_or(false) {
                    after_each();
                }
            }
            None => break,
        }
    }
    faces.tidy();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_svg_becomes_a_png_and_an_empty_one_nothing() {
        let svg = |inside: &str| format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"72\" height=\"72\" viewBox=\"0 0 72 72\">{inside}</svg>");
        let png = draw(&svg("<rect width=\"72\" height=\"72\" fill=\"#ff0000\"/>")).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        assert_eq!(png[16..24], [0, 0, 0, 144, 0, 0, 0, 144]);
        assert_eq!(draw(&svg("")), None);
        assert_eq!(draw("not a drawing"), None);
    }

    #[test]
    fn only_the_parts_with_pictures_or_english_words_are_read() {
        assert!(holds_pictures("/data/app/~~a==/com.a-b==/split_config.xxhdpi.apk"));
        assert!(holds_pictures("/data/app/~~a==/com.a-b==/split_config.en.apk"));
        for other in ["base.apk", "split_config.x86_64.apk", "split_config.pl.apk", "split_assets.apk"] {
            assert!(!holds_pictures(&format!("/data/app/~~a==/com.a-b==/{other}")), "{other}");
        }
    }
}
