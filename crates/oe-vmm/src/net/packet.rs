//! The packets that the network translator reads and writes: Ethernet, ARP, IPv4, UDP, TCP, ICMP.

use std::net::Ipv4Addr;

pub const ETHERNET: usize = 14;
pub const IP: usize = 20;
pub const TCP: usize = 20;
pub const UDP: usize = 8;

pub const IS_IP: u16 = 0x0800;
pub const IS_ARP: u16 = 0x0806;

pub const ICMP_PROTOCOL: u8 = 1;
pub const TCP_PROTOCOL: u8 = 6;
pub const UDP_PROTOCOL: u8 = 17;

pub type Mac = [u8; 6];

pub fn number16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub fn number32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub fn address(bytes: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::from(number32(bytes, at))
}

/// The sum that the internet's checksums are made of, not yet inverted.
pub fn sum(bytes: &[u8], start: u32) -> u32 {
    let mut pairs = bytes.chunks_exact(2);
    let mut sum = pairs.by_ref().fold(start, |sum, pair| sum + u32::from(u16::from_be_bytes([pair[0], pair[1]])));
    if let [last] = pairs.remainder() {
        sum += u32::from(*last) << 8;
    }
    while sum > 0xFFFF {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum
}

pub fn checksum(bytes: &[u8]) -> u16 {
    !sum(bytes, 0) as u16
}

/// An IPv4 packet, taken apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ip<'a> {
    pub from: Ipv4Addr,
    pub to: Ipv4Addr,
    pub protocol: u8,
    pub content: &'a [u8],
}

impl<'a> Ip<'a> {
    /// Reads what follows the Ethernet head. Pieces of a packet that was split up are not understood.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let first = *bytes.first()?;
        let head = usize::from(first & 0xF) * 4;
        if first >> 4 != 4 || head < IP || bytes.len() < head {
            return None;
        }
        const MORE_OR_LATER_PIECE: u16 = 0x3FFF;
        let size = usize::from(number16(bytes, 2));
        if number16(bytes, 6) & MORE_OR_LATER_PIECE != 0 || size < head {
            return None;
        }
        Some(Self { from: address(bytes, 12), to: address(bytes, 16), protocol: bytes[9], content: bytes.get(head..size)? })
    }
}

/// The heads of an IPv4 packet to the guest, down to where `protocol` begins. `size` counts from there.
pub fn heads(to_mac: Mac, from_mac: Mac, from: Ipv4Addr, to: Ipv4Addr, protocol: u8, size: usize) -> Vec<u8> {
    let mut heads = Vec::with_capacity(ETHERNET + IP + TCP + 12);
    heads.extend_from_slice(&to_mac);
    heads.extend_from_slice(&from_mac);
    heads.extend_from_slice(&IS_IP.to_be_bytes());
    heads.extend_from_slice(&[0x45, 0]);
    // A larger packet than fits this number exists only as one that the guest's network card splits up;
    // see `virtio::net`.
    heads.extend_from_slice(&((IP + size).min(0xFFFF) as u16).to_be_bytes());
    const DO_NOT_SPLIT: u8 = 0x40;
    heads.extend_from_slice(&[0, 0, DO_NOT_SPLIT, 0, 64, protocol, 0, 0]);
    heads.extend_from_slice(&from.octets());
    heads.extend_from_slice(&to.octets());
    let check = checksum(&heads[ETHERNET..]);
    heads[ETHERNET + 10..][..2].copy_from_slice(&check.to_be_bytes());
    heads
}

/// The sum over the addresses that TCP's checksum begins with.
pub fn pseudo_sum(from: Ipv4Addr, to: Ipv4Addr, protocol: u8, size: usize) -> u16 {
    let head = [&from.octets()[..], &to.octets(), &[0, protocol], &(size as u16).to_be_bytes()].concat();
    sum(&head, 0) as u16
}

// The flags of a TCP segment.
pub const FIN: u8 = 1;
pub const SYN: u8 = 2;
pub const RST: u8 = 4;
pub const PSH: u8 = 8;
pub const ACK: u8 = 16;

/// A TCP segment, taken apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Segment<'a> {
    pub from: u16,
    pub to: u16,
    pub sequence: u32,
    pub acknowledged: u32,
    pub flags: u8,
    pub window: u16,
    /// The largest segment the sender takes, and how many bits to shift its windows by. Only at the start
    /// of a connection.
    pub largest: Option<u16>,
    pub scale: Option<u8>,
    pub data: &'a [u8],
}

impl<'a> Segment<'a> {
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < TCP {
            return None;
        }
        let head = usize::from(bytes[12] >> 4) * 4;
        let (mut options, data) = (bytes.get(TCP..head)?, &bytes[head..]);
        let mut segment = Self {
            from: number16(bytes, 0),
            to: number16(bytes, 2),
            sequence: number32(bytes, 4),
            acknowledged: number32(bytes, 8),
            flags: bytes[13],
            window: number16(bytes, 14),
            largest: None,
            scale: None,
            data,
        };
        while let [kind, rest @ ..] = options {
            options = match (kind, rest) {
                (0, _) => break,
                (1, _) => rest,
                (_, [size, ..]) if *size >= 2 => {
                    let Some(option) = options.get(2..usize::from(*size)) else { break };
                    match (kind, option) {
                        (2, [high, low]) => segment.largest = Some(u16::from_be_bytes([*high, *low])),
                        (3, [scale]) => segment.scale = Some((*scale).min(14)),
                        _ => {}
                    }
                    &options[usize::from(*size)..]
                }
                _ => break,
            };
        }
        Some(segment)
    }

    /// The head for this segment, without its data. The checksum is left to [`pseudo_sum`] and to the
    /// guest's network card.
    pub fn head(&self) -> Vec<u8> {
        let mut options = Vec::new();
        if let Some(largest) = self.largest {
            options.extend_from_slice(&[2, 4]);
            options.extend_from_slice(&largest.to_be_bytes());
        }
        if let Some(scale) = self.scale {
            options.extend_from_slice(&[1, 3, 3, scale]);
        }
        let mut head = Vec::with_capacity(TCP + options.len());
        head.extend_from_slice(&self.from.to_be_bytes());
        head.extend_from_slice(&self.to.to_be_bytes());
        head.extend_from_slice(&self.sequence.to_be_bytes());
        head.extend_from_slice(&self.acknowledged.to_be_bytes());
        head.extend_from_slice(&[(((TCP + options.len()) / 4) as u8) << 4, self.flags]);
        head.extend_from_slice(&self.window.to_be_bytes());
        head.extend_from_slice(&[0, 0, 0, 0]);
        head.extend_from_slice(&options);
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_survive_the_way_there_and_back() {
        let segment = Segment {
            from: 80,
            to: 40000,
            sequence: 0xFFFF_FFF0,
            acknowledged: 7,
            flags: SYN | ACK,
            window: 512,
            largest: Some(1460),
            scale: Some(7),
            data: b"abc",
        };
        let bytes = [segment.head(), b"abc".to_vec()].concat();
        assert_eq!(Segment::parse(&bytes), Some(segment));
        assert_eq!(Segment::parse(&bytes[..19]), None);
        // An option that claims to be longer than there is room for.
        let mut broken = bytes;
        broken[21] = 200;
        assert_eq!(Segment::parse(&broken).unwrap().largest, None);
    }

    #[test]
    fn packets_have_the_checksum_of_the_standard() {
        let (from, to) = (Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::new(10, 0, 2, 15));
        let mut packet = heads([1; 6], [2; 6], from, to, UDP_PROTOCOL, 4);
        assert_eq!(checksum(&packet[ETHERNET..]), 0, "a sum over a right head is zero");
        packet.extend_from_slice(b"data and then some");
        let ip = Ip::parse(&packet[ETHERNET..]).unwrap();
        assert_eq!(ip, Ip { from, to, protocol: UDP_PROTOCOL, content: b"data" });
        assert_eq!(Ip::parse(&packet[ETHERNET..][..22]), None, "cut short");
        packet[ETHERNET + 6] = 0x20;
        assert_eq!(Ip::parse(&packet[ETHERNET..]), None, "the first piece of several");
        // The example of RFC 1071.
        assert_eq!(sum(&[0x00, 0x01, 0xF2, 0x03, 0xF4, 0xF5, 0xF6, 0xF7], 0), 0xDDF2);
        assert_eq!(sum(&[1, 2, 3], 0), 0x0402);
    }
}
