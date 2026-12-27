//! Icons on the desktop that open one of Android's apps.

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

use oe_store::app_library::InstalledApp;

/// What this program is started with to open an app.
pub const LAUNCH: &str = "--launch";

/// Puts one on the desktop. Its picture is kept in the folder `pictures`.
pub fn make(app: &InstalledApp, pictures: &Path) -> Result<()> {
    let desktop = oe_win::folders::desktop().ok_or_else(|| Error::new(ErrorKind::NotFound, "Windows does not say where the desktop is"))?;
    let program = std::env::current_exe()?;
    let picture = app.icon.as_deref().and_then(|png| std::fs::read(png).ok()).and_then(|png| icon_of(&png));
    let picture = match picture {
        Some(icon) => {
            std::fs::create_dir_all(pictures)?;
            let file = pictures.join(format!("{}.ico", app.package_name));
            std::fs::write(&file, icon)?;
            file
        }
        None => program.clone(),
    };
    let what = format!("{LAUNCH} {}", app.package_name);
    oe_win::folders::make_link(&free_place(&desktop, &file_name(&app.label), &what), &program, &what, &picture)
}

/// Where the icon goes: a name that nothing else has. The same app often has an icon there for its Windows version.
fn free_place(desktop: &Path, name: &str, what: &str) -> PathBuf {
    // A link has its texts as Windows does, each with its length before it.
    let ours: Vec<u8> = std::iter::once(what.len() as u16).chain(what.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    let names = std::iter::once(format!("{name}.lnk")).chain((1..).map(|number| match number {
        1 => format!("{name} (Android).lnk"),
        _ => format!("{name} (Android {number}).lnk"),
    }));
    let is_free = |place: &PathBuf| match std::fs::read(place) {
        Ok(link) => link.windows(ours.len()).any(|part| part == ours),
        Err(error) => error.kind() == ErrorKind::NotFound,
    };
    names.take(100).map(|name| desktop.join(name)).find(is_free).unwrap_or_else(|| desktop.join(format!("{name} (Android).lnk")))
}

/// The app's name without what Windows does not have in the names of files.
fn file_name(label: &str) -> String {
    let name: String = label.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { ' ' } else { c }).collect();
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.trim_end_matches('.').chars().take(80).collect();
    // Windows takes these for something else, whatever comes after a dot.
    let is_taken = |name: &str| {
        let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
        let numbered = |start: &str| stem.strip_prefix(start).is_some_and(|rest| rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit()));
        ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || numbered("COM") || numbered("LPT")
    };
    if name.is_empty() || is_taken(&name) { format!("Android app {name}").trim_end().to_owned() } else { name }
}

/// A picture as Windows wants it for an icon: the same PNG behind a short head.
fn icon_of(png: &[u8]) -> Option<Vec<u8>> {
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let side = |at: usize| Some(u32::from_be_bytes(png.get(at..at + 4)?.try_into().ok()?));
    let (width, height) = (side(16)?, side(20)?);
    // One byte for each, where nothing stands for 256.
    let byte = |side: u32| if side >= 256 { 0 } else { side as u8 };
    let mut icon = vec![0, 0, 1, 0, 1, 0, byte(width), byte(height), 0, 0, 1, 0, 32, 0];
    icon.extend(u32::try_from(png.len()).ok()?.to_le_bytes());
    icon.extend(22u32.to_le_bytes());
    icon.extend(png);
    Some(icon)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_into_a_file_name() {
        assert_eq!(file_name("Haikyu!! FLY HIGH"), "Haikyu!! FLY HIGH");
        assert_eq!(file_name("What? A: B/C"), "What A B C");
        assert_eq!((file_name("..."), file_name("Zażółć.")), ("Android app".to_owned(), "Zażółć".to_owned()));
        assert_eq!((file_name("con"), file_name("Com1.x"), file_name("Contra")), ("Android app con".to_owned(), "Android app Com1.x".to_owned(), "Contra".to_owned()));
    }

    #[test]
    fn an_icon_takes_the_place_of_nothing_else() {
        let desktop = tempfile::tempdir().unwrap();
        let place = |package: &str| free_place(desktop.path(), "Discord", &format!("{LAUNCH} {package}")).file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(place("com.discord"), "Discord.lnk");
        std::fs::write(desktop.path().join("Discord.lnk"), b"the one of Windows").unwrap();
        assert_eq!(place("com.discord"), "Discord (Android).lnk");
        let link = |package: &str| {
            let what = format!("{LAUNCH} {package}");
            [vec![7, 7], (what.len() as u16).to_le_bytes().to_vec(), what.encode_utf16().flat_map(u16::to_le_bytes).collect()].concat()
        };
        std::fs::write(desktop.path().join("Discord (Android).lnk"), link("com.discord")).unwrap();
        // Its own is made anew; another app's stays, one whose name only begins the same too.
        assert_eq!(place("com.discord"), "Discord (Android).lnk");
        assert_eq!(place("com.disco"), "Discord (Android 2).lnk");
        assert_eq!(place("com.discord.beta"), "Discord (Android 2).lnk");
    }

    #[test]
    fn a_picture_becomes_an_icon() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend([0, 0, 0, 192, 0, 0, 1, 0]);
        let icon = icon_of(&png).unwrap();
        assert_eq!((&icon[..8], icon[14], icon[18]), (&[0, 0, 1, 0, 1, 0, 192, 0][..], png.len() as u8, 22));
        assert_eq!(&icon[22..], png);
        assert!(icon_of(b"no picture").is_none() && icon_of(&png[..18]).is_none());
    }
}
