//! The packets that the network translator reads and writes: Ethernet, ARP, IPv4, UDP, TCP, ICMP.

use std::net::Ipv4Addr;

pub const ETHERNET: usize = 14;
pub const IP: usize = 20;
pub const TCP: usize = 20;
pub const UDP: usize = 8;

/// The longest IPv4 packet that goes over the radio, and how much of a longer one each of its pieces takes. The
/// standard counts where a piece belongs in units of 8 bytes.
pub const MTU: usize = 1500;
pub const FRAGMENT: usize = (MTU - IP) / 8 * 8;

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

/// Cuts a large TCP segment into pieces with at most `most` bytes of data, and finishes their checksums: what a good
/// network card does itself. `each` gets the heads and the data of every piece.
pub fn cut(heads: &[u8], data: [&[u8]; 2], most: usize, mut each: impl FnMut(&[u8], [&[u8]; 2])) {
    const INSIDE: usize = ETHERNET + IP;
    let mut heads = heads.to_vec();
    let (sequence, flags) = (number32(&heads, INSIDE + 4), heads[INSIDE + 13]);
    let (from, to) = (address(&heads, ETHERNET + 12), address(&heads, ETHERNET + 16));
    let (split, whole) = (data[0].len(), data[0].len() + data[1].len());
    let mut start = 0;
    loop {
        let end = whole.min(start + most);
        let piece = [
            &data[0][start.min(split)..end.min(split)],
            &data[1][start.saturating_sub(split)..end.saturating_sub(split)],
        ];
        let size = heads.len() - INSIDE + end - start;
        heads[ETHERNET + 2..][..2].copy_from_slice(&((IP + size) as u16).to_be_bytes());
        heads[ETHERNET + 10..][..2].fill(0);
        let check = checksum(&heads[ETHERNET..INSIDE]);
        heads[ETHERNET + 10..][..2].copy_from_slice(&check.to_be_bytes());

        heads[INSIDE + 4..][..4].copy_from_slice(&sequence.wrapping_add(start as u32).to_be_bytes());
        // These two say that something ends, which only the last piece does.
        heads[INSIDE + 13] = if end < whole { flags & !(FIN | PSH) } else { flags };
        heads[INSIDE + 16..][..2].fill(0);
        let mut check = sum(&heads[INSIDE..], pseudo_sum(from, to, TCP_PROTOCOL, size).into());
        check = sum(piece[0], check);
        // The sum is over pairs of bytes. After an odd count, the rest have their places in the pairs swapped.
        let rest = sum(piece[1], 0) as u16;
        check += u32::from(if piece[0].len() % 2 == 1 { rest.swap_bytes() } else { rest });
        heads[INSIDE + 16..][..2].copy_from_slice(&(!sum(&[], check) as u16).to_be_bytes());
        each(&heads, piece);
        start = end;
        if start >= whole {
            return;
        }
    }
}

/// Splits an IPv4 packet that is longer than [`MTU`] into pieces, as a router does. The guest puts together what
/// has the same `identification`, so every packet needs another. `each` gets the heads and the data of every
/// piece.
pub fn fragment(packet: &[u8], identification: u16, mut each: impl FnMut(&[u8], [&[u8]; 2])) {
    const INSIDE: usize = ETHERNET + IP;
    const MORE_PIECES: u16 = 0x2000;
    let mut heads = packet[..INSIDE].to_vec();
    let pieces = packet[INSIDE..].chunks(FRAGMENT);
    let count = pieces.len();
    for (index, piece) in pieces.enumerate() {
        let place = (index * FRAGMENT / 8) as u16 | if index + 1 < count { MORE_PIECES } else { 0 };
        heads[ETHERNET + 2..][..2].copy_from_slice(&((IP + piece.len()) as u16).to_be_bytes());
        heads[ETHERNET + 4..][..2].copy_from_slice(&identification.to_be_bytes());
        heads[ETHERNET + 6..][..2].copy_from_slice(&place.to_be_bytes());
        heads[ETHERNET + 10..][..2].fill(0);
        let check = checksum(&heads[ETHERNET..]);
        heads[ETHERNET + 10..][..2].copy_from_slice(&check.to_be_bytes());
        each(&heads, [piece, &[]]);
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
    fn a_large_segment_is_cut_into_whole_ones() {
        let (from, to) = (Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::new(10, 0, 2, 15));
        let segment = Segment { from: 80, to: 4000, sequence: u32::MAX - 1, flags: ACK | PSH | FIN, window: 9, ..Segment::default() };
        let heads = [heads([1; 6], [2; 6], from, to, TCP_PROTOCOL, TCP + 10), segment.head()].concat();
        let pieces = |data: [&[u8]; 2], most| {
            let mut pieces = Vec::new();
            cut(&heads, data, most, |heads, data| pieces.push([heads, data[0], data[1]].concat()));
            for piece in &pieces {
                let ip = Ip::parse(&piece[ETHERNET..]).unwrap();
                assert_eq!(checksum(&piece[ETHERNET..ETHERNET + IP]), 0);
                let start = pseudo_sum(ip.from, ip.to, TCP_PROTOCOL, ip.content.len());
                assert_eq!(sum(ip.content, start.into()), 0xFFFF, "a right sum");
            }
            let parts = |piece: &Vec<u8>| {
                let segment = Segment::parse(&piece[ETHERNET + IP..]).unwrap();
                (segment.sequence, segment.flags, segment.data.to_vec())
            };
            pieces.iter().map(parts).collect::<Vec<_>>()
        };
        let (middle, last) = (ACK, ACK | PSH | FIN);
        let expected = [(u32::MAX - 1, middle, b"abcd".to_vec()), (2, middle, b"efgh".to_vec()), (6, last, b"ij".to_vec())];
        for split in 0..=10 {
            let (first, second) = b"abcdefghij".split_at(split);
            assert_eq!(pieces([first, second], 4), expected);
        }
        assert_eq!(pieces([b"", b""], 4), [(u32::MAX - 1, last, vec![])]);
    }

    #[test]
    fn a_long_packet_is_split_and_can_be_put_together_again() {
        let (from, to) = (Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::new(10, 0, 2, 15));
        let content: Vec<u8> = (0..65515u32).map(|at| (at % 251) as u8).collect();
        for size in [1481, 2960, 65515] {
            let packet = [heads([1; 6], [2; 6], from, to, UDP_PROTOCOL, size), content[..size].to_vec()].concat();
            let (mut together, mut more, mut count) = (Vec::new(), true, 0);
            fragment(&packet, 77, |heads, data| {
                let ip = &heads[ETHERNET..];
                assert!(more, "nothing comes after the last piece");
                assert_eq!(checksum(ip), 0);
                assert_eq!(usize::from(number16(ip, 2)), IP + data[0].len());
                assert!(IP + data[0].len() <= MTU);
                assert_eq!((number16(ip, 4), ip[9], address(ip, 12), address(ip, 16)), (77, UDP_PROTOCOL, from, to));
                let place = number16(ip, 6);
                assert_eq!(usize::from(place & 0x1FFF) * 8, together.len());
                assert_eq!(place & 0x4000, 0, "it may be split");
                more = place & 0x2000 != 0;
                together.extend_from_slice(data[0]);
                count += 1;
            });
            assert!(!more);
            assert_eq!((count, &together[..]), (size.div_ceil(FRAGMENT), &content[..size]));
        }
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
