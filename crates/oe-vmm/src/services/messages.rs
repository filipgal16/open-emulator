//! Services that talk in messages, each with its length in front.

use std::sync::Arc;

use crate::record::{Kept, Record};
use crate::services::Service;

/// The most that is said in answer to what arrived at once. Every answer of ours is far shorter: more comes
/// only from a guest that asks in heaps to make us store the replies, and we hang up on it.
const ANSWER_MOST: usize = 1 << 18;

/// Messages of text whose length comes first, as four hexadecimal digits.
struct Texts<F> {
    heard: Vec<u8>,
    /// Answers one message, with any number of messages.
    reply: F,
}

impl<F> Kept for Texts<F> {
    fn keep(&mut self, record: &mut Record) {
        self.heard.keep(record);
    }
}

impl<F: FnMut(&str) -> Vec<String> + Send> Service for Texts<F> {
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
        self.heard.extend(data);
        // Taken away all at once at the end: there may be a great many short messages.
        let mut taken = 0;
        while let Some((length, rest)) = self.heard[taken..].split_at_checked(4) {
            let length = std::str::from_utf8(length).ok().and_then(|digits| usize::from_str_radix(digits, 16).ok());
            let Some(length) = length else { return false };
            let Some(text) = rest.get(..length) else { break };
            for text in (self.reply)(&String::from_utf8_lossy(text)) {
                answer.extend(format!("{:04x}{text}", text.len()).into_bytes());
            }
            if answer.len() > ANSWER_MOST {
                return false;
            }
            taken += 4 + length;
        }
        self.heard.drain(..taken);
        true
    }
}

fn texts(reply: impl FnMut(&str) -> Vec<String> + Send + 'static) -> Box<dyn Service> {
    Box::new(Texts { heard: Vec::new(), reply })
}

/// The phone's sensors. The first question is which ones there are, one bit for each: only the one for
/// acceleration (bit 0). It does not move yet.
pub fn sensors() -> Box<dyn Service> {
    texts(|text| if text == "list-sensors" { vec!["1".to_string()] } else { Vec::new() })
}

/// The fingerprint sensor, which nobody ever touches.
pub fn fingers() -> Box<dyn Service> {
    texts(|_| Vec::new())
}

/// The PC's cameras that Android may use: none. Questions end with a zero. An answer has its length in front, as
/// eight hexadecimal digits, and starts with "ok" or "ko".
#[derive(Default)]
pub struct Cameras {
    heard: Vec<u8>,
}

impl Kept for Cameras {
    fn keep(&mut self, record: &mut Record) {
        self.heard.keep(record);
    }
}

impl Service for Cameras {
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
        self.heard.extend(data);
        let mut taken = 0;
        while let Some(end) = self.heard[taken..].iter().position(|byte| *byte == 0) {
            // The list has a line for every camera.
            let text = if self.heard[taken..].starts_with(b"list\0") { "ok:\n\0" } else { "ko:no camera\0" };
            answer.extend(format!("{:08x}{text}", text.len()).into_bytes());
            if answer.len() > ANSWER_MOST {
                return false;
            }
            taken += end + 1;
        }
        self.heard.drain(..taken);
        self.heard.len() <= WORD_MOST
    }
}

/// How the phone is held. Android's own test camera asks for that before every picture and turns the picture with
/// it: with four bytes that say how long the question is, and then the question. The answer begins the same way.
#[derive(Default)]
pub struct Posture {
    heard: Vec<u8>,
}

impl Kept for Posture {
    fn keep(&mut self, record: &mut Record) {
        self.heard.keep(record);
    }
}

impl Service for Posture {
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
        const QUESTION: &[u8] = b"\x04\0\0\0get\0";
        // What pulls at it, where north is, and how far it is turned, each in three directions. It stands upright.
        const UPRIGHT: [f32; 9] = [0., 9.8, 0., 0., 9.9, -47.7, 0., 0., 0.];
        self.heard.extend(data);
        let questions = self.heard.chunks_exact(QUESTION.len());
        let rest = questions.remainder().to_vec();
        for question in questions {
            if question != QUESTION || answer.len() > ANSWER_MOST {
                return false;
            }
            answer.extend((size_of_val(&UPRIGHT) as u32).to_le_bytes());
            answer.extend(UPRIGHT.iter().flat_map(|number| number.to_le_bytes()));
        }
        self.heard = rest;
        true
    }
}

/// The satellites, from which nothing is heard. Without anybody at the other end, Android's side of it crashes
/// and starts again, for ever.
pub struct Satellites;

impl Kept for Satellites {
    fn keep(&mut self, _: &mut Record) {}
}

impl Service for Satellites {
    fn hear(&mut self, _: &[u8], _: &mut Vec<u8>) -> bool {
        true
    }
}

/// The part of a phone that makes calls. It takes orders like an old modem, one on each line. This one is there
/// and can do nothing, as in a tablet.
#[derive(Default)]
pub struct Modem {
    heard: Vec<u8>,
}

impl Kept for Modem {
    fn keep(&mut self, record: &mut Record) {
        self.heard.keep(record);
    }
}

impl Service for Modem {
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
        self.heard.extend(data);
        let mut taken = 0;
        while let Some(end) = self.heard[taken..].iter().position(|byte| *byte == b'\r') {
            // The first order only says how to answer.
            let known = self.heard[taken..].starts_with(b"ATE0");
            answer.extend_from_slice(if known { b"OK\r" } else { b"ERROR\r" });
            if answer.len() > ANSWER_MOST {
                return false;
            }
            taken += end + 1;
        }
        self.heard.drain(..taken);
        self.heard.len() <= WORD_MOST
    }
}

/// Settings that Android fetches while it starts. A message with nothing but a zero ends the list.
pub fn boot_properties(properties: Vec<(String, String)>) -> Box<dyn Service> {
    texts(move |text| {
        if text != "list" {
            return Vec::new();
        }
        let lines = properties.iter().map(|(name, value)| format!("{name}={value}"));
        lines.chain(["\0".to_string()]).collect()
    })
}

/// Android says how far it is: that it has started, and then that it is still there. Every message has its
/// length in front as a number of four bytes, and gets itself back as an answer.
pub struct Progress<F> {
    heard: Vec<u8>,
    started: Arc<F>,
}

/// The longest message is a word.
const WORD_MOST: usize = 1024;

impl<F: Fn()> Progress<F> {
    pub fn new(started: Arc<F>) -> Self {
        Self { heard: Vec::new(), started }
    }
}

impl<F> Kept for Progress<F> {
    fn keep(&mut self, record: &mut Record) {
        self.heard.keep(record);
    }
}

impl<F: Fn() + Send + Sync> Service for Progress<F> {
    fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
        self.heard.extend(data);
        let mut taken = 0;
        while let Some((length, rest)) = self.heard[taken..].split_first_chunk() {
            let length = u32::from_le_bytes(*length) as usize;
            if length > WORD_MOST {
                return false;
            }
            let Some(word) = rest.get(..length) else { break };
            if word.starts_with(b"bootcomplete") {
                (self.started)();
            }
            answer.extend_from_slice(&self.heard[taken..taken + 4 + length]);
            if answer.len() > ANSWER_MOST {
                return false;
            }
            taken += 4 + length;
        }
        self.heard.drain(..taken);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn talk(service: &mut (impl Service + ?Sized), data: &[u8]) -> (bool, Vec<u8>) {
        let mut answer = Vec::new();
        (service.hear(data, &mut answer), answer)
    }

    #[test]
    fn texts_come_in_pieces_and_in_heaps() {
        let mut sensors = sensors();
        assert_eq!(talk(&mut *sensors, b"0006time:"), (true, vec![]));
        assert_eq!(talk(&mut *sensors, b"1000clist-sens"), (true, vec![]));
        assert_eq!(talk(&mut *sensors, b"ors000eset-delay:200\0"), (true, b"00011".to_vec()));
        assert!(!talk(&mut *super::sensors(), b"what").0, "no length");
    }

    #[test]
    fn there_are_no_cameras() {
        let mut cameras = Cameras::default();
        assert_eq!(talk(&mut cameras, b"li"), (true, vec![]));
        assert_eq!(talk(&mut cameras, b"st\0connect\0"), (true, b"00000005ok:\n\x000000000dko:no camera\0".to_vec()));
        assert!(!talk(&mut cameras, &[b'a'; WORD_MOST + 1]).0);
    }

    #[test]
    fn the_test_camera_hears_how_the_phone_is_held() {
        let mut posture = Posture::default();
        assert_eq!(talk(&mut posture, &[4, 0, 0, 0]), (true, vec![]));
        let (goes_on, answer) = talk(&mut posture, b"get\0\x04\0\0\0get\0\x04");
        assert!(goes_on && answer.len() == 2 * (4 + 9 * 4));
        assert_eq!((&answer[..4], &answer[8..12]), (&[36, 0, 0, 0][..], &9.8_f32.to_le_bytes()[..]));
        assert!(!talk(&mut posture, b"\0\0\0set\0").0, "it knows only this question");
    }

    #[test]
    fn settings_are_listed() {
        let mut properties = boot_properties(vec![("a.b".to_string(), "c d".to_string())]);
        assert_eq!(talk(&mut *properties, b"0004list"), (true, b"0007a.b=c d0001\0".to_vec()));
    }

    #[test]
    fn heaps_of_tiny_messages_take_no_time() {
        let start = std::time::Instant::now();
        assert_eq!(talk(&mut *sensors(), &b"0000".repeat(1 << 20)), (true, vec![]));
        // Far more than it takes, and far less than removing them one by one would.
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }

    #[test]
    fn nobody_makes_us_store_answers_without_end() {
        let questions = b"000clist-sensors".repeat(ANSWER_MOST / 4);
        let mut progress = Progress::new(Arc::new(|| {}));
        let services: [(&mut dyn Service, &[u8]); 3] = [
            (&mut *sensors(), &questions),
            (&mut Cameras::default(), &vec![0; 1 << 20]),
            (&mut progress, &vec![0; 1 << 20]),
        ];
        for (service, data) in services {
            let (goes_on, answer) = talk(service, data);
            assert!(!goes_on);
            assert!(answer.len() < ANSWER_MOST + 100);
        }
    }

    #[test]
    fn android_says_when_it_has_started() {
        let count = Arc::new(AtomicU32::new(0));
        let counter = count.clone();
        let mut progress = Progress::new(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        let messages = b"\x0a\0\0\0heartbeat\0\x0d\0\0\0bootcomplete\0";
        assert_eq!(talk(&mut progress, &messages[..20]), (true, messages[..14].to_vec()));
        assert_eq!(count.load(Ordering::Relaxed), 0);
        assert_eq!(talk(&mut progress, &messages[20..]), (true, messages[14..].to_vec()));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(!talk(&mut progress, &[0xFF; 4]).0);
    }

    #[test]
    fn the_modem_is_there_and_can_do_nothing() {
        let (mut modem, mut answer) = (Modem::default(), Vec::new());
        assert!(modem.hear(b"ATE0Q0V1\rAT+CR", &mut answer));
        assert!(modem.hear(b"EG=2\r", &mut answer));
        assert_eq!(answer, b"OK\rERROR\r");
        assert!(!modem.hear(&[b'A'; WORD_MOST + 1], &mut answer), "an order without an end");
    }
}
