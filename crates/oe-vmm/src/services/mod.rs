//! What Android's programs reach on our side by name: sensors, settings, and what drawing needs.
//!
//! On a phone these programs would talk to hardware. In Google's images they call the emulator: in Android 14
//! mostly through [sockets](crate::virtio::vsock), in older ones and for drawing through
//! [pipes](crate::goldfish::pipe). Either way the first thing they send is the name of a service.

mod drawing;
mod messages;

use std::sync::Arc;

use crate::goldfish::Renderer;

/// Our end of one channel. It closes when it is dropped.
pub trait Service: Send {
    /// Takes what the guest sent, and adds what there is to say to `answer`. `false` hangs up.
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool;
}

/// Opens the service with a name, if there is one.
pub type Directory = Arc<dyn Fn(&str) -> Option<Box<dyn Service>> + Send + Sync>;

/// The start of a channel: hears the name, ended by a zero, and then hands on to that service.
pub struct Reception {
    services: Directory,
    name: Vec<u8>,
    service: Option<Box<dyn Service>>,
}

/// No service has a longer name.
const NAME_MOST: usize = 256;

impl Reception {
    pub fn new(services: Directory) -> Self {
        Self { services, name: Vec::new(), service: None }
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
        let name = String::from_utf8_lossy(&self.name);
        let name = name.strip_prefix("pipe:").unwrap_or(&name);
        self.service = (self.services)(name);
        if self.service.is_none() {
            trace!("a call for {name:?}");
        }
        let rest = &data[end + 1..];
        self.service.as_mut().is_some_and(|service| rest.is_empty() || service.hear(rest, answer))
    }
}

/// The services of this machine. `properties` are settings that Android fetches while it starts, and
/// `started` is called when it has.
pub fn directory(
    renderer: Option<Arc<dyn Renderer>>,
    properties: Vec<(String, String)>,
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
            "clipboard" => Box::new(messages::Clipboard),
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
        let services = directory(Some(notes.clone()), Vec::new(), || {});
        let mut program = Reception::new(services.clone());
        assert_eq!(talk(&mut program, b"pipe:GLProcess"), (true, vec![]));
        assert_eq!(talk(&mut program, b"Pipe\0\x64\0\0\0"), (true, 7u64.to_le_bytes().to_vec()));
        let mut picture = Reception::new(services.clone());
        assert_eq!(talk(&mut picture, b"refcount\0"), (true, vec![]));
        assert_eq!(talk(&mut picture, &5u32.to_le_bytes()), (true, vec![]));
        drop((program, picture));
        assert_eq!(notes.take(), ["begin", "end 7", "free 5"]);

        assert!(!talk(&mut Reception::new(services.clone()), b"pipe:opengles\0").0, "we draw through shared memory");
        assert!(!talk(&mut Reception::new(services.clone()), &[b'a'; NAME_MOST + 1]).0);
        assert!(!talk(&mut Reception::new(directory(None, Vec::new(), || {})), b"refcount\0").0, "nobody draws here");
    }
}
