//! The network card (section 5.1 of the standard). Behind it is our own [router](crate::net).
//!
//! Large TCP segments go through it whole in both directions, up to 64 KB, and without checksums: they
//! never leave memory, so there is nothing to cut them for and nothing to check.

use std::sync::Arc;
use std::time::Instant;

use crate::net::packet::{ETHERNET, IP, Mac};
use crate::net::{self, Card, NameServer, Router};
use crate::record::{Kept, Record};
use crate::virtio::queue::{Chain, Queue};
use crate::virtio::{Bell, Device, Kind, Settings};

const TAKES_UNFINISHED_SUMS: u64 = 1 << 0;
const GUEST_TAKES_UNFINISHED_SUMS: u64 = 1 << 1;
const HAS_MAC: u64 = 1 << 5;
const GUEST_TAKES_LARGE_TCP: u64 = 1 << 7;
const TAKES_LARGE_TCP: u64 = 1 << 11;
const PACKETS_OVER_SEVERAL_BUFFERS: u64 = 1 << 15;
const HAS_STATUS: u64 = 1 << 16;

const TO_GUEST: usize = 0;
const FROM_GUEST: usize = 1;

/// What comes before every packet: flags, kind of large packet, size of its heads, size of its pieces,
/// where to begin the sum, where to put it, and over how many buffers the packet goes.
const HEAD: usize = 12;

/// The card's address, the one that emulators have always had.
const MAC: Mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

pub struct NetworkCard {
    find_names: Option<NameServer>,
    router: Option<Router>,
    /// Buffers the guest gave us that were too few for the packet at hand.
    spare: Vec<Chain>,
    packet: Vec<u8>,
}

impl NetworkCard {
    pub fn new(find_names: NameServer) -> Self {
        Self { find_names: Some(find_names), router: None, spare: Vec::new(), packet: vec![0; HEAD + (1 << 16) + 64] }
    }
}

struct ToGuest<'a> {
    queue: &'a mut Queue,
    spare: &'a mut Vec<Chain>,
}

impl Card for ToGuest<'_> {
    fn send(&mut self, heads: &[u8], data: [&[u8]; 2], cut: Option<u16>) -> bool {
        let size = HEAD + heads.len() + data[0].len() + data[1].len();
        let mut room: usize = self.spare.iter().map(Chain::writable).sum();
        while room < size {
            // With as many buffers as the queue is long there will be no more: the packet is lost.
            if self.spare.len() >= usize::from(self.queue.size()) {
                return true;
            }
            let Some(chain) = self.queue.pop() else { return false };
            if chain.writable() == 0 {
                self.queue.push(chain);
                continue;
            }
            room += chain.writable();
            self.spare.push(chain);
        }
        let mut head = [0; HEAD];
        if let Some(cut) = cut {
            const SUM_IS_UNFINISHED: u8 = 1;
            const LARGE_TCP: u8 = 1;
            head[0] = SUM_IS_UNFINISHED;
            let start = ETHERNET + IP;
            head[6..8].copy_from_slice(&(start as u16).to_le_bytes());
            const SUM_IN_TCP: u16 = 16;
            head[8..10].copy_from_slice(&SUM_IN_TCP.to_le_bytes());
            if data[0].len() + data[1].len() > usize::from(cut) {
                head[1] = LARGE_TCP;
                head[2..4].copy_from_slice(&(heads.len() as u16).to_le_bytes());
                head[4..6].copy_from_slice(&cut.to_le_bytes());
            }
        }
        // As many buffers as it takes, and the rest for the next packet.
        let mut left = size;
        let count = 1 + self.spare.iter().take_while(|chain| {
            left = left.saturating_sub(chain.writable());
            left > 0
        }).count();
        head[10..].copy_from_slice(&(count as u16).to_le_bytes());
        let mut used: Vec<Chain> = self.spare.drain(..count).collect();
        let mut into = 0;
        for mut part in [&head[..], heads, data[0], data[1]] {
            while !part.is_empty() {
                // It fails if the guest gave us memory that does not exist; the packet is lost then.
                let Ok(written) = used[into].write(part) else { break };
                part = &part[written..];
                if !part.is_empty() {
                    into += 1;
                }
            }
        }
        self.queue.push_all(used);
        true
    }
}

impl Kept for NetworkCard {
    fn keep(&mut self, record: &mut Record) {
        net::keep(&mut self.router, record);
    }
}

impl Device for NetworkCard {
    fn kind(&self) -> Kind {
        Kind::Network
    }

    fn features(&self) -> u64 {
        TAKES_UNFINISHED_SUMS
            | GUEST_TAKES_UNFINISHED_SUMS
            | HAS_MAC
            | GUEST_TAKES_LARGE_TCP
            | TAKES_LARGE_TCP
            | PACKETS_OVER_SEVERAL_BUFFERS
            | HAS_STATUS
    }

    fn queues(&self) -> Vec<u16> {
        vec![1024, 1024]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        const CABLE_IS_IN: u16 = 1;
        Arc::new([&MAC[..], &CABLE_IS_IN.to_le_bytes()].concat())
    }

    fn attach(&mut self, bell: Arc<dyn Bell>) {
        // Without its thread there is no network, but there is still a machine.
        self.router = self.find_names.take().and_then(|find_names| Router::new(MAC, find_names, bell, None).ok());
    }

    fn start(&mut self, _: u64) {
        self.spare.clear();
        if let Some(router) = &mut self.router {
            router.reset();
        }
    }

    fn work(&mut self, queues: &mut [Queue]) {
        let now = Instant::now();
        while let Some(mut chain) = queues[FROM_GUEST].pop() {
            if let Ok(size @ HEAD..) = chain.read(&mut self.packet)
                && let Some(router) = &mut self.router
            {
                router.receive(&self.packet[HEAD..size], now);
            }
            queues[FROM_GUEST].push(chain);
        }
        queues[FROM_GUEST].signal();
        if let Some(router) = &mut self.router {
            router.work(&mut ToGuest { queue: &mut queues[TO_GUEST], spare: &mut self.spare }, now);
        }
        queues[TO_GUEST].signal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::queue::tests::queue;

    #[test]
    fn buffers_that_are_too_small_are_not_piled_up() {
        let (mut queue, mut driver) = queue(false);
        let mut spare = Vec::new();
        let mut card = ToGuest { queue: &mut queue, spare: &mut spare };
        driver.offer(&[], &[0]);
        assert!(!card.send(b"heads", [b"", b""], None));
        assert_eq!((driver.finished(), card.spare.len()), (Some(0), 0), "one without room goes back");
        for _ in 0..8 {
            driver.offer(&[], &[1]);
        }
        assert!(card.send(&[0; 100], [b"", b""], None), "it will never fit, so it is lost");
        assert_eq!((driver.finished(), card.spare.len()), (None, 8));
    }

    #[test]
    fn a_packet_goes_over_as_many_buffers_as_it_takes() {
        let (mut queue, mut driver) = queue(false);
        let mut spare = Vec::new();
        let mut card = ToGuest { queue: &mut queue, spare: &mut spare };
        driver.offer(&[], &[20]);
        assert!(!card.send(b"heads", [b"123456", b"789"], Some(4)), "one buffer is too small");
        assert_eq!(driver.finished(), None);
        // The buffers of this driver share their memory, so what counts here are the sizes.
        driver.offer(&[], &[20]);
        assert!(card.send(b"heads", [b"123456", b"789"], Some(4)));
        assert_eq!((driver.finished(), driver.finished(), driver.finished()), (Some(20), Some(6), None));
        driver.offer(&[], &[100]);
        assert!(card.send(b"heads", [b"123", b""], Some(4)));
        assert_eq!(driver.finished(), Some(20));
        let head = driver.piece(0, 20);
        assert_eq!(head[..12], [1, 0, 0, 0, 0, 0, 34, 0, 16, 0, 1, 0], "small enough to go uncut");
        assert_eq!(&head[12..], b"heads123");
    }
}
