//! Android 11's side of adb. It has no socket that a program on the PC could call. Its adb calls us instead,
//! and waits for somebody who wants to talk to it.
//!
//! It says `accept`. When a program on the PC has connected, we say `ok`, and it says `start`. From there on
//! everything is adb's own. Then it calls again, for the next program.

use std::collections::{BTreeMap, VecDeque};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::record::{Kept, Record};
use crate::services::{Service, Wake};
use crate::streams::{self, Incoming, Outgoing};

/// How much of what Android said may wait for the program on the PC.
const BEHIND_MOST: usize = 1 << 20;
/// How much Android may say before we said `ok`.
const EARLY_MOST: usize = 64;
/// How many programs may wait for Android. adb tries again and again while Android starts.
const VISITORS_MOST: usize = 16;

/// The programs that have connected and that Android has not taken yet.
#[derive(Default)]
pub struct Visitors {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    streams: VecDeque<TcpStream>,
    /// How many channels there have been: each has a number.
    channels: u64,
    /// Wakes the channels on which Android waits.
    waiting: BTreeMap<u64, Wake>,
}

impl Visitors {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn arrived(&self, stream: TcpStream) {
        let mut state = self.state();
        // The one that has waited longest has most likely given up.
        if state.streams.len() == VISITORS_MOST {
            state.streams.pop_front();
        }
        state.streams.push_back(stream);
        for wake in state.waiting.values() {
            wake();
        }
    }

    pub fn channel(self: &Arc<Self>) -> Box<dyn Service> {
        let mut state = self.state();
        state.channels += 1;
        let number = state.channels;
        Box::new(Channel { visitors: self.clone(), number, wake: None, stage: Stage::Called, heard: Vec::new() })
    }
}

enum Stage {
    /// The machine was saved, and nobody on the PC is there any more. We hang up, and Android calls again.
    Over,
    /// We wait for `accept`.
    Called,
    /// Android waits for a visitor.
    Accepts,
    /// We wait for `start`.
    Found(TcpStream),
    Talks {
        incoming: Incoming,
        outgoing: Outgoing,
        /// How much has not gone out yet.
        behind: Arc<AtomicUsize>,
    },
}

struct Channel {
    visitors: Arc<Visitors>,
    number: u64,
    wake: Option<Wake>,
    stage: Stage,
    /// The start of a word.
    heard: Vec<u8>,
}

impl Channel {
    /// Whether the word that Android is to say now has come. `None` if it says something else.
    fn heard(&mut self, word: &[u8]) -> Option<bool> {
        if self.heard.len() < word.len() {
            return word.starts_with(&self.heard).then_some(false);
        }
        self.heard.starts_with(word).then(|| {
            self.heard.drain(..word.len());
            true
        })
    }

    fn talk(&mut self, stream: &TcpStream) -> Option<Stage> {
        let (wake, behind) = (self.wake.clone()?, Arc::new(AtomicUsize::new(0)));
        let (their_wake, left) = (wake.clone(), behind.clone());
        let sent = move |size| {
            let before = left.fetch_sub(size, Ordering::AcqRel);
            // Android only waits if there was no room.
            if before >= BEHIND_MOST && before - size < BEHIND_MOST {
                their_wake();
            }
        };
        let (incoming, outgoing) = streams::carry(stream, move || wake(), sent).ok()?;
        Some(Stage::Talks { incoming, outgoing, behind })
    }

    fn send(&mut self, data: &[u8]) -> bool {
        let Stage::Talks { outgoing, behind, .. } = &self.stage else { return false };
        behind.fetch_add(data.len(), Ordering::AcqRel);
        outgoing.send(data.to_vec()).is_ok()
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.visitors.state().waiting.remove(&self.number);
    }
}

impl Kept for Channel {
    fn keep(&mut self, record: &mut Record) {
        if record.is_read() {
            self.stage = Stage::Over;
        }
    }
}

impl Service for Channel {
    fn hear(&mut self, data: &[u8], _: &mut Vec<u8>) -> bool {
        if matches!(self.stage, Stage::Over) {
            return false;
        }
        if !matches!(self.stage, Stage::Talks { .. }) {
            self.heard.extend(data);
        }
        if matches!(self.stage, Stage::Called) {
            match self.heard(b"accept") {
                Some(true) => self.stage = Stage::Accepts,
                other => return other.is_some(),
            }
            // Somebody may be there already.
            if let Some(wake) = &self.wake {
                wake();
            }
        }
        if matches!(self.stage, Stage::Found(_)) {
            match self.heard(b"start") {
                Some(true) => {}
                other => return other.is_some(),
            }
            let Stage::Found(stream) = std::mem::replace(&mut self.stage, Stage::Called) else { unreachable!() };
            let Some(talks) = self.talk(&stream) else { return false };
            self.stage = talks;
            let rest = std::mem::take(&mut self.heard);
            return rest.is_empty() || self.send(&rest);
        }
        // While it waits it has nothing to say. A little is kept, in case it is early.
        if matches!(self.stage, Stage::Accepts) { self.heard.len() <= EARLY_MOST } else { self.send(data) }
    }

    fn attach(&mut self, wake: Wake) {
        self.wake = Some(wake);
    }

    fn say(&mut self, message: &mut Vec<u8>) -> bool {
        match &mut self.stage {
            Stage::Accepts => {
                let mut state = self.visitors.state();
                if let Some(stream) = state.streams.pop_front() {
                    state.waiting.remove(&self.number);
                    self.stage = Stage::Found(stream);
                    message.extend(b"ok");
                } else if let Some(wake) = &self.wake {
                    state.waiting.insert(self.number, wake.clone());
                }
                true
            }
            Stage::Talks { incoming, .. } => match incoming.try_recv() {
                Ok(data) => {
                    message.extend(data);
                    true
                }
                Err(error) => error != TryRecvError::Disconnected,
            },
            Stage::Called | Stage::Found(_) => true,
            Stage::Over => false,
        }
    }

    fn has_room(&self) -> bool {
        !matches!(&self.stage, Stage::Talks { behind, .. } if behind.load(Ordering::Acquire) >= BEHIND_MOST)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    use super::*;

    fn android(visitors: &Arc<Visitors>) -> (Box<dyn Service>, Receiver<()>) {
        let (ring, bell) = channel();
        let mut service = visitors.channel();
        service.attach(Arc::new(move || {
            let _ = ring.send(());
        }));
        (service, bell)
    }

    /// Both ends of a connection.
    fn connection() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let pc = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        pc.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        (pc, listener.accept().unwrap().0)
    }

    /// What it says next, or None if it hangs up.
    fn said(service: &mut Box<dyn Service>, bell: &Receiver<()>) -> Option<Vec<u8>> {
        let mut message = Vec::new();
        while service.say(&mut message) {
            if !message.is_empty() {
                return Some(message);
            }
            bell.recv_timeout(Duration::from_secs(10)).expect("to be woken");
        }
        None
    }

    fn hear(service: &mut Box<dyn Service>, data: &[u8]) -> bool {
        service.hear(data, &mut Vec::new())
    }

    #[test]
    fn android_waits_for_a_program_and_talks_to_it() {
        let visitors = Arc::new(Visitors::default());
        let (mut service, bell) = android(&visitors);
        assert!(hear(&mut service, b"acc") && hear(&mut service, b"ept"));
        assert!(service.say(&mut Vec::new()), "nobody there yet");
        let (mut pc, ours) = connection();
        visitors.arrived(ours);
        assert_eq!(said(&mut service, &bell).unwrap(), b"ok");
        // Another channel has to wait for another program.
        let (mut second, _) = android(&visitors);
        let mut nothing = Vec::new();
        assert!(hear(&mut second, b"accept") && second.say(&mut nothing) && nothing.is_empty());

        assert!(hear(&mut service, b"startCNXN"));
        let mut heard = [0; 4];
        pc.read_exact(&mut heard).unwrap();
        assert_eq!(&heard, b"CNXN");
        pc.write_all(b"hello").unwrap();
        assert_eq!(said(&mut service, &bell).unwrap(), b"hello");
        drop(pc);
        assert_eq!(said(&mut service, &bell), None);
    }

    #[test]
    fn android_has_to_call_again_after_the_machine_was_saved() {
        let visitors = Arc::new(Visitors::default());
        let ((mut before, _), (mut after, _)) = (android(&visitors), android(&visitors));
        assert!(hear(&mut before, b"accept"));
        crate::record::test::pass(&mut *before, &mut *after);
        assert!(!after.say(&mut Vec::new()) && !hear(&mut after, b"start"));
    }

    #[test]
    fn a_program_that_came_first_is_kept_and_hears_the_end() {
        let visitors = Arc::new(Visitors::default());
        let (mut pc, ours) = connection();
        visitors.arrived(ours);
        let (mut service, bell) = android(&visitors);
        assert!(hear(&mut service, b"accept"));
        assert_eq!(said(&mut service, &bell).unwrap(), b"ok");
        assert!(hear(&mut service, b"start"));
        drop(service);
        assert_eq!(pc.read(&mut [0; 9]).unwrap(), 0);
        assert!(visitors.state().waiting.is_empty());
    }

    #[test]
    fn android_waits_when_the_program_does_not_read() {
        let visitors = Arc::new(Visitors::default());
        let (mut pc, ours) = connection();
        visitors.arrived(ours);
        let (mut service, bell) = android(&visitors);
        assert!(hear(&mut service, b"accept"));
        said(&mut service, &bell).unwrap();
        assert!(hear(&mut service, b"start"));
        let mut sent = 0;
        while service.has_room() {
            assert!(hear(&mut service, &[7; 1 << 16]));
            sent += 1 << 16;
            assert!(sent < 1 << 30, "it never stops");
        }
        while bell.try_recv().is_ok() {}
        let mut buffer = vec![0; sent];
        pc.read_exact(&mut buffer).unwrap();
        bell.recv_timeout(Duration::from_secs(10)).expect("to hear that there is room");
        assert!(service.has_room());
    }

    #[test]
    fn other_words_hang_up() {
        let visitors = Arc::new(Visitors::default());
        assert!(!hear(&mut android(&visitors).0, b"reject"));
        let (mut service, _bell) = android(&visitors);
        assert!(hear(&mut service, b"accept"));
        assert!(!hear(&mut service, &[b'x'; EARLY_MOST + 1]));
    }
}
