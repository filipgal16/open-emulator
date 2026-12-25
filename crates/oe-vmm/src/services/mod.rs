//! What Android's programs reach on our side by name: sensors, settings, and what drawing needs.
//!
//! On a phone these programs would talk to hardware. In Google's images they call the emulator: in Android 14
//! mostly through [sockets](crate::virtio::vsock), in older ones and for drawing through
//! [pipes](crate::goldfish::pipe). Either way the first thing they send is the name of a service.

pub mod adb;
pub mod clipboard;
mod drawing;
mod messages;

use std::sync::Arc;

use crate::goldfish::Renderer;
use crate::record::{Kept, Record};
use adb::Visitors;
use clipboard::Clipboard;

/// Our end of one channel. It closes when it is dropped. After the machine was saved, it is opened anew by its name,
/// and then reads what it has [kept](Kept).
pub trait Service: Kept + Send {
    /// Takes what the guest sent, and adds what there is to say to `answer`. `false` hangs up.
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool;

    /// For a service that also speaks unasked: how to tell its carrier that it has something to say, or has room
    /// again.
    fn attach(&mut self, _wake: Wake) {}

    /// Adds what there is to say unasked, in whole messages. The carrier asks when it is woken and the guest has
    /// been given everything before, so what a guest does not take stays here and does not pile up. `false` hangs
    /// up, and says nothing more.
    fn say(&mut self, _message: &mut Vec<u8>) -> bool {
        true
    }

    /// Whether the guest may go on writing. Only the pipe asks: a socket tells the guest its room by itself.
    fn has_room(&self) -> bool {
        true
    }
}

/// Wakes a service's carrier, from any thread. It only rings a bell, and never waits.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Opens the service with a name, if there is one.
pub type Directory = Arc<dyn Fn(&str) -> Option<Box<dyn Service>> + Send + Sync>;

/// The start of a channel: hears the name, ended by a zero, and then hands on to that service.
pub struct Reception {
    services: Directory,
    name: Vec<u8>,
    service: Option<Box<dyn Service>>,
    wake: Option<Wake>,
}

/// No service has a longer name.
const NAME_MOST: usize = 256;

impl Reception {
    pub fn new(services: Directory) -> Self {
        Self { services, name: Vec::new(), service: None, wake: None }
    }

    /// Finds the service with the name that was heard. Says whether there is one.
    fn open(&mut self) -> bool {
        let name = String::from_utf8_lossy(&self.name);
        let name = name.strip_prefix("pipe:").unwrap_or(&name);
        self.service = (self.services)(name);
        match (&mut self.service, &self.wake) {
            (Some(service), Some(wake)) => service.attach(wake.clone()),
            (None, _) => trace!("a call for {name:?}"),
            _ => {}
        }
        self.service.is_some()
    }
}

impl Kept for Reception {
    fn keep(&mut self, record: &mut Record) {
        self.name.keep(record);
        let mut is_open = self.service.is_some();
        is_open.keep(record);
        if record.is_read() && is_open && !self.open() {
            record.damaged();
        }
        if let Some(service) = &mut self.service {
            service.keep(record);
        }
    }
}

impl Service for Reception {
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
        if let Some(service) = &mut self.service {
            return service.hear(data, answer);
        }
        let Some(end) = data.iter().position(|byte| *byte == 0) else {
            self.name.extend(data);
            return self.name.len() <= NAME_MOST;
        };
        self.name.extend(&data[..end]);
        self.open();
        let rest = &data[end + 1..];
        self.service.as_mut().is_some_and(|service| rest.is_empty() || service.hear(rest, answer))
    }

    fn attach(&mut self, wake: Wake) {
        self.wake = Some(wake);
    }

    fn say(&mut self, message: &mut Vec<u8>) -> bool {
        self.service.as_mut().is_none_or(|service| service.say(message))
    }

    fn has_room(&self) -> bool {
        self.service.as_ref().is_none_or(|service| service.has_room())
    }
}

/// The services of this machine. `properties` are settings that Android fetches while it starts, `clipboard`
/// is the one it shares with the PC, `visitors` are the programs on the PC that want to talk to Android 11's adb,
/// and `started` is called when Android has started.
pub fn directory(
    renderer: Option<Arc<dyn Renderer>>,
    properties: Vec<(String, String)>,
    clipboard: Arc<Clipboard>,
    visitors: Arc<Visitors>,
    started: impl Fn() + Send + Sync + 'static,
) -> Directory {
    let started = Arc::new(started);
    Arc::new(move |name| {
        let renderer = renderer.clone();
        Some(match name {
            "GLProcessPipe" => Box::new(drawing::Program::new(renderer?)),
            "refcount" => Box::new(drawing::Picture::new(renderer?)),
            "qemud:sensors" => messages::sensors(),
            "qemud:boot-properties" => messages::boot_properties(properties.clone()),
            "qemud:fingerprintlisten" => messages::fingers(),
            "qemud:camera" => Box::new(messages::Cameras::default()),
            "FakeRotatingCameraSensor" => Box::new(messages::Posture::default()),
            "clipboard" => clipboard.channel(),
            "qemud:gps" => Box::new(messages::Satellites),
            "qemud:gsm" => Box::new(messages::Modem::default()),
            "qemud:adb:5555" => visitors.channel(),
            "QemuMiscPipe" => Box::new(messages::Progress::new(started.clone())),
            _ => return None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goldfish::test::Notes;

    fn talk(service: &mut impl Service, data: &[u8]) -> (bool, Vec<u8>) {
        let mut answer = Vec::new();
        (service.hear(data, &mut answer), answer)
    }

    #[test]
    fn programs_find_their_service_by_name() {
        let notes = Arc::new(Notes::default());
        let clipboard = Clipboard::new(|_| {});
        let visitors = Arc::new(Visitors::default());
        let services = directory(Some(notes.clone()), Vec::new(), clipboard.clone(), visitors.clone(), || {});
        let mut program = Reception::new(services.clone());
        assert_eq!(talk(&mut program, b"pipe:GLProcess"), (true, vec![]));
        assert_eq!(talk(&mut program, b"Pipe\0\x64\0\0\0"), (true, 7u64.to_le_bytes().to_vec()));
        let mut picture = Reception::new(services.clone());
        assert_eq!(talk(&mut picture, b"refcount\0"), (true, vec![]));
        assert_eq!(talk(&mut picture, &5u32.to_le_bytes()), (true, vec![]));
        drop((program, picture));
        assert_eq!(notes.take(), ["begin", "end 7", "free 5"]);

        // A program and a picture that go on after the machine was saved.
        for (name, word, end) in [("GLProcessPipe", 100u32, "end 7"), ("refcount", 5, "free 5")] {
            let (mut before, mut after) = (Reception::new(services.clone()), Reception::new(services.clone()));
            talk(&mut before, &[name.as_bytes(), b"\0", &word.to_le_bytes()].concat());
            notes.take();
            crate::record::test::pass(&mut before, &mut after);
            drop(after);
            assert_eq!(notes.take(), [end]);
        }

        assert!(!talk(&mut Reception::new(services.clone()), b"pipe:opengles\0").0, "we draw through shared memory");
        assert!(!talk(&mut Reception::new(services.clone()), &[b'a'; NAME_MOST + 1]).0);
        let without = directory(None, Vec::new(), clipboard, visitors, || {});
        assert!(!talk(&mut Reception::new(without), b"refcount\0").0, "nobody draws here");
    }
}
