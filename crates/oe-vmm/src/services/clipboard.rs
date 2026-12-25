//! One clipboard for Android and the PC.
//!
//! Android 14 calls the service `clipboard` while it starts (its `EmulatorClipboardMonitor`). From then on each
//! side sends a message when something is copied there: the length of the text as a number of four bytes, the
//! lowest first, and then the text in UTF-8. Nothing is ever answered.
//!
//! What came from one side is not sent back to it: we keep the text that both sides have, and do not pass it to
//! the side that it came from.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::record::{Kept, Record};
use crate::services::{Service, Wake};

/// The longest text that is shared, in bytes.
pub const TEXT_MOST: usize = 1 << 20;

/// The clipboard as both sides share it.
pub struct Clipboard {
    /// Puts a text on the PC's clipboard. It must not wait.
    put: Box<dyn Fn(&str) + Send + Sync>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// What was copied last, if it is a text that both sides are to have.
    text: Option<String>,
    /// It came from the PC, so the PC has it for sure. What Android copied may not have arrived there.
    from_pc: bool,
    /// Android has not been given it yet.
    unsent: bool,
    /// Android's channel: how many there have been, so that only the newest is used, and how to wake its carrier.
    channels: u64,
    wake: Option<Wake>,
    /// The start of a message from Android, and how much is still to come of one that is too long to keep.
    heard: Vec<u8>,
    skip: usize,
}

impl Clipboard {
    pub fn new(put: impl Fn(&str) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { put: Box::new(put), state: Mutex::default() })
    }

    /// Something was copied on the PC: a text to share, or `None` for anything else.
    pub fn copied_on_pc(&self, text: Option<String>) {
        let text = text.filter(|text| (1..=TEXT_MOST).contains(&text.len()));
        let mut state = self.state();
        if state.text == text {
            return;
        }
        state.unsent = text.is_some();
        (state.text, state.from_pc) = (text, true);
        if state.unsent
            && let Some(wake) = &state.wake
        {
            wake();
        }
    }

    /// A new channel from Android. It replaces the one before.
    pub fn channel(self: &Arc<Self>) -> Box<dyn Service> {
        let mut state = self.state();
        state.channels += 1;
        (state.wake, state.heard, state.skip) = (None, Vec::new(), 0);
        // The new one has been given nothing yet: Android may have started again.
        state.unsent = state.text.is_some();
        Box::new(Channel { clipboard: self.clone(), number: state.channels })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn copied_in_android(&self, state: &mut State, text: Option<String>) {
        // Android sends an empty text when its clipboard is emptied or gets something that is not text. The PC
        // keeps what it has then.
        // Line ends as they come back from the PC, so that the two compare equal.
        let text = text.filter(|text| !text.is_empty()).map(|text| text.replace("\r\n", "\n"));
        if state.from_pc && state.text == text {
            return;
        }
        // The same text from Android again is put again: the PC's clipboard may have been busy the last time.
        if let Some(text) = &text {
            (self.put)(text);
        }
        (state.text, state.from_pc, state.unsent) = (text, false, false);
    }
}

struct Channel {
    clipboard: Arc<Clipboard>,
    number: u64,
}

/// Without the text: the PC tells us what it has whenever the machine starts.
impl Kept for Channel {
    fn keep(&mut self, record: &mut Record) {
        let mut state = self.clipboard.state();
        let State { heard, skip, .. } = &mut *state;
        record.keep([heard, skip]);
    }
}

impl Service for Channel {
    fn hear(&mut self, data: &[u8], _: &mut Vec<u8>) -> bool {
        let mut state = self.clipboard.state();
        if state.channels != self.number {
            return false;
        }
        let mut heard = std::mem::take(&mut state.heard);
        heard.extend(data);
        let mut rest = &heard[..];
        loop {
            let skipped = state.skip.min(rest.len());
            (rest, state.skip) = (&rest[skipped..], state.skip - skipped);
            let Some((length, after)) = rest.split_first_chunk() else { break };
            let length = u32::from_le_bytes(*length) as usize;
            if length > TEXT_MOST {
                (rest, state.skip) = (after, length);
                self.clipboard.copied_in_android(&mut state, None);
                continue;
            }
            let Some((text, after)) = after.split_at_checked(length) else { break };
            rest = after;
            self.clipboard.copied_in_android(&mut state, Some(String::from_utf8_lossy(text).into_owned()));
        }
        // Taken away all at once: a packet may hold a great many short messages.
        let taken = heard.len() - rest.len();
        heard.drain(..taken);
        state.heard = heard;
        true
    }

    fn attach(&mut self, wake: Wake) {
        let mut state = self.clipboard.state();
        if state.channels == self.number {
            state.wake = Some(wake);
        }
    }

    fn say(&mut self, message: &mut Vec<u8>) -> bool {
        let mut state = self.clipboard.state();
        if state.channels == self.number
            && state.unsent
            && let Some(text) = &state.text
        {
            message.extend((text.len() as u32).to_le_bytes());
            message.extend(text.as_bytes());
            state.unsent = false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A PC that writes down what is put on its clipboard.
    fn pc() -> (Arc<Clipboard>, Arc<Mutex<Vec<String>>>) {
        let put = Arc::new(Mutex::new(Vec::new()));
        let notes = put.clone();
        (Clipboard::new(move |text| notes.lock().unwrap().push(text.to_string())), put)
    }

    fn message(text: &str) -> Vec<u8> {
        [&(text.len() as u32).to_le_bytes()[..], text.as_bytes()].concat()
    }

    fn said(channel: &mut Box<dyn Service>) -> Vec<u8> {
        let mut said = Vec::new();
        channel.say(&mut said);
        said
    }

    fn hear(channel: &mut Box<dyn Service>, data: &[u8]) -> bool {
        let mut answer = Vec::new();
        let goes_on = channel.hear(data, &mut answer);
        assert!(answer.is_empty(), "nothing is answered");
        goes_on
    }

    fn copy(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn what_the_pc_copies_reaches_android_once() {
        let (clipboard, put) = pc();
        // Copied before Android has started.
        clipboard.copied_on_pc(copy("Grüße 👋\nzwei"));
        let mut channel = clipboard.channel();
        let wakes = Arc::new(AtomicU32::new(0));
        let counter = wakes.clone();
        channel.attach(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        assert_eq!(said(&mut channel), message("Grüße 👋\nzwei"));
        assert!(said(&mut channel).is_empty());
        clipboard.copied_on_pc(copy("two"));
        clipboard.copied_on_pc(copy("three"));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert_eq!(said(&mut channel), message("three"), "only the newest");
        assert!(put.lock().unwrap().is_empty());
    }

    #[test]
    fn nothing_goes_back_where_it_came_from() {
        let (clipboard, put) = pc();
        let mut channel = clipboard.channel();
        assert!(hear(&mut channel, &message("from Android: ä 🎉")));
        clipboard.copied_on_pc(copy("from Android: ä 🎉"));
        assert!(said(&mut channel).is_empty());
        clipboard.copied_on_pc(copy("from the PC"));
        assert_eq!(said(&mut channel), message("from the PC"));
        assert!(hear(&mut channel, &message("from the PC")));
        assert_eq!(*put.lock().unwrap(), ["from Android: ä 🎉"]);
    }

    #[test]
    fn what_is_not_shared_stays_and_is_forgotten() {
        let (clipboard, put) = pc();
        let mut channel = clipboard.channel();
        assert!(hear(&mut channel, &message("a")));
        // A password, a picture or a huge text on the PC: Android hears nothing, and can copy "a" again.
        for private in [None, copy(""), Some("x".repeat(TEXT_MOST + 1))] {
            clipboard.copied_on_pc(copy("b"));
            clipboard.copied_on_pc(private);
            assert!(said(&mut channel).is_empty());
            assert!(hear(&mut channel, &message("a")));
        }
        // Android empties its clipboard: the PC keeps its text, which can be sent again.
        assert!(hear(&mut channel, &message("")));
        clipboard.copied_on_pc(copy("a"));
        assert_eq!(said(&mut channel), message("a"));
        assert_eq!(*put.lock().unwrap(), ["a"; 4]);
        clipboard.copied_on_pc(Some("y".repeat(TEXT_MOST)));
        assert_eq!(said(&mut channel).len(), 4 + TEXT_MOST);
    }

    #[test]
    fn what_android_copies_again_is_put_again() {
        let (clipboard, put) = pc();
        let mut channel = clipboard.channel();
        assert!(hear(&mut channel, &message("a")));
        assert!(hear(&mut channel, &message("a")));
        assert_eq!(*put.lock().unwrap(), ["a", "a"]);
    }

    #[test]
    fn line_ends_alone_make_no_new_text() {
        let (clipboard, put) = pc();
        let mut channel = clipboard.channel();
        assert!(hear(&mut channel, &message("a\r\nb")));
        clipboard.copied_on_pc(copy("a\nb"));
        assert!(said(&mut channel).is_empty());
        assert_eq!(*put.lock().unwrap(), ["a\nb"]);
    }

    #[test]
    fn a_new_channel_is_given_the_shared_text() {
        let (clipboard, _) = pc();
        let mut first = clipboard.channel();
        clipboard.copied_on_pc(copy("text"));
        assert_eq!(said(&mut first), message("text"));
        assert_eq!(said(&mut clipboard.channel()), message("text"));
    }

    #[test]
    fn messages_in_pieces_and_of_absurd_length() {
        let (clipboard, put) = pc();
        let mut channel = clipboard.channel();
        let two = [message("one"), message("zwölf")].concat();
        for piece in two.chunks(3) {
            assert!(hear(&mut channel, piece));
        }
        // A text that is too long is read past, and the next one arrives.
        assert!(hear(&mut channel, &(TEXT_MOST as u32 + 1).to_le_bytes()));
        assert!(hear(&mut channel, &vec![b'x'; TEXT_MOST]));
        assert!(hear(&mut channel, &[&b"x"[..], &message("after")].concat()));
        assert_eq!(*put.lock().unwrap(), ["one", "zwölf", "after"]);
        assert!(hear(&mut channel, &[0xFF; 4]));
        assert!(hear(&mut channel, &vec![0; TEXT_MOST]));
        assert!(clipboard.state().heard.is_empty(), "nothing of it is kept");
    }

    #[test]
    fn only_the_newest_channel_counts() {
        let (clipboard, put) = pc();
        let mut old = clipboard.channel();
        assert!(hear(&mut old, b"\x09\0\0\0half"));
        let mut new = clipboard.channel();
        clipboard.copied_on_pc(copy("text"));
        assert!(said(&mut old).is_empty());
        assert!(!hear(&mut old, b"more"), "hung up");
        assert_eq!(said(&mut new), message("text"));
        assert!(hear(&mut new, &message("whole")));
        assert_eq!(*put.lock().unwrap(), ["whole"]);
    }
}
