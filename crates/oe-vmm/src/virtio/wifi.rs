//! The phone's Wi-Fi.
//!
//! Google's Android images come with a radio that exists in memory only, Linux's `mac80211_hwsim`. Its air is
//! outside the machine: we get every frame that it sends, and it hears what we give it. In that air stands one
//! [access point](crate::net::wifi), and behind it is our own [router](crate::net).
//!
//! The radio talks in messages of Linux's netlink. They have a head, and then facts, each with its size and its
//! number in front.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use crate::net::packet::{self, ETHERNET, Mac};
use crate::net::wifi::{self, AccessPoint, BEAT, FREQUENCY};
use crate::net::{self, Card, NameServers, Router};
use crate::record::{Kept, Record};
use crate::virtio::queue::{Chain, Queue};
use crate::virtio::{Bell, Device, Kind, Settings};

const FROM_GUEST: usize = 0;
const TO_GUEST: usize = 1;

/// The size of the message, 12 bytes about who sent it, what it is, and three more.
const HEAD: usize = 20;
/// What a message is: a frame, or that the air took one.
const FRAME: u8 = 2;
const SENT: u8 = 3;

/// The numbers of the facts.
mod fact {
    pub const RECEIVER: u16 = 1;
    pub const SENDER: u16 = 2;
    pub const FRAME: u16 = 3;
    pub const FLAGS: u16 = 4;
    pub const RATE: u16 = 5;
    pub const SIGNAL: u16 = 6;
    pub const ATTEMPTS: u16 = 7;
    pub const COOKIE: u16 = 8;
    pub const FREQUENCY: u16 = 19;
}

/// The one a frame was for has confirmed it.
const CONFIRMED: u32 = 4;

/// How well the phone hears us: very well.
const SIGNAL: i32 = -50;
/// The speed of our frames is the last in the radio's list, 54 Mbit/s.
const FASTEST: u32 = 11;

/// How many messages may wait for the guest.
const WAITING_MOST: usize = 1024;
/// No message is longer than a page.
const MESSAGE_MOST: usize = 4096;

/// The address our router knows the guest by. The access point puts the real one in its place.
const GUEST_MAC: Mac = [2, 0, 0, 0, 0, 1];

/// What the guest's settings call the radio by: the middle of its address.
pub const RADIO: &str = "5554";

pub struct Wifi {
    find_names: Option<NameServers>,
    router: Option<Router>,
    air: Air,
    message: Vec<u8>,
}

struct Air {
    /// The own address of the radio that has joined. As long as none has, of the last one that sent something.
    radio: Option<Mac>,
    point: AccessPoint,
    /// Messages for the guest, and buffers from it for the next ones.
    waiting: VecDeque<Vec<u8>>,
    spare: VecDeque<Chain>,
    last_beat: Instant,
    /// Tells the pieces of one split packet from those of the next.
    identification: u16,
}

impl Wifi {
    pub fn new(find_names: NameServers) -> Self {
        let air = Air {
            radio: None,
            point: AccessPoint::default(),
            waiting: VecDeque::new(),
            spare: VecDeque::new(),
            last_beat: Instant::now(),
            identification: 0,
        };
        Self { find_names: Some(find_names), router: None, air, message: vec![0; MESSAGE_MOST] }
    }

    fn hear(&mut self, size: usize, now: Instant) {
        let Some(sent) = Sent::parse(&self.message[..size]) else { return };
        let frame = &mut self.message[sent.frame.clone()];
        let near = sent.frequency == FREQUENCY;
        self.air.waiting.push_back(sent.confirm(near && wifi::is_for_us(frame)));
        let (before, mut answers) = (self.air.point.phone(), Vec::new());
        if near
            && let (Some(packet), Some(router)) = (self.air.point.hear(frame, &mut answers), &mut self.router)
        {
            router.receive(packet, now);
        }
        for answer in answers {
            self.air.waiting.push_back([frame_head(sent.radio, answer.len()), answer].concat());
        }
        let phone = self.air.point.phone();
        if phone.is_none() || phone != before {
            self.air.radio = Some(sent.radio);
        }
        if phone != before {
            let did = if phone.is_some() { "joined" } else { "left" };
            note!("Android has {did} its Wi-Fi");
        }
    }
}

/// A frame that the radio sent.
struct Sent {
    radio: Mac,
    frame: Range<usize>,
    flags: u32,
    /// The speeds it was to be tried at, and how often each.
    attempts: [u8; 8],
    cookie: [u8; 8],
    frequency: u32,
}

impl Sent {
    fn parse(message: &[u8]) -> Option<Self> {
        if message.get(16) != Some(&FRAME) {
            return None;
        }
        let mut sent =
            Self { radio: [0; 6], frame: 0..0, flags: 0, attempts: [0; 8], cookie: [0; 8], frequency: 0 };
        let mut at = HEAD;
        while let Some([size, more_size, number, more_number]) = message.get(at..at + 4) {
            let (size, number) = (u16::from_le_bytes([*size, *more_size]), u16::from_le_bytes([*number, *more_number]));
            let place = at + 4..at + usize::from(size);
            let content = message.get(place.clone())?;
            match number {
                fact::SENDER => sent.radio = content.try_into().ok()?,
                fact::FRAME => sent.frame = place,
                fact::FLAGS => sent.flags = u32::from_le_bytes(content.try_into().ok()?),
                fact::ATTEMPTS => sent.attempts = content.try_into().ok()?,
                fact::COOKIE => sent.cookie = content.try_into().ok()?,
                fact::FREQUENCY => sent.frequency = u32::from_le_bytes(content.try_into().ok()?),
                _ => {}
            }
            at += usize::from(size).next_multiple_of(4);
        }
        (!sent.frame.is_empty()).then_some(sent)
    }

    /// Tells the radio what became of its frame. It keeps every frame until it hears that.
    fn confirm(&self, confirmed: bool) -> Vec<u8> {
        let flags = self.flags | if confirmed { CONFIRMED } else { 0 };
        // The first speed worked at once, and no other was tried.
        let attempts = [self.attempts[0], 1, 0xFF, 0, 0xFF, 0, 0xFF, 0];
        message(
            SENT,
            &[
                (fact::SENDER, &self.radio),
                (fact::FLAGS, &flags.to_le_bytes()),
                (fact::SIGNAL, &SIGNAL.to_le_bytes()),
                (fact::ATTEMPTS, &attempts),
                (fact::COOKIE, &self.cookie),
            ],
        )
    }
}

fn message(what: u8, facts: &[(u16, &[u8])]) -> Vec<u8> {
    let mut message = vec![0; HEAD];
    (message[16], message[17]) = (what, 1);
    for (number, content) in facts {
        message.resize(message.len().next_multiple_of(4), 0);
        message.extend_from_slice(&(4 + content.len() as u16).to_le_bytes());
        message.extend_from_slice(&number.to_le_bytes());
        message.extend_from_slice(content);
    }
    let size = message.len() as u32;
    message[..4].copy_from_slice(&size.to_le_bytes());
    message
}

/// Everything in a message that comes before a frame of `size` bytes for the radio.
fn frame_head(radio: Mac, size: usize) -> Vec<u8> {
    let mut head = message(
        FRAME,
        &[
            (fact::RECEIVER, &radio),
            (fact::RATE, &FASTEST.to_le_bytes()),
            (fact::SIGNAL, &SIGNAL.to_le_bytes()),
            (fact::FREQUENCY, &FREQUENCY.to_le_bytes()),
            (fact::FRAME, &[]),
        ],
    );
    let (whole, start) = ((head.len() + size) as u32, head.len() - 4);
    head[..4].copy_from_slice(&whole.to_le_bytes());
    head[start..start + 2].copy_from_slice(&(4 + size as u16).to_le_bytes());
    head
}

struct ToPhone<'a> {
    queue: &'a mut Queue,
    air: &'a mut Air,
}

impl Card for ToPhone<'_> {
    fn send(&mut self, heads: &[u8], data: [&[u8]; 2], cut: Option<u16>) -> bool {
        let kind = [heads[ETHERNET - 2], heads[ETHERNET - 1]];
        // Without a phone, packets are lost.
        let (Some(radio), Some(_)) = (self.air.radio, self.air.point.carry(kind)) else { return true };
        let cut = cut.map(|cut| usize::from(cut).max(1));
        // What comes from outside may be longer than the radio takes.
        let long = cut.is_none() && kind == packet::IS_IP.to_be_bytes() && heads.len() > ETHERNET + packet::MTU;
        let pieces = match cut {
            Some(cut) => (data[0].len() + data[1].len()).div_ceil(cut).max(1),
            None if long => (heads.len() - ETHERNET - packet::IP).div_ceil(packet::FRAGMENT),
            None => 1,
        };
        // Every piece takes a buffer of its own, all at once. If the queue is too short for that, the packet is
        // lost.
        if pieces > usize::from(self.queue.size()) {
            return true;
        }
        while self.air.spare.len() < pieces {
            let Some(chain) = self.queue.pop() else { return false };
            if chain.writable() == 0 {
                self.queue.push(chain);
            } else {
                self.air.spare.push_back(chain);
            }
        }
        let mut used: Vec<Chain> = self.air.spare.drain(..pieces).collect();
        let mut free = used.iter_mut();
        let point = &mut self.air.point;
        let mut send = |heads: &[u8], data: [&[u8]; 2]| {
            let (Some(chain), Some(outer)) = (free.next(), point.carry(kind)) else { return };
            let heads = &heads[ETHERNET..];
            let size = outer.len() + heads.len() + data[0].len() + data[1].len();
            for part in [&frame_head(radio, size)[..], &outer, heads, data[0], data[1]] {
                // It fails if the guest gave us memory that does not exist; the packet is lost then.
                let _ = chain.write(part);
            }
        };
        match cut {
            Some(cut) => packet::cut(heads, data, cut, send),
            None if long => {
                self.air.identification = self.air.identification.wrapping_add(1);
                packet::fragment(heads, self.air.identification, send);
            }
            None => send(heads, data),
        }
        self.queue.push_all(used);
        true
    }
}

/// The phone stays joined to the access point.
impl Kept for Wifi {
    fn keep(&mut self, record: &mut Record) {
        let Air { radio, point, waiting, identification, .. } = &mut self.air;
        record.keep([radio, point, waiting, identification]);
        net::keep(&mut self.router, record);
    }
}

impl Device for Wifi {
    fn kind(&self) -> Kind {
        Kind::Wifi
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> Vec<u16> {
        vec![256, 256]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        Arc::new(Vec::new())
    }

    fn attach(&mut self, bell: Arc<dyn Bell>) {
        let router = self.find_names.take().and_then(|find_names| Router::new(GUEST_MAC, find_names, bell, Some(BEAT)));
        self.router = router.map(Router::only_named);
    }

    fn start(&mut self, _: u64) {
        self.air.radio = None;
        self.air.point = AccessPoint::default();
        self.air.waiting.clear();
        self.air.spare.clear();
        if let Some(router) = &mut self.router {
            router.reset();
        }
    }

    fn work(&mut self, queues: &mut [Queue]) {
        let now = Instant::now();
        // The bell for one beat may ring a little before the last one is over.
        if now.duration_since(self.air.last_beat) >= BEAT * 3 / 4 {
            self.air.last_beat = now;
            // Everything else that gets lost comes again by itself.
            if queues[TO_GUEST].remind() {
                note!("Android's Wi-Fi missed an interrupt, and gets it again");
            }
            // Something waits only if the guest does not take it. Beacons must not pile up then.
            if let Some(radio) = self.air.radio
                && self.air.waiting.is_empty()
            {
                let beacon = self.air.point.beacon();
                self.air.waiting.push_back([frame_head(radio, beacon.len()), beacon].concat());
            }
        }
        // A guest that sends and sends without taking our answers has to wait.
        while self.air.waiting.len() < WAITING_MOST
            && let Some(mut chain) = queues[FROM_GUEST].pop()
        {
            // The buffer is larger than what is in it.
            let mut size = chain.read(&mut self.message[..HEAD]).unwrap_or(0);
            if size == HEAD {
                let whole = u32::from_le_bytes([self.message[0], self.message[1], self.message[2], self.message[3]]);
                let end = (whole as usize).clamp(HEAD, MESSAGE_MOST);
                size += chain.read(&mut self.message[HEAD..end]).unwrap_or(0);
            }
            queues[FROM_GUEST].push(chain);
            self.hear(size, now);
        }
        queues[FROM_GUEST].signal();

        let queue = &mut queues[TO_GUEST];
        while !self.air.waiting.is_empty()
            && let Some(mut chain) = self.air.spare.pop_front().or_else(|| queue.pop())
        {
            if let Some(message) = self.air.waiting.pop_front() {
                let _ = chain.write(&message);
            }
            queue.push(chain);
        }
        if let Some(router) = &mut self.router
            && self.air.waiting.is_empty()
        {
            router.work(&mut ToPhone { queue, air: &mut self.air }, now);
        }
        queue.signal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::ROUTER_MAC;
    use crate::virtio::queue::tests::queue;

    const PHONE: Mac = [2, 0x15, 0xB2, 0, 0, 0];

    /// The radio sends the frame of a phone that wants to join.
    fn joining(frequency: u32) -> Vec<u8> {
        sending(PHONE, 0, frequency)
    }

    /// A radio sends a frame with nothing in it.
    fn sending(radio: Mac, kind: u8, frequency: u32) -> Vec<u8> {
        let frame = [&[kind, 0, 0, 0][..], &ROUTER_MAC, &radio, &ROUTER_MAC, &[0x10, 0]].concat();
        let facts: [(u16, &[u8]); 6] = [
            (fact::SENDER, &radio),
            (fact::FRAME, &frame),
            (fact::FLAGS, &[3, 0, 0, 0]),
            (fact::ATTEMPTS, &[7, 3, 1, 3, 0xFF, 0, 0xFF, 0]),
            (fact::COOKIE, b"a cookie"),
            (fact::FREQUENCY, &frequency.to_le_bytes()),
        ];
        message(FRAME, &facts)
    }

    fn hear(wifi: &mut Wifi, message: &[u8]) -> Vec<Vec<u8>> {
        wifi.message[..message.len()].copy_from_slice(message);
        wifi.hear(message.len(), Instant::now());
        wifi.air.waiting.drain(..).collect()
    }

    #[test]
    fn every_frame_is_confirmed() {
        let mut wifi = Wifi::new(Box::new(Vec::new));
        for (frequency, flags) in [(FREQUENCY + 5, 3), (FREQUENCY, 7)] {
            let messages = hear(&mut wifi, &joining(frequency));
            let facts: [(u16, &[u8]); 5] = [
                (fact::SENDER, &PHONE),
                (fact::FLAGS, &[flags, 0, 0, 0]),
                (fact::SIGNAL, &SIGNAL.to_le_bytes()),
                (fact::ATTEMPTS, &[7, 1, 0xFF, 0, 0xFF, 0, 0xFF, 0]),
                (fact::COOKIE, b"a cookie"),
            ];
            assert_eq!(messages[0], message(SENT, &facts));
            // Only an access point that hears the phone answers.
            assert_eq!(messages.len(), if frequency == FREQUENCY { 2 } else { 1 });
            if let Some(answer) = messages.get(1) {
                let frame = Sent::parse(answer).unwrap().frame;
                assert_eq!((answer[frame.start], &answer[frame.start + 4..][..6]), (0x10, &PHONE[..]), "welcome");
            }
        }
    }

    #[test]
    fn half_a_message_does_no_harm() {
        let whole = joining(FREQUENCY);
        for size in 0..whole.len() {
            let mut wifi = Wifi::new(Box::new(Vec::new));
            hear(&mut wifi, &whole[..size]);
            assert_eq!(wifi.air.point.carry([8, 0]), None, "{size} bytes are not enough to join");
        }
    }

    #[test]
    fn packets_go_to_the_radio_that_has_joined() {
        const OTHER: Mac = [2, 0x15, 0xB2, 0, 1, 0];
        const SEARCH: u8 = 0x40;
        const LEAVE: u8 = 0xA0;
        let mut wifi = Wifi::new(Box::new(Vec::new));
        for (radio, kind, joined) in [(OTHER, SEARCH, OTHER), (PHONE, 0, PHONE), (OTHER, SEARCH, PHONE), (PHONE, LEAVE, PHONE), (OTHER, SEARCH, OTHER)] {
            hear(&mut wifi, &sending(radio, kind, FREQUENCY));
            assert_eq!(wifi.air.radio, Some(joined));
        }
    }

    #[test]
    fn a_phone_that_sends_all_the_time_still_hears_the_beacon() {
        const PACKET: u8 = 0x08;
        let mut wifi = Wifi::new(Box::new(Vec::new));
        hear(&mut wifi, &joining(FREQUENCY));
        let ((from, mut phone), (to, mut air)) = (queue(false), queue(false));
        phone.offer(&[&sending(PHONE, PACKET, FREQUENCY)], &[]);
        for _ in 0..2 {
            air.offer(&[], &[2000]);
        }
        let beacon = wifi.air.point.beacon();
        let whole = frame_head(PHONE, beacon.len()).len() + beacon.len();
        wifi.air.last_beat -= BEAT;
        wifi.work(&mut [from, to]);
        assert_eq!(air.finished(), Some(whole as u32));
        assert!(air.finished().is_some(), "and its packet is confirmed");
    }

    #[test]
    fn a_packet_too_long_for_the_radio_goes_in_pieces() {
        let mut wifi = Wifi::new(Box::new(Vec::new));
        let (mut queue, mut driver) = queue(false);
        hear(&mut wifi, &joining(FREQUENCY));
        let packet = |size| {
            let heads = packet::heads(PHONE, ROUTER_MAC, [10, 0, 2, 2].into(), [10, 0, 2, 15].into(), 17, size);
            [heads, vec![5; size]].concat()
        };
        let mut card = ToPhone { queue: &mut queue, air: &mut wifi.air };
        // A buffer without room is given back, and does not count.
        driver.offer(&[], &[0]);
        for _ in 0..2 {
            driver.offer(&[], &[2000]);
        }
        assert!(!card.send(&packet(3000), [b"", b""], None), "three pieces, two buffers");
        assert_eq!(driver.finished(), Some(0));
        driver.offer(&[], &[2000]);
        assert!(card.send(&packet(3000), [b"", b""], None));
        let sizes: Vec<_> = std::iter::from_fn(|| driver.finished()).collect();
        assert_eq!(sizes.len(), 3);
        assert!(sizes.iter().all(|size| (*size as usize) < packet::MTU + 100), "{sizes:?}");
        // More pieces than the queue has buffers.
        assert!(card.send(&packet(65515), [b"", b""], None), "lost");
        assert_eq!((driver.finished(), card.air.spare.len()), (None, 0));
    }

    #[test]
    fn the_phone_stays_joined_after_the_machine_was_saved() {
        let (mut before, mut after) = (Wifi::new(Box::new(Vec::new)), Wifi::new(Box::new(Vec::new)));
        hear(&mut before, &joining(FREQUENCY));
        before.air.waiting.push_back(vec![1, 2, 3]);
        crate::record::test::pass(&mut before, &mut after);
        assert_eq!((after.air.radio, after.air.waiting), (Some(PHONE), [vec![1, 2, 3]].into()));
        assert!(after.air.point.carry([8, 0]).is_some());
    }

    #[test]
    fn a_packet_goes_through_the_air() {
        let mut wifi = Wifi::new(Box::new(Vec::new));
        let (mut queue, mut driver) = queue(false);
        let heads = [&PHONE[..], &ROUTER_MAC, &[8, 0], b"heads"].concat();
        assert!(ToPhone { queue: &mut queue, air: &mut wifi.air }.send(&heads, [b"lost", b""], None), "nobody there");
        hear(&mut wifi, &joining(FREQUENCY));
        assert!(!ToPhone { queue: &mut queue, air: &mut wifi.air }.send(&heads, [b"123", b"45"], None), "no buffer");
        driver.offer(&[], &[200]);
        assert!(ToPhone { queue: &mut queue, air: &mut wifi.air }.send(&heads, [b"123", b"45"], None));
        let size = driver.finished().unwrap();
        let message = driver.piece(0, size as usize);
        assert_eq!(message[..4], size.to_le_bytes());
        let frame = &message[Sent::parse(&message).unwrap().frame];
        assert_eq!(&frame[wifi::HEAD..], b"\xAA\xAA\x03\0\0\0\x08\0heads12345");
    }
}
