//! The access point of the phone's Wi-Fi: as much of IEEE 802.11 as it takes to be found, to be joined without a
//! password, and to carry packets.

use std::time::{Duration, Instant};

use super::ROUTER_MAC;
use super::packet::{ETHERNET, Mac};
use crate::record::{Kept, Record};

/// The network that Google's Android images join by themselves.
const NAME: &[u8] = b"AndroidWifi";
const CHANNEL: u8 = 1;
/// The channel's place in the air, in megahertz.
pub const FREQUENCY: u32 = 2407 + 5 * CHANNEL as u32;

/// How often the access point says that it is there, in the standard's units of 1024 microseconds. Real ones do it
/// ten times as often, but that would keep the PC busy for nothing.
const RHYTHM: u16 = 1000;
pub const BEAT: Duration = Duration::from_micros(1024 * RHYTHM as u64);

/// What every frame begins with: its kind, flags, how long it takes, three addresses, and a number.
pub const HEAD: usize = 24;
/// What comes between that and a packet, before the kind of packet.
const SNAP: [u8; 6] = [0xAA, 0xAA, 3, 0, 0, 0];

/// The kinds of frame. The standard's names are in brackets.
mod kind {
    /// "May I join?" (association request, reassociation request)
    pub const JOIN: u8 = 0x00;
    pub const JOIN_AGAIN: u8 = 0x20;
    /// The answers are one kind higher.
    pub const ANSWER: u8 = 0x10;
    /// "Who is there?" (probe request)
    pub const SEARCH: u8 = 0x40;
    /// (probe response)
    pub const FOUND: u8 = 0x50;
    pub const BEACON: u8 = 0x80;
    /// (disassociation)
    pub const LEAVE: u8 = 0xA0;
    /// "It is me." (authentication)
    pub const PROVE: u8 = 0xB0;
    /// (deauthentication)
    pub const GOODBYE: u8 = 0xC0;
    /// With a packet in it. The other kind has two more bytes in its head.
    pub const PACKET: u8 = 0x08;
    pub const PACKET_WITH_PRIORITY: u8 = 0x88;
    /// These bits are the same in every kind that is only for those who have joined.
    pub const FAMILY: u8 = 0x0C;
}

const TO_ACCESS_POINT: u8 = 1;
const FROM_ACCESS_POINT: u8 = 2;
/// More pieces to come, or encrypted. We never ask for either.
const NOT_FOR_US: u8 = 0x44;

pub struct AccessPoint {
    /// Who has joined.
    phone: Option<Mac>,
    number: u16,
    /// What its clock showed at a moment, in microseconds.
    clock: (u64, Instant),
}

impl Default for AccessPoint {
    fn default() -> Self {
        Self { phone: None, number: 0, clock: (0, Instant::now()) }
    }
}

impl Kept for AccessPoint {
    fn keep(&mut self, record: &mut Record) {
        self.clock = (self.time(), Instant::now());
        record.keep([&mut self.phone, &mut self.number, &mut self.clock.0]);
    }
}

fn address(frame: &[u8], at: usize) -> Mac {
    [frame[at], frame[at + 1], frame[at + 2], frame[at + 3], frame[at + 4], frame[at + 5]]
}

/// Whether a frame is for the access point and nobody else, who then confirms that it got it.
pub fn is_for_us(frame: &[u8]) -> bool {
    frame.get(4..10) == Some(&ROUTER_MAC)
}

impl AccessPoint {
    /// Who has joined.
    pub fn phone(&self) -> Option<Mac> {
        self.phone
    }

    fn time(&self) -> u64 {
        self.clock.0 + self.clock.1.elapsed().as_micros() as u64
    }

    /// Takes a frame that the phone sent. What there is to say to it goes to `answers`. Returns the packet for the
    /// network that was in it, which then has the head it would have on a cable.
    pub fn hear<'a>(&mut self, frame: &'a mut [u8], answers: &mut Vec<Vec<u8>>) -> Option<&'a [u8]> {
        if frame.len() < HEAD {
            return None;
        }
        let from = address(frame, 10);
        let body = &frame[HEAD..];
        match frame[0] {
            // The name comes first. Without one, everybody is meant.
            kind::SEARCH => {
                let name = if let [0, size, rest @ ..] = body { rest.get(..usize::from(*size)) } else { None };
                if name.is_some_and(|name| name.is_empty() || name == NAME) {
                    answers.push(self.describe(kind::FOUND, from));
                }
            }
            _ if !is_for_us(frame) => {}
            kind::PROVE if body.starts_with(&[0, 0, 1, 0]) => {
                const SECOND_STEP_AND_WELCOME: [u8; 6] = [0, 0, 2, 0, 0, 0];
                answers.push([&self.head(kind::PROVE, 0, from)[..], &SECOND_STEP_AND_WELCOME].concat());
            }
            asked @ (kind::JOIN | kind::JOIN_AGAIN) => {
                self.phone = Some(from);
                let head = self.head(asked + kind::ANSWER, 0, from);
                const WELCOME_AS_THE_FIRST: [u8; 4] = [0, 0, 1, 0xC0];
                answers.push([&head[..], &ABILITIES, &WELCOME_AS_THE_FIRST, &RATES, &MORE_RATES].concat());
            }
            kind::LEAVE | kind::GOODBYE if self.phone == Some(from) => self.phone = None,
            // It believes that it has joined. It would never hear a packet from us, so it has to join again.
            other if other & kind::FAMILY == kind::PACKET && self.phone != Some(from) => {
                const YOU_HAVE_NOT_JOINED: [u8; 2] = [7, 0];
                answers.push([&self.head(kind::GOODBYE, 0, from)[..], &YOU_HAVE_NOT_JOINED].concat());
            }
            carries @ (kind::PACKET | kind::PACKET_WITH_PRIORITY)
                if frame[1] & (TO_ACCESS_POINT | FROM_ACCESS_POINT | NOT_FOR_US) == TO_ACCESS_POINT =>
            {
                let start = HEAD + if carries == kind::PACKET { 0 } else { 2 };
                if frame.get(start..start + SNAP.len()) != Some(&SNAP) || frame.len() < start + SNAP.len() + 2 {
                    return None;
                }
                // The shorter head goes over the end of this one. The kind of packet is already in its place.
                let start = start + SNAP.len() + 2 - ETHERNET;
                let to = address(frame, 16);
                frame[start..start + 6].copy_from_slice(&to);
                frame[start + 6..start + 12].copy_from_slice(&from);
                return Some(&frame[start..]);
            }
            _ => {}
        }
        None
    }

    fn head(&mut self, kind: u8, flags: u8, to: Mac) -> [u8; HEAD] {
        let mut head = [0; HEAD];
        (head[0], head[1]) = (kind, flags);
        head[4..10].copy_from_slice(&to);
        // The access point sends it, and also is where it comes from.
        head[10..16].copy_from_slice(&ROUTER_MAC);
        head[16..22].copy_from_slice(&ROUTER_MAC);
        self.number = (self.number + 1) % (1 << 12);
        head[22..].copy_from_slice(&(self.number << 4).to_le_bytes());
        head
    }

    fn describe(&mut self, kind: u8, to: Mac) -> Vec<u8> {
        let head = self.head(kind, 0, to);
        let name = [&[0, NAME.len() as u8], NAME].concat();
        // Nothing is kept for a phone that sleeps.
        const NOTHING_WAITS: [u8; 6] = [5, 4, 0, 1, 0, 0];
        const NO_OLD_PHONES_HERE: [u8; 3] = [42, 1, 0];
        [
            &head[..],
            &self.time().to_le_bytes(),
            &RHYTHM.to_le_bytes(),
            &ABILITIES,
            &name,
            &RATES,
            &[3, 1, CHANNEL],
            &NOTHING_WAITS,
            &NO_OLD_PHONES_HERE,
            &MORE_RATES,
        ]
        .concat()
    }

    /// Says to everybody that the access point is there.
    pub fn beacon(&mut self) -> Vec<u8> {
        self.describe(kind::BEACON, [0xFF; 6])
    }

    /// What comes before a packet of this kind to the phone, instead of its Ethernet head. Nothing if no phone has
    /// joined.
    pub fn carry(&mut self, kind_of_packet: [u8; 2]) -> Option<[u8; HEAD + 8]> {
        let mut head = [0; HEAD + 8];
        head[..HEAD].copy_from_slice(&self.head(kind::PACKET, FROM_ACCESS_POINT, self.phone?));
        head[HEAD..HEAD + 6].copy_from_slice(&SNAP);
        head[HEAD + 6..].copy_from_slice(&kind_of_packet);
        Some(head)
    }
}

/// An access point, with nothing special about it.
const ABILITIES: [u8; 2] = [0x01, 0x04];
/// The speeds, in steps of 500 kbit/s: up to 54 Mbit/s. The first four, with the top bit, are for everybody.
/// Nothing holds the phone to them.
const RATES: [u8; 10] = [1, 8, 0x82, 0x84, 0x8B, 0x96, 0x0C, 0x12, 0x18, 0x24];
const MORE_RATES: [u8; 6] = [50, 4, 0x30, 0x48, 0x60, 0x6C];

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: Mac = [2, 0x15, 0xB2, 0, 0, 0];

    fn frame(kind: u8, flags: u8, to: Mac, third: Mac, body: &[u8]) -> Vec<u8> {
        [&[kind, flags, 0, 0][..], &to, &PHONE, &third, &[0x10, 0], body].concat()
    }

    fn hear(point: &mut AccessPoint, mut frame: Vec<u8>) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        let mut answers = Vec::new();
        let packet = point.hear(&mut frame, &mut answers).map(<[u8]>::to_vec);
        (answers, packet)
    }

    #[test]
    fn a_phone_finds_us_and_joins() {
        let mut point = AccessPoint::default();
        let everybody = [0xFF; 6];
        for (name, answers) in [(&b"\0\x0BAndroidWifi\x01"[..], 1), (b"\0\0", 1), (b"\0\x04Home", 0), (b"\0\x09", 0), (b"", 0)] {
            assert_eq!(hear(&mut point, frame(kind::SEARCH, 0, everybody, everybody, name)).0.len(), answers, "{name:?}");
        }
        let (found, _) = hear(&mut point, frame(kind::SEARCH, 0, everybody, everybody, b"\0\0"));
        assert_eq!((found[0][0], &found[0][4..10]), (kind::FOUND, &PHONE[..]));
        assert_eq!(&found[0][36..49], b"\0\x0BAndroidWifi");
        assert_eq!(point.carry([8, 0]), None, "nobody there yet");

        let (proved, _) = hear(&mut point, frame(kind::PROVE, 0, ROUTER_MAC, ROUTER_MAC, &[0, 0, 1, 0, 0, 0]));
        assert_eq!(proved[0][HEAD..], [0, 0, 2, 0, 0, 0]);
        let (joined, _) = hear(&mut point, frame(kind::JOIN, 0, ROUTER_MAC, ROUTER_MAC, &[]));
        assert_eq!((joined[0][0], &joined[0][HEAD + 2..HEAD + 4]), (0x10, &[0, 0][..]));
        assert_eq!(hear(&mut point, frame(kind::JOIN, 0, [2; 6], [2; 6], &[])).0.len(), 0, "another access point's");

        let head = point.carry([8, 0]).unwrap();
        assert_eq!((head[0], head[1], &head[4..10]), (kind::PACKET, FROM_ACCESS_POINT, &PHONE[..]));
        assert_eq!(head[HEAD..], [0xAA, 0xAA, 3, 0, 0, 0, 8, 0]);
        hear(&mut point, frame(kind::GOODBYE, 0, ROUTER_MAC, ROUTER_MAC, &[3, 0]));
        assert_eq!(point.carry([8, 0]), None);
    }

    #[test]
    fn packets_get_the_head_of_a_cable() {
        let mut point = AccessPoint::default();
        let body = [&SNAP[..], &[8, 6], b"who?"].concat();
        let with_priority = [&[0, 0][..], &body].concat();
        let expected = [&[9; 6][..], &PHONE, &[8, 6], b"who?"].concat();
        // One that has not joined, or was forgotten, is told so.
        for kind in [kind::PACKET, kind::PACKET_WITH_PRIORITY, 0x48] {
            let (answers, packet) = hear(&mut point, frame(kind, TO_ACCESS_POINT, ROUTER_MAC, [9; 6], &with_priority));
            assert_eq!((answers[0][0], &answers[0][4..10], &answers[0][HEAD..]), (kind::GOODBYE, &PHONE[..], &[7, 0][..]));
            assert_eq!((answers.len(), packet), (1, None));
        }
        hear(&mut point, frame(kind::JOIN, 0, ROUTER_MAC, ROUTER_MAC, &[]));
        for (kind, body) in [(kind::PACKET, &body), (kind::PACKET_WITH_PRIORITY, &with_priority)] {
            let (answers, packet) = hear(&mut point, frame(kind, TO_ACCESS_POINT, ROUTER_MAC, [9; 6], body));
            assert_eq!((answers.len(), packet.as_ref()), (0, Some(&expected)));
        }
        for (kind, flags, size) in [(kind::PACKET, 0, 12), (kind::PACKET, 0x41, 12), (kind::PACKET, 5, 12), (0x48, 1, 0), (kind::PACKET, 1, 7)] {
            assert_eq!(hear(&mut point, frame(kind, flags, ROUTER_MAC, [9; 6], &body[..size])).1, None, "{kind:#x} {flags:#x}");
        }
    }
}
