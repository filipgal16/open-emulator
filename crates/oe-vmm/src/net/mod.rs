//! The guest's way into the network, without a driver on Windows.
//!
//! The guest sees a small network: itself, a router that is also this PC, and a name server. There is
//! nothing behind it. We take the guest's packets apart and do what they ask for through ordinary
//! connections of this program, so Windows' firewall and VPNs treat Android like any other program.
//!
//! Only IPv4, as the guest is told. What nobody needs is thrown away: broadcasts, and packets in pieces.

pub mod packet;
pub mod tcp;
pub mod wifi;

use std::collections::{HashMap, VecDeque};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mio::net::{TcpStream, UdpSocket};
use mio::{Events, Interest, Poll, Registry, Token, Waker};

use crate::bus::lock;
use crate::record::{Kept, Record};
use crate::virtio::Bell;
use packet::{Ip, Mac, Segment};
use tcp::{Connection, Link, Next};

/// Who is who in the guest's network. These are the addresses every Android emulator uses.
pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const ROUTER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const NAME_SERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
const MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
pub const ROUTER_MAC: Mac = [0x52, 0x55, 10, 0, 2, 2];

/// How long a UDP port of the guest's stays open without traffic, and how many there may be.
const UDP_PATIENCE: Duration = Duration::from_secs(120);
const UDP_MOST: usize = 512;
/// How many TCP connections the guest may have open. Android has a few hundred at its busiest.
const TCP_MOST: usize = 1024;
/// Answers that wait for room in the guest. More are thrown away, as a router does.
const ANSWERS_MOST: usize = 1024;

/// How the packets reach the guest.
pub trait Card {
    /// Sends a packet: its heads, and its data in two pieces. `cut` is the size of the pieces that the
    /// guest's own network stack would have made of a large TCP segment. Only a TCP segment has data, every
    /// other packet is whole in `heads`. Says no when there is no room.
    fn send(&mut self, heads: &[u8], data: [&[u8]; 2], cut: Option<u16>) -> bool;
}

/// Where a TCP connection goes from which port of the guest's.
type Way = (u16, SocketAddrV4);

struct UdpPort {
    socket: UdpSocket,
    token: Token,
    used: Instant,
    /// The guest has asked the name server from this port.
    asks_names: bool,
}

/// A connection of Windows that may still be on its way.
struct Outside {
    stream: TcpStream,
    /// Windows has said something about it. Before that, only this tells whether it is connected: Windows
    /// already knows an address for the other side.
    has_news: bool,
    /// What Windows is to tell about. Nothing if the connection is not watched at all.
    interest: Option<Interest>,
    /// The connection is in the router's list `busy`.
    queued: bool,
}

impl Outside {
    /// Has Windows tell about `wanted` from now on.
    fn watch(&mut self, registry: &Registry, token: Token, wanted: Option<Interest>) {
        if self.interest == wanted {
            return;
        }
        let done = match (self.interest, wanted) {
            // mio knows no empty interest, so a connection with nothing to wait for is taken out.
            (_, None) => registry.deregister(&mut self.stream),
            (None, Some(wanted)) => registry.register(&mut self.stream, token, wanted),
            (Some(_), Some(wanted)) => registry.reregister(&mut self.stream, token, wanted),
        };
        if done.is_ok() {
            self.interest = wanted;
        }
    }
}

impl Read for Outside {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        self.stream.read(buffer)
    }
}

impl Write for Outside {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.stream.write(data)
    }

    fn flush(&mut self) -> Result<()> {
        self.stream.flush()
    }
}

impl tcp::Stream for Outside {
    fn is_connected(&mut self) -> Result<bool> {
        if !self.has_news {
            return Ok(false);
        }
        if let Some(error) = self.stream.take_error()? {
            return Err(error);
        }
        match self.stream.peer_addr() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotConnected => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn shutdown(&mut self, how: Shutdown) -> Result<()> {
        self.stream.shutdown(how)
    }
}

/// Waits for all connections of Windows on one thread, and rings the device's bell when something
/// happens on one.
struct Watcher {
    registry: Registry,
    waker: Arc<Waker>,
    shared: Arc<Watched>,
}

#[derive(Default)]
struct Watched {
    ready: Mutex<Vec<Token>>,
    /// Ring now and then even if nothing happens, because something is to be sent again.
    ticking: AtomicBool,
    over: AtomicBool,
}

const TICK: Duration = Duration::from_millis(250);
const WAKER: Token = Token(0);

impl Watcher {
    fn new(bell: Arc<dyn Bell>, rhythm: Option<Duration>) -> Result<Self> {
        let mut poll = Poll::new()?;
        let registry = poll.registry().try_clone()?;
        let waker = Arc::new(Waker::new(&registry, WAKER)?);
        let shared = Arc::new(Watched::default());
        let watched = shared.clone();
        std::thread::Builder::new().name("network".to_string()).spawn(move || {
            let mut events = Events::with_capacity(256);
            while !watched.over.load(Ordering::Acquire) {
                let ticking = watched.ticking.load(Ordering::Acquire);
                match poll.poll(&mut events, ticking.then_some(TICK).or(rhythm)) {
                    Err(error) if error.kind() != ErrorKind::Interrupted => {
                        return note!("Android's network has ended: {error}");
                    }
                    _ => {}
                }
                let news: Vec<_> = events.iter().map(|event| event.token()).filter(|token| *token != WAKER).collect();
                if ticking || rhythm.is_some() || !news.is_empty() {
                    lock(&watched.ready).extend(news);
                    bell.ring();
                }
            }
        })?;
        Ok(Self { registry, waker, shared })
    }

    fn tick(&self, ticking: bool) {
        if self.shared.ticking.swap(ticking, Ordering::AcqRel) != ticking && ticking {
            // It waits without a limit so far.
            let _ = self.waker.wake();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.shared.over.store(true, Ordering::Release);
        let _ = self.waker.wake();
    }
}

/// Tells which name servers this PC uses, the first one first.
pub type NameServers = Box<dyn FnMut() -> Vec<Ipv4Addr> + Send>;

/// How long an answer to that holds. A laptop moves from one network to another.
const NAMES_PATIENCE: Duration = Duration::from_secs(10);
/// How long everything else may wait for the answer if there is none yet. It normally takes a millisecond.
const NAMES_MOMENT: Duration = Duration::from_millis(500);
/// How long a name server may take to answer. After that the next question goes to the next one.
const NAMES_SILENCE: Duration = Duration::from_secs(1);

/// Asks for the name servers on a thread of its own, because nobody knows how long Windows takes.
struct Names {
    ask: Sender<()>,
    told: Receiver<Vec<Ipv4Addr>>,
    known: Vec<Ipv4Addr>,
    /// The one that is asked: the first, until it is silent. Asking them all at once would tell all of them what the
    /// user is looking for, and one that knows less would answer for one that knows more.
    current: Option<Ipv4Addr>,
    /// Since when a question to it has had no answer.
    silent: Option<Instant>,
    asked: Option<Instant>,
    /// The last question has no answer yet.
    is_open: bool,
}

impl Names {
    fn new(mut find: NameServers) -> Result<Self> {
        let (ask, questions) = channel();
        let (tell, told) = channel();
        std::thread::Builder::new()
            .name("name server".to_string())
            .spawn(move || while questions.recv().is_ok() && tell.send(find()).is_ok() {})?;
        Ok(Self { ask, told, known: Vec::new(), current: None, silent: None, asked: None, is_open: false })
    }

    fn server(&mut self, now: Instant) -> Option<Ipv4Addr> {
        let mut patience = Duration::ZERO;
        if !self.is_open && self.asked.is_none_or(|asked| now.duration_since(asked) >= NAMES_PATIENCE) {
            (self.is_open, self.asked) = (self.ask.send(()).is_ok(), Some(now));
            if self.current.is_none() {
                patience = NAMES_MOMENT;
            }
        }
        if self.is_open
            && let Ok(answer) = self.told.recv_timeout(patience)
        {
            (self.known, self.is_open) = (answer, false);
            if self.current.is_none_or(|current| !self.known.contains(&current)) {
                (self.current, self.silent) = (self.known.first().copied(), None);
            }
        }
        self.current
    }

    /// Where a question goes that the guest has now. It asks again when it hears nothing.
    fn question(&mut self, now: Instant) {
        let Some(current) = self.server(now) else { return };
        match self.silent.map(|since| now.duration_since(since)) {
            // Long ago, only one question was in vain. That says nothing.
            Some(silence) if silence >= NAMES_PATIENCE * 3 => self.silent = Some(now),
            Some(silence) if silence >= NAMES_SILENCE => {
                let place = self.known.iter().position(|server| *server == current).unwrap_or(0);
                (self.current, self.silent) = (self.known.get((place + 1) % self.known.len().max(1)).copied(), Some(now));
            }
            Some(_) => {}
            None => self.silent = Some(now),
        }
    }

    /// Whether this is one of them, which has just answered.
    fn answered(&mut self, from: Ipv4Addr) -> bool {
        if self.current == Some(from) {
            self.silent = None;
        }
        self.known.contains(&from)
    }
}

/// Puts a connection in line for work, unless it is there already.
fn line_up(busy: &mut VecDeque<Way>, way: Way, stream: &mut Outside) {
    if !std::mem::replace(&mut stream.queued, true) {
        busy.push_back(way);
    }
}

/// Connections do not outlive the machine. The guest learns that from the router when it uses one of them again. Where
/// it only waits for something to come, the router has to ask: the guest answers any segment on an open connection.
pub fn keep(router: &mut Option<Router>, record: &mut Record) {
    let mut ways: Vec<(u16, u32, u16)> = router.as_ref().map(Router::open_ways).unwrap_or_default();
    ways.keep(record);
    if record.is_read()
        && let Some(router) = router
    {
        for (guest_port, address, port) in ways {
            let question = Segment { from: port, to: guest_port, flags: packet::SYN, ..Segment::default() };
            router.answer_tcp(address.into(), GUEST, &question);
        }
    }
}

/// The router of the guest's network.
pub struct Router {
    watcher: Watcher,
    guest_mac: Mac,
    names: Names,
    only_named: bool,
    next_token: usize,
    connections: HashMap<Way, (Token, Connection<Outside>)>,
    ways: HashMap<Token, Way>,
    udp: HashMap<u16, UdpPort>,
    udp_ports: HashMap<Token, u16>,
    /// Ports of the guest's that Windows has something for.
    unread: Vec<u16>,
    /// Connections that have something to do.
    busy: VecDeque<Way>,
    answers: VecDeque<Vec<u8>>,
    buffer: Vec<u8>,
}

impl Router {
    /// `find_names` tells which server the guest's questions for names go to. `bell` rings when Windows has
    /// something for the guest, and at least once per `rhythm` if there is one.
    ///
    /// Without its threads there is no network, but there is still a machine.
    pub fn new(guest_mac: Mac, find_names: NameServers, bell: Arc<dyn Bell>, rhythm: Option<Duration>) -> Option<Self> {
        let threads = Watcher::new(bell, rhythm).and_then(|watcher| Ok((watcher, Names::new(find_names)?)));
        let (watcher, names) = threads.map_err(|error| note!("there is no network: {error}")).ok()?;
        Some(Self {
            watcher,
            guest_mac,
            names,
            only_named: false,
            next_token: 1,
            connections: HashMap::new(),
            ways: HashMap::new(),
            udp: HashMap::new(),
            udp_ports: HashMap::new(),
            unread: Vec::new(),
            busy: VecDeque::new(),
            answers: VecDeque::new(),
            buffer: vec![0; 1 << 16],
        })
    }

    /// Gives an address only to those who say what kind of client they are.
    ///
    /// Android's own does. Google's images start a second one beside it that does not. If that is the first to put the
    /// address on the card, Android takes the network for ready and makes its routes. Then its own client sets the
    /// address anew, and Linux throws all routes away without a word: Android stays connected, and reaches nobody.
    pub fn only_named(self) -> Self {
        Self { only_named: true, ..self }
    }

    /// Forgets everything, because the guest has started again.
    pub fn reset(&mut self) {
        self.connections.clear();
        self.ways.clear();
        self.udp.clear();
        self.udp_ports.clear();
        self.unread.clear();
        self.busy.clear();
        self.answers.clear();
    }

    fn token(&mut self) -> Token {
        let token = Token(self.next_token);
        self.next_token += 1;
        token
    }

    /// Where an address of the guest's network is in reality.
    fn real(&mut self, address: Ipv4Addr, now: Instant) -> Option<Ipv4Addr> {
        match address {
            ROUTER => Some(Ipv4Addr::LOCALHOST),
            NAME_SERVER => self.names.server(now),
            _ if address.is_broadcast() || address.is_multicast() || address.is_unspecified() || address.is_loopback() => None,
            // The rest of the guest's own network is empty.
            _ if address.to_bits() & MASK.to_bits() == ROUTER.to_bits() & MASK.to_bits() => None,
            _ => Some(address),
        }
    }

    fn answer(&mut self, packet: Vec<u8>) {
        if self.answers.len() < ANSWERS_MOST {
            self.answers.push_back(packet);
        }
    }

    /// Takes a packet from the guest.
    pub fn receive(&mut self, packet: &[u8], now: Instant) {
        if packet.len() < packet::ETHERNET {
            return;
        }
        let content = &packet[packet::ETHERNET..];
        match packet::number16(packet, 12) {
            packet::IS_ARP => self.receive_arp(content),
            packet::IS_IP => {
                let Some(ip) = Ip::parse(content) else { return };
                match ip.protocol {
                    packet::TCP_PROTOCOL => self.receive_tcp(&ip, now),
                    packet::UDP_PROTOCOL => self.receive_udp(&ip, now),
                    packet::ICMP_PROTOCOL => self.receive_icmp(&ip),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// "Who has this address?" We do, whichever it is, except the guest's own: it asks for that to see
    /// whether anybody else has it.
    fn receive_arp(&mut self, question: &[u8]) {
        const ETHERNET_AND_IP_QUESTION: [u8; 8] = [0, 1, 8, 0, 6, 4, 0, 1];
        if question.len() < 28 || question[..8] != ETHERNET_AND_IP_QUESTION || packet::address(question, 24) == GUEST {
            return;
        }
        let answer = [
            &question[8..14],
            &ROUTER_MAC,
            &packet::IS_ARP.to_be_bytes(),
            &[0, 1, 8, 0, 6, 4, 0, 2],
            &ROUTER_MAC,
            &question[24..28],
            &question[8..18],
        ];
        self.answer(answer.concat());
    }

    /// Answers a ping to the router. Pings to anywhere else would need special rights on Windows.
    fn receive_icmp(&mut self, ip: &Ip<'_>) {
        const PING: u8 = 8;
        if ip.content.len() < 8 || ip.content[0] != PING || ![ROUTER, NAME_SERVER].contains(&ip.to) {
            return;
        }
        let mut echo = ip.content.to_vec();
        echo[..4].fill(0);
        let check = packet::checksum(&echo);
        echo[2..4].copy_from_slice(&check.to_be_bytes());
        let heads = packet::heads(self.guest_mac, ROUTER_MAC, ip.to, ip.from, packet::ICMP_PROTOCOL, echo.len());
        self.answer([heads, echo].concat());
    }

    fn receive_tcp(&mut self, ip: &Ip<'_>, now: Instant) {
        let Some(segment) = Segment::parse(ip.content) else { return };
        let way = (segment.from, SocketAddrV4::new(ip.to, segment.to));
        let is_first = segment.flags & (packet::SYN | packet::ACK) == packet::SYN;
        if is_first
            && let Some((token, connection)) = self.connections.get(&way)
            && !connection.began_with(&segment)
        {
            // The guest has forgotten the old connection and uses its port again.
            self.forget(way, *token);
        }
        if let Some((token, connection)) = self.connections.get_mut(&way) {
            if connection.receive(&segment, now) {
                line_up(&mut self.busy, way, &mut connection.stream);
            } else {
                let token = *token;
                self.forget(way, token);
            }
            return;
        }
        if is_first
            && self.connections.len() < TCP_MOST
            && let Some(real) = self.real(ip.to, now)
            && let Ok((token, mut stream)) = self.connect(SocketAddr::from((real, segment.to)))
        {
            line_up(&mut self.busy, way, &mut stream);
            // Numbers that others cannot guess matter on a real network. This one is in memory.
            self.connections.insert(way, (token, Connection::new(stream, &segment, 1)));
            self.ways.insert(token, way);
        } else if segment.flags & packet::RST == 0 {
            // Nobody there.
            let count = segment.data.len() as u32 + u32::from(segment.flags & (packet::SYN | packet::FIN) != 0);
            let refusal = Segment {
                from: segment.to,
                to: segment.from,
                sequence: segment.acknowledged,
                acknowledged: segment.sequence.wrapping_add(count),
                flags: packet::RST | packet::ACK,
                ..Segment::default()
            };
            self.answer_tcp(ip.to, ip.from, &refusal);
        }
    }

    /// Sends a segment without data that belongs to no connection of ours.
    fn answer_tcp(&mut self, from: Ipv4Addr, to: Ipv4Addr, segment: &Segment<'_>) {
        let mut head = segment.head();
        let start = packet::pseudo_sum(from, to, packet::TCP_PROTOCOL, head.len());
        let check = !packet::sum(&head, u32::from(start)) as u16;
        head[16..18].copy_from_slice(&check.to_be_bytes());
        let heads = packet::heads(self.guest_mac, ROUTER_MAC, from, to, packet::TCP_PROTOCOL, head.len());
        self.answer([heads, head].concat());
    }

    /// The guest's port, and where it is connected to.
    fn open_ways(&self) -> Vec<(u16, u32, u16)> {
        let open = self.connections.iter().filter(|(_, (_, connection))| connection.is_open());
        open.map(|((guest_port, to), _)| (*guest_port, to.ip().to_bits(), to.port())).collect()
    }

    fn connect(&mut self, to: SocketAddr) -> Result<(Token, Outside)> {
        let mut stream = TcpStream::connect(to)?;
        // All there is to wait for until it is connected.
        let (token, interest) = (self.token(), Interest::WRITABLE);
        self.watcher.registry.register(&mut stream, token, interest)?;
        // The guest decides what goes into one packet.
        let _ = stream.set_nodelay(true);
        // Android's own questions whether anybody is there are answered by this router.
        #[cfg(windows)]
        oe_win::system::keep_alive(&stream);
        Ok((token, Outside { stream, has_news: false, interest: Some(interest), queued: false }))
    }

    fn forget(&mut self, way: Way, token: Token) {
        self.ways.remove(&token);
        if let Some((_, mut connection)) = self.connections.remove(&way) {
            connection.stream.watch(&self.watcher.registry, token, None);
            // Another connection may go the same way, and it starts out of line.
            if connection.stream.queued {
                self.busy.retain(|other| *other != way);
            }
        }
    }

    fn receive_udp(&mut self, ip: &Ip<'_>, now: Instant) {
        if ip.content.len() < packet::UDP {
            return;
        }
        let (from, to) = (packet::number16(ip.content, 0), packet::number16(ip.content, 2));
        let size = usize::from(packet::number16(ip.content, 4));
        let Some(data) = ip.content.get(packet::UDP..size) else { return };
        const DHCP: u16 = 67;
        if to == DHCP {
            if let Some(offer) = dhcp_answer(data, self.only_named) {
                let heads = self.udp_heads(ROUTER, GUEST, DHCP, 68, offer.len());
                self.answer([heads, offer].concat());
            }
            return;
        }
        if ip.to == NAME_SERVER {
            self.names.question(now);
        }
        let Some(real) = self.real(ip.to, now) else { return };
        if let Ok(port) = self.udp_port(from, now) {
            port.used = now;
            port.asks_names |= ip.to == NAME_SERVER;
            // A full buffer or an unreachable network loses packets here as on any other way.
            let _ = port.socket.send_to(data, (real, to).into());
        }
    }

    /// The port of Windows that stands for one of the guest's. Whoever it has written to can answer.
    fn udp_port(&mut self, guest_port: u16, now: Instant) -> Result<&mut UdpPort> {
        if !self.udp.contains_key(&guest_port) {
            if self.udp.len() >= UDP_MOST {
                self.close_idle_udp(now);
            }
            if self.udp.len() >= UDP_MOST
                && let Some(oldest) = self.udp.iter().min_by_key(|(_, port)| port.used).map(|(guest_port, _)| *guest_port)
            {
                self.close_udp(oldest);
            }
            let mut socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0).into())?;
            let token = self.token();
            self.watcher.registry.register(&mut socket, token, Interest::READABLE)?;
            self.udp_ports.insert(token, guest_port);
            self.udp.insert(guest_port, UdpPort { socket, token, used: now, asks_names: false });
        }
        self.udp.get_mut(&guest_port).ok_or_else(|| Error::from(ErrorKind::NotFound))
    }

    fn close_udp(&mut self, guest_port: u16) {
        if let Some(mut port) = self.udp.remove(&guest_port) {
            let _ = self.watcher.registry.deregister(&mut port.socket);
            self.udp_ports.remove(&port.token);
        }
    }

    fn close_idle_udp(&mut self, now: Instant) {
        let (registry, tokens) = (&self.watcher.registry, &mut self.udp_ports);
        self.udp.retain(|_, port| {
            let keep = now.duration_since(port.used) < UDP_PATIENCE;
            if !keep {
                let _ = registry.deregister(&mut port.socket);
                tokens.remove(&port.token);
            }
            keep
        });
    }

    fn udp_heads(&self, from: Ipv4Addr, to: Ipv4Addr, from_port: u16, to_port: u16, size: usize) -> Vec<u8> {
        let size = packet::UDP + size;
        let mut heads = packet::heads(self.guest_mac, ROUTER_MAC, from, to, packet::UDP_PROTOCOL, size);
        for number in [from_port, to_port, size as u16, 0] {
            // The last one is the checksum: zero says that there is none.
            heads.extend_from_slice(&number.to_be_bytes());
        }
        heads
    }

    /// Takes what others wrote to a UDP port of the guest's. Says no when there is no room for all of it.
    /// Then this has to be called again, because Windows speaks up only once until a port is empty.
    fn fetch_udp(&mut self, guest_port: u16, now: Instant) -> bool {
        while self.answers.len() < ANSWERS_MOST {
            let Some(port) = self.udp.get_mut(&guest_port) else { return true };
            let (size, from) = match port.socket.recv_from(&mut self.buffer) {
                Ok((size, SocketAddr::V4(from))) => (size, from),
                // Windows reports here that an earlier packet found nobody.
                Err(error) if error.kind() == ErrorKind::ConnectionReset => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => return true,
                _ => {
                    // The port is broken. The guest's next packet opens a new one.
                    self.close_udp(guest_port);
                    return true;
                }
            };
            port.used = now;
            let known = match *from.ip() {
                address if port.asks_names && self.names.answered(address) => NAME_SERVER,
                Ipv4Addr::LOCALHOST => ROUTER,
                address => address,
            };
            let mut packet = self.udp_heads(known, GUEST, from.port(), guest_port, size);
            packet.extend_from_slice(&self.buffer[..size]);
            self.answers.push_back(packet);
        }
        false
    }

    /// Does everything there is to do. Called after packets have come from the guest, and after a ring of
    /// the bell.
    pub fn work(&mut self, card: &mut impl Card, now: Instant) {
        let news = std::mem::take(&mut *lock(&self.watcher.shared.ready));
        for token in news {
            if let Some(way) = self.ways.get(&token) {
                if let Some((_, connection)) = self.connections.get_mut(way) {
                    connection.stream.has_news = true;
                    line_up(&mut self.busy, *way, &mut connection.stream);
                }
            } else if let Some(port) = self.udp_ports.get(&token) {
                self.unread.push(*port);
            }
        }
        for (way, (_, connection)) in &mut self.connections {
            if connection.again_at().is_some_and(|at| at <= now) {
                line_up(&mut self.busy, *way, &mut connection.stream);
            }
        }

        let mut room = true;
        loop {
            for port in std::mem::take(&mut self.unread) {
                if !self.fetch_udp(port, now) {
                    self.unread.push(port);
                }
            }
            while room && let Some(packet) = self.answers.front() {
                room = card.send(packet, [&[], &[]], None);
                if room {
                    self.answers.pop_front();
                }
            }
            if !room || self.unread.is_empty() {
                break;
            }
        }
        while room && let Some(way) = self.busy.pop_front() {
            let Some((token, connection)) = self.connections.get_mut(&way) else { continue };
            let token = *token;
            connection.stream.queued = false;
            let cut = connection.largest();
            let mut link = ToCard { card, guest_mac: self.guest_mac, from: *way.1.ip(), cut, room: true };
            let next = connection.work(&mut link, &mut self.buffer, now);
            room = link.room;
            // Only what we would act on. mio on Windows reports all of a socket's interests again after every
            // read or write that found nothing to do, so news that we leave lying would come back for ever.
            let read = connection.wants_to_read().then_some(Interest::READABLE);
            let write = connection.wants_to_write().then_some(Interest::WRITABLE);
            let wanted = read.into_iter().chain(write).reduce(|both, one| both | one);
            connection.stream.watch(&self.watcher.registry, token, wanted);
            match next {
                // Behind the others, so that all have their turn.
                Next::Again => line_up(&mut self.busy, way, &mut connection.stream),
                Next::Keep => {}
                Next::Forget => self.forget(way, token),
            }
        }
        let waiting = self.connections.values().any(|(_, connection)| connection.again_at().is_some());
        self.watcher.tick(waiting);
    }
}

/// Puts the outer heads on a connection's segments.
struct ToCard<'a, C> {
    card: &'a mut C,
    guest_mac: Mac,
    from: Ipv4Addr,
    cut: u16,
    room: bool,
}

impl<C: Card> Link for ToCard<'_, C> {
    fn send(&mut self, segment: &Segment<'_>, data: [&[u8]; 2]) -> bool {
        let mut head = segment.head();
        let size = data[0].len() + data[1].len();
        // The guest's network card finishes this sum over the rest.
        let start = packet::pseudo_sum(self.from, GUEST, packet::TCP_PROTOCOL, head.len() + size);
        head[16..18].copy_from_slice(&start.to_be_bytes());
        let mut heads =
            packet::heads(self.guest_mac, ROUTER_MAC, self.from, GUEST, packet::TCP_PROTOCOL, head.len() + size);
        heads.extend_from_slice(&head);
        self.room = self.card.send(&heads, data, Some(self.cut));
        self.room
    }
}

/// Answers the guest's question for its address: always the same one. If `only_named`, only to a client that says what
/// it is.
fn dhcp_answer(question: &[u8], only_named: bool) -> Option<Vec<u8>> {
    const OPTIONS: usize = 240;
    const MARK: [u8; 4] = [99, 130, 83, 99];
    if question.len() < OPTIONS || question[0] != 1 || question[236..240] != MARK {
        return None;
    }
    let mut options = &question[OPTIONS..];
    let (mut kind, mut is_named) = (None, false);
    while let [code, rest @ ..] = options {
        options = match (code, rest) {
            (0, _) => rest,
            (255, _) => break,
            (_, [size, content @ ..]) if content.len() >= usize::from(*size) => {
                match (*code, *size) {
                    (53, 1) => kind = Some(content[0]),
                    (60, 1..) => is_named = true,
                    _ => {}
                }
                &content[usize::from(*size)..]
            }
            _ => break,
        };
    }
    const DISCOVER: u8 = 1;
    const OFFER: u8 = 2;
    const REQUEST: u8 = 3;
    const GRANTED: u8 = 5;
    if only_named && !is_named {
        return None;
    }
    let answer_kind = match kind? {
        DISCOVER => OFFER,
        REQUEST => {
            note!("the guest has its address");
            GRANTED
        }
        _ => return None,
    };
    let mut answer = question[..OPTIONS].to_vec();
    answer[0] = 2;
    answer[16..20].copy_from_slice(&GUEST.octets());
    answer[20..24].copy_from_slice(&ROUTER.octets());
    // No names of servers or files.
    answer[44..236].fill(0);
    answer.extend_from_slice(&[53, 1, answer_kind]);
    const DAY: u32 = 86400;
    let facts: [(u8, [u8; 4]); 5] =
        [(54, ROUTER.octets()), (51, DAY.to_be_bytes()), (1, MASK.octets()), (3, ROUTER.octets()), (6, NAME_SERVER.octets())];
    for (code, value) in facts {
        answer.extend_from_slice(&[code, 4]);
        answer.extend_from_slice(&value);
    }
    answer.push(255);
    // Old clients expect at least this much.
    answer.resize(answer.len().max(300), 0);
    Some(answer)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::virtio::PlainBell;
    use packet::{ACK, SYN};

    const MAC: Mac = [2; 6];

    #[test]
    fn the_guest_learns_that_its_connections_are_gone() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let mut before = Test::new(None);
        let answer = before.ask(&to_this_pc(5000, port, SYN));
        assert_eq!(tcp(&answer).flags, SYN | ACK);
        // This one has no answer yet. The guest will repeat its question, and may well be connected then.
        before.router.receive(&to_this_pc(5001, port, SYN), Instant::now());
        let mut before = Some(before.router);
        let mut record = crate::record::test::write(|record| keep(&mut before, record));

        let mut after = Test::new(None);
        let mut router = Some(after.router);
        keep(&mut router, &mut record);
        assert_eq!(record.check(), Ok(()));
        after.router = router.unwrap();
        assert_eq!(after.router.answers.len(), 1);
        let question = after.next();
        assert_eq!((tcp(&question).from, tcp(&question).to, tcp(&question).flags), (port, 5000, SYN));
        let ip = Ip::parse(&question[packet::ETHERNET..]).unwrap();
        assert_eq!((ip.from, ip.to), (ROUTER, GUEST));
        // Linux answers with the numbers it is at, and believes only what fits them.
        let head = Segment { from: 5000, to: port, sequence: 70, acknowledged: 80, flags: ACK, ..Segment::default() }.head();
        let answer = after.ask(&[packet::heads(ROUTER_MAC, MAC, GUEST, ROUTER, packet::TCP_PROTOCOL, head.len()), head].concat());
        assert_eq!((tcp(&answer).flags, tcp(&answer).sequence), (packet::RST | ACK, 80));

        // Without a network there is nothing to say, but the record goes on behind this.
        let mut record = crate::record::test::write(|record| keep(&mut None, record));
        keep(&mut Some(after.router), &mut record);
        assert_eq!(record.check(), Ok(()));
    }

    /// The segment in a packet to the guest.
    fn tcp(packet: &[u8]) -> Segment<'_> {
        Segment::parse(&packet[packet::ETHERNET + packet::IP..]).unwrap()
    }

    /// Every packet that reached the guest, whole.
    #[derive(Default)]
    struct Guest(Vec<Vec<u8>>);

    impl Card for Guest {
        fn send(&mut self, heads: &[u8], data: [&[u8]; 2], _: Option<u16>) -> bool {
            self.0.push([heads, data[0], data[1]].concat());
            true
        }
    }

    struct Test {
        router: Router,
        bell: Arc<dyn Bell>,
    }

    impl Test {
        fn new(names: Option<Ipv4Addr>) -> Self {
            let mut test = Self::asking(Box::new(move || names.into_iter().collect()));
            // A slow PC may need longer for this than a question waits.
            while test.router.names.server(Instant::now()) != names {
                std::thread::yield_now();
            }
            test
        }

        fn asking(find_names: NameServers) -> Self {
            let bell: Arc<dyn Bell> = Arc::new(PlainBell::default());
            Self { router: Router::new(MAC, find_names, bell.clone(), None).unwrap(), bell }
        }

        /// Sends a packet and returns the first one that comes back.
        fn ask(&mut self, packet: &[u8]) -> Vec<u8> {
            self.router.receive(packet, Instant::now());
            self.next()
        }

        fn next(&mut self) -> Vec<u8> {
            loop {
                let mut guest = Guest::default();
                self.router.work(&mut guest, Instant::now());
                if let Some(packet) = guest.0.into_iter().next() {
                    return packet;
                }
                self.bell.wait();
            }
        }
    }

    fn udp(to: Ipv4Addr, port: u16, data: &[u8]) -> Vec<u8> {
        let size = packet::UDP + data.len();
        let mut packet = packet::heads(ROUTER_MAC, MAC, GUEST, to, packet::UDP_PROTOCOL, size);
        [5000, port, size as u16, 0].iter().for_each(|number: &u16| packet.extend(number.to_be_bytes()));
        [packet, data.to_vec()].concat()
    }

    #[test]
    fn the_guest_finds_its_place_in_the_network() {
        let mut test = Test::new(None);
        let question = |address: Ipv4Addr| {
            [&[0xFF; 6][..], &MAC, &packet::IS_ARP.to_be_bytes(), &[0, 1, 8, 0, 6, 4, 0, 1], &MAC, &GUEST.octets(), &[0; 6], &address.octets()].concat()
        };
        test.router.receive(&question(GUEST), Instant::now());
        let answer = test.ask(&question(ROUTER));
        assert_eq!((&answer[..6], &answer[22..28], &answer[28..32]), (&MAC[..], &ROUTER_MAC[..], &ROUTER.octets()[..]));

        let answer = test.ask(&asks_for_an_address(&[12, 2, b'h', b'i']));
        let ip = Ip::parse(&answer[packet::ETHERNET..]).unwrap();
        let offer = &ip.content[packet::UDP..];
        assert_eq!((packet::address(offer, 16), &offer[240..243]), (GUEST, &[53, 1, 2][..]));
    }

    /// The first question of a client that wants an address, with these facts about itself.
    fn asks_for_an_address(facts: &[u8]) -> Vec<u8> {
        let mut question = vec![0; 240];
        question[0] = 1;
        question[236..240].copy_from_slice(&[99, 130, 83, 99]);
        udp(Ipv4Addr::BROADCAST, 67, &[&question, facts, &[53, 1, 1, 255]].concat())
    }

    #[test]
    fn only_androids_own_client_gets_an_address_on_the_wifi() {
        let mut router = Test::new(None).router.only_named();
        for (facts, answers) in [(&[55, 2, 1, 3][..], 0), (&[60, 0], 0), (&[60, 3, b'd', b'h', b'c'], 1)] {
            router.receive(&asks_for_an_address(facts), Instant::now());
            assert_eq!(router.answers.len(), answers, "{facts:?}");
        }
    }

    #[test]
    fn windows_may_take_its_time_to_name_the_name_server() {
        let server = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        server.set_nonblocking(true).unwrap();
        let question = udp(NAME_SERVER, server.local_addr().unwrap().port(), b"name?");
        let (answer, answers) = channel();
        let mut test = Test::asking(Box::new(move || answers.recv().into_iter().collect()));
        let start = Instant::now();
        for _ in 0..20 {
            test.router.receive(&question, Instant::now());
        }
        assert!(start.elapsed() < NAMES_MOMENT * 3, "the guest has waited for {:?}", start.elapsed());
        assert!(server.recv_from(&mut [0; 9]).is_err(), "nobody knows yet where to send it");
        answer.send(Ipv4Addr::LOCALHOST).unwrap();
        // The guest asks again as long as it has no answer.
        while server.recv_from(&mut [0; 9]).is_err() {
            test.router.receive(&question, Instant::now());
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_name_server_that_is_not_there_is_not_looked_for_with_every_question() {
        let times = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = times.clone();
        let mut names = Names::new(Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
            Vec::new()
        }))
        .unwrap();
        let start = Instant::now();
        assert!((0..20).all(|_| names.server(start).is_none()));
        assert!(times.load(Ordering::Relaxed) <= 1);
        // But the PC may be online by now.
        while times.load(Ordering::Relaxed) < 2 {
            names.server(start + NAMES_PATIENCE);
        }
    }

    #[test]
    fn a_silent_name_server_makes_way_for_the_next() {
        let [first, second] = [1, 2].map(|last| Ipv4Addr::new(192, 0, 2, last));
        let mut names = Names::new(Box::new(move || vec![first, second])).unwrap();
        let start = Instant::now();
        while names.server(start).is_none() {
            std::thread::yield_now();
        }
        let ask = |names: &mut Names, after: u64| {
            let now = start + Duration::from_millis(after);
            names.question(now);
            names.server(now)
        };
        assert_eq!((ask(&mut names, 0), ask(&mut names, 900)), (Some(first), Some(first)));
        assert!(names.answered(first) && !names.answered(GUEST));
        assert_eq!((ask(&mut names, 5000), ask(&mut names, 5900)), (Some(first), Some(first)));
        assert_eq!(ask(&mut names, 6100), Some(second), "the first one is silent");
        assert!(names.answered(first), "too late, but it is an answer");
        assert!(names.answered(second));
        assert_eq!((ask(&mut names, 8000), ask(&mut names, 60_000)), (Some(second), Some(second)), "the last question was long ago");
        assert_eq!(ask(&mut names, 61_100), Some(first), "around and around");
    }

    #[test]
    fn a_new_udp_port_takes_the_place_of_the_one_that_was_quiet_the_longest() {
        let mut test = Test::new(None);
        let start = Instant::now();
        for port in 0..=UDP_MOST as u16 {
            test.router.udp_port(port, start + Duration::from_millis(port.into())).unwrap();
        }
        assert_eq!((test.router.udp.len(), test.router.udp_ports.len()), (UDP_MOST, UDP_MOST));
        assert!(!test.router.udp.contains_key(&0) && test.router.udp.contains_key(&(UDP_MOST as u16)));
    }

    #[test]
    fn udp_reaches_this_pc_and_the_name_server() {
        let server = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        // This PC plays the name server too, so the answers come from there.
        for (names, to) in [(None, ROUTER), (Some(Ipv4Addr::LOCALHOST), NAME_SERVER)] {
            let mut test = Test::new(names);
            test.router.receive(&udp(to, port, b"question"), Instant::now());
            let mut data = [0; 100];
            let (size, from) = server.recv_from(&mut data).unwrap();
            assert_eq!(&data[..size], b"question");
            server.send_to(&[9; 3000], from).unwrap();
            let answer = test.next();
            let ip = Ip::parse(&answer[packet::ETHERNET..]).unwrap();
            assert_eq!((ip.from, packet::number16(ip.content, 0), packet::number16(ip.content, 2)), (to, port, 5000));
            assert_eq!(&ip.content[packet::UDP..], [9; 3000]);
        }
    }

    /// A bell that counts its rings, and where waiting does not depend on them.
    #[derive(Default)]
    struct Count(std::sync::atomic::AtomicU32);

    impl Bell for Count {
        fn ring(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        fn wait(&self) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Lets the router work for a while, in which the bell has to stay all but silent.
    fn rest(router: &mut Router, bell: &Count) {
        let before = bell.0.load(Ordering::Relaxed);
        for _ in 0..100 {
            bell.wait();
            router.work(&mut Guest::default(), Instant::now());
        }
        let rings = bell.0.load(Ordering::Relaxed) - before;
        assert!(rings < 10, "it rang {rings} times");
    }

    #[test]
    fn a_connection_where_nothing_happens_is_quiet() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let bell = Arc::new(Count::default());
        let mut router = Router::new(MAC, Box::new(Vec::new), bell.clone(), None).unwrap();
        let send = |router: &mut Router, sequence: u32, flags: u8, data: &[u8]| {
            let segment = Segment { from: 5000, to: port, window: 1000, sequence, acknowledged: 2, flags, data, ..Segment::default() };
            let heads = packet::heads(ROUTER_MAC, MAC, GUEST, ROUTER, packet::TCP_PROTOCOL, segment.head().len() + data.len());
            router.receive(&[heads, segment.head(), data.to_vec()].concat(), Instant::now());
            router.work(&mut Guest::default(), Instant::now());
        };
        let waits = |router: &Router| router.connections.values().any(|(_, connection)| connection.wants_to_write());

        send(&mut router, 10, SYN, b"");
        let (mut stream, _) = server.accept().unwrap();
        while waits(&router) {
            bell.wait();
            router.work(&mut Guest::default(), Instant::now());
        }
        send(&mut router, 11, ACK, b"");
        rest(&mut router, &bell);

        // The other side does not read, until Windows takes no more.
        let mut sent = 0;
        while !waits(&router) {
            send(&mut router, 11 + sent as u32, ACK, &[7; 50_000]);
            sent += 50_000;
        }
        rest(&mut router, &bell);
        let reader = std::thread::spawn(move || stream.read_exact(&mut vec![0; sent]).map(|()| stream));
        while !reader.is_finished() {
            bell.wait();
            router.work(&mut Guest::default(), Instant::now());
        }
        assert!(!waits(&router));
        rest(&mut router, &bell);
        drop(reader.join().unwrap().unwrap());
    }

    #[test]
    fn a_connection_stalled_both_ways_is_quiet_and_goes_on() {
        const DOWN: usize = 4 << 20;
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let bell = Arc::new(Count::default());
        let mut router = Router::new(MAC, Box::new(Vec::new), bell.clone(), None).unwrap();
        // The guest's segments, and what it got from the other side in the right order.
        let (mut up, mut down) = (11u32, Vec::new());
        let send = |router: &mut Router, sequence: u32, acknowledged: u32, flags: u8, data: &[u8]| {
            let segment = Segment { from: 5000, to: port, window: 0xFFFF, sequence, acknowledged, flags, data, ..Segment::default() };
            let heads = packet::heads(ROUTER_MAC, MAC, GUEST, ROUTER, packet::TCP_PROTOCOL, segment.head().len() + data.len());
            router.receive(&[heads, segment.head(), data.to_vec()].concat(), Instant::now());
        };
        let fill = |router: &mut Router| {
            router.connections.values().map(|(_, connection)| (connection.wants_to_read(), connection.wants_to_write())).next()
        };

        send(&mut router, 10, 0, SYN, b"");
        let (mut stream, _) = server.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let writer = std::thread::spawn(move || writer.write_all(&vec![3; DOWN]));
        // Until it is connected. By then it may have read all that there is room for.
        while fill(&mut router).is_none_or(|(_, write)| write) {
            router.work(&mut Guest::default(), Instant::now());
            bell.wait();
        }
        // The guest confirms nothing, and the other side reads nothing.
        send(&mut router, up, 2, ACK, b"");
        while fill(&mut router) != Some((false, true)) {
            if fill(&mut router).is_some_and(|(_, write)| !write) {
                send(&mut router, up, 2, ACK, &[7; 50_000]);
                up += 50_000;
            }
            router.work(&mut Guest::default(), Instant::now());
            bell.wait();
        }
        rest(&mut router, &bell);

        let count = up as usize - 11;
        let reader = std::thread::spawn(move || stream.read_exact(&mut vec![0; count]).map(|()| stream));
        while down.len() < DOWN || !reader.is_finished() {
            let mut guest = Guest::default();
            router.work(&mut guest, Instant::now());
            for packet in guest.0 {
                let segment = Segment::parse(&packet[packet::ETHERNET + packet::IP..]).unwrap();
                if segment.sequence == 2 + down.len() as u32 {
                    down.extend_from_slice(segment.data);
                }
            }
            send(&mut router, up, 2 + down.len() as u32, ACK, b"");
            bell.wait();
        }
        assert!(down.iter().all(|byte| *byte == 3));
        writer.join().unwrap().unwrap();
        rest(&mut router, &bell);
        drop(reader.join().unwrap().unwrap());
    }

    /// A segment of the guest's to a port of this PC, from its port `from`.
    fn to_this_pc(from: u16, to: u16, flags: u8) -> Vec<u8> {
        let head = Segment { from, to, flags, window: 1000, ..Segment::default() }.head();
        [packet::heads(ROUTER_MAC, MAC, GUEST, ROUTER, packet::TCP_PROTOCOL, head.len()), head].concat()
    }

    #[test]
    fn a_connection_stands_in_line_once() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let mut test = Test::new(None);
        for _ in 0..3 {
            for flags in [SYN, ACK, ACK, ACK] {
                test.router.receive(&to_this_pc(5000, port, flags), Instant::now());
                assert_eq!(test.router.busy.len(), 1, "{flags}");
            }
            // It goes, and with it its place in line.
            test.router.receive(&to_this_pc(5000, port, packet::RST), Instant::now());
            assert_eq!(test.router.busy.len(), 0);
        }
    }

    #[test]
    fn there_is_a_limit_to_the_connections() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let mut test = Test::new(None);
        for from in 0..TCP_MOST as u16 {
            test.router.receive(&to_this_pc(1000 + from, port, SYN), Instant::now());
        }
        assert_eq!((test.router.connections.len(), test.router.answers.len()), (TCP_MOST, 0));
        test.router.receive(&to_this_pc(999, port, SYN), Instant::now());
        assert_eq!(test.router.connections.len(), TCP_MOST);
        let refusal = Segment::parse(&test.router.answers[0][packet::ETHERNET + packet::IP..]).unwrap();
        assert_eq!((refusal.to, refusal.flags), (999, packet::RST | ACK));
    }

    #[test]
    fn many_answers_wait_for_a_guest_without_room() {
        struct Full;
        impl Card for Full {
            fn send(&mut self, _: &[u8], _: [&[u8]; 2], _: Option<u16>) -> bool {
                false
            }
        }
        let server = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut test = Test::new(None);
        test.router.receive(&udp(ROUTER, server.local_addr().unwrap().port(), b"?"), Instant::now());
        let (_, from) = server.recv_from(&mut [0; 10]).unwrap();
        // The guest has no room, and its queue here is full but for one place.
        test.router.answers.extend(vec![vec![]; ANSWERS_MOST - 1]);
        for number in 0..3 {
            server.send_to(&[number], from).unwrap();
        }
        while test.router.unread.is_empty() {
            test.bell.wait();
            test.router.work(&mut Full, Instant::now());
        }
        let mut guest = Guest::default();
        test.router.work(&mut guest, Instant::now());
        let last: Vec<_> = guest.0.iter().filter_map(|packet| packet.last()).copied().collect();
        assert_eq!(last, [0, 1, 2]);
        // And Windows still tells about what comes next.
        server.send_to(&[3], from).unwrap();
        assert_eq!(test.next().last(), Some(&3));
    }

    #[test]
    fn tcp_reaches_this_pc() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let mut test = Test::new(None);
        let segment = |segment: Segment<'_>| {
            let bytes = [Segment { from: 5000, to: port, window: 1000, ..segment }.head(), segment.data.to_vec()].concat();
            [packet::heads(ROUTER_MAC, MAC, GUEST, ROUTER, packet::TCP_PROTOCOL, bytes.len()), bytes].concat()
        };
        let answer = test.ask(&segment(Segment { sequence: 10, flags: SYN, ..Segment::default() }));
        let read = |answer: &[u8]| {
            let ip = Ip::parse(&answer[packet::ETHERNET..]).unwrap();
            assert_eq!((ip.from, ip.to), (ROUTER, GUEST));
            let segment = Segment::parse(ip.content).unwrap();
            (segment.flags, segment.sequence, segment.acknowledged, segment.data.to_vec())
        };
        let (flags, start, acknowledged, _) = read(&answer);
        assert_eq!((flags, acknowledged), (SYN | ACK, 11));
        let (mut stream, _) = server.accept().unwrap();
        test.ask(&segment(Segment { sequence: 11, acknowledged: start + 1, flags: ACK, data: b"hello", ..Segment::default() }));
        let mut data = [0; 5];
        stream.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"hello");
        stream.write_all(b"welcome").unwrap();
        assert_eq!(read(&test.next()).3, b"welcome");

        // Where nobody listens. Windows tries for two seconds before it gives up.
        drop(server);
        let answer = test.ask(&segment(Segment { sequence: 30, flags: SYN, ..Segment::default() }));
        assert_eq!(read(&answer).0, packet::RST | ACK, "{:?}", read(&answer));

        // A segment of a connection nobody knows.
        let answer = test.ask(&{
            let bytes = Segment { from: 1, to: 2, sequence: 7, acknowledged: 70, flags: ACK, ..Segment::default() }.head();
            [packet::heads(ROUTER_MAC, MAC, GUEST, ROUTER, packet::TCP_PROTOCOL, bytes.len()), bytes].concat()
        });
        assert_eq!(read(&answer), (packet::RST | ACK, 70, 7, vec![]));
    }
}
