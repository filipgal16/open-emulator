//! One open-emulator at a time. A second start hands its order to the first and ends: two would fight over one
//! Android.

use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, ErrorKind, Result, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use oe_win::pipe::{self, Listener};

/// How long the one before may take to end. It saves Android, which takes some seconds.
const PATIENCE: Duration = Duration::from_secs(60);

/// Set while this one is closing: it cannot do anything for another any more.
static CLOSING: AtomicBool = AtomicBool::new(false);

pub fn closing(now: bool) {
    CLOSING.store(now, Ordering::Release);
}

/// The place of the first one. Nobody else can have it for as long as this program runs.
pub struct Door(Listener);

pub enum Place {
    /// Without a door, others cannot reach this one, but it works as well.
    First(Option<Door>),
    /// Another one is there, and does what this one was started for.
    Taken,
}

/// The one for each folder of settings, so that a test can run beside the user's own.
fn name(user_data: &Path) -> String {
    let mut hash = DefaultHasher::new();
    user_data.to_string_lossy().to_lowercase().hash(&mut hash);
    format!("open-emulator-app-{:016x}", hash.finish())
}

/// Takes the first place, or tells whoever has it to open `app`, or just to show itself.
pub fn enter(user_data: &Path, app: Option<&str>) -> Place {
    let (name, end) = (name(user_data), Instant::now() + PATIENCE);
    loop {
        match Listener::new(&name) {
            Ok(listener) => return Place::First(Some(Door(listener))),
            Err(error) if error.kind() != ErrorKind::AlreadyExists || Instant::now() > end => return Place::First(None),
            Err(_) => {}
        }
        if tell(&name, app).unwrap_or(false) {
            return Place::Taken;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether the other one does it. It does not while it is closing.
fn tell(name: &str, app: Option<&str>) -> Result<bool> {
    let mut pipe = File::options().read(true).write(true).open(pipe::path(name))?;
    // Windows lets a program come to the front only if the one that the user has just started allows it.
    oe_win::window::let_others_come_forward();
    writeln!(pipe, "{}", app.unwrap_or_default())?;
    let mut answer = String::new();
    BufReader::new(pipe).read_line(&mut answer)?;
    Ok(answer.trim() == "yes")
}

impl Door {
    /// Tells `called` what others are started for, from now on.
    pub fn open(mut self, called: impl Fn(Option<String>) + Send + 'static) {
        std::thread::spawn(move || {
            loop {
                let Ok(caller) = self.0.accept() else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                let mut caller = BufReader::new(caller);
                let mut app = String::new();
                if caller.read_line(&mut app).is_err() {
                    continue;
                }
                let can = !CLOSING.load(Ordering::Acquire);
                let _ = writeln!(caller.get_mut(), "{}", if can { "yes" } else { "no" });
                if can {
                    called(app_of(&app));
                }
            }
        });
    }
}

/// The name of an app, if this is one.
pub fn app_of(text: &str) -> Option<String> {
    let text = text.trim();
    oe_store::app_library::is_valid_package_name(text).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_start_tells_the_first_what_it_is_for() {
        let folder = std::env::temp_dir().join(format!("oe-only-one-{}", std::process::id()));
        let Place::First(Some(door)) = enter(&folder, None) else { panic!("it is the first") };
        let (tell, told) = std::sync::mpsc::channel();
        door.open(move |app| tell.send(app).unwrap());
        assert!(matches!(enter(&folder, Some("com.example.app")), Place::Taken));
        assert!(matches!(enter(&folder, Some("rm -rf /")), Place::Taken));
        let patience = Duration::from_secs(10);
        assert_eq!(told.recv_timeout(patience).unwrap().as_deref(), Some("com.example.app"));
        assert_eq!(told.recv_timeout(patience).unwrap(), None);
        // Another folder of settings is another program.
        assert!(matches!(enter(&folder.join("other"), None), Place::First(Some(_))));
    }
}
