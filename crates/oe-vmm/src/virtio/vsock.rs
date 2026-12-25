//! Connections between Windows and the guest that need no network (section 5.10 of the standard).
//!
//! We call the guest: a [`Caller`] joins a network connection on Windows' side to a port in the guest. That
//! is how adb reaches Android. And the guest calls us: its programs reach our [services](crate::services) on
//! one port, by name. A service may also speak unasked; it then rings our bell.
//!
//! A connection to Windows has a thread that reads from there and one that writes. The device's own thread
//! never waits for Windows, so one stuck connection does not hold up the others. What is under way is
//! limited by both sides saying how much they have room for.

use std::collections::{HashMap, VecDeque};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::record::{Kept, Record};
use crate::services::{Directory, Reception, Service};
use crate::streams::{self, Incoming, Outgoing};
use crate::virtio::queue::{Chain, Queue};
use crate::virtio::{Bell, Device, Kind, Settings};

/// The numbers of the two sides.
const HOST: u64 = 2;
const GUEST: u64 = 3;

/// Where the guest's programs find our services.
const SERVICES: u32 = 5000;

const TO_GUEST: usize = 0;
const FROM_GUEST: usize = 1;

/// How much the guest may send before we have passed it on.
const ROOM: u32 = 1 << 20;
/// How many answers may wait for the guest.
const WAITING_MOST: usize = 1024;
/// How many connections the guest may have to our services, and how much a service may have said that the
/// guest has not taken.
const CALLS_MOST: usize = 1024;
const UNREAD_MOST: usize = 1 << 20;

/// What a packet is for.
mod operation {
    pub const CALL: u16 = 1;
    pub const ACCEPT: u16 = 2;
    pub const RESET: u16 = 3;
    pub const SHUTDOWN: u16 = 4;
    pub const DATA: u16 = 5;
    pub const ROOM: u16 = 6;
    pub const ASK_ROOM: u16 = 7;
}
/// Neither side of a connection has anything more to say.
const BOTH_WAYS: u32 = 3;

const HEAD: usize = 44;

/// The head of a packet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Head {
    from: u64,
    to: u64,
    from_port: u32,
    to_port: u32,
    size: u32,
    kind: u16,
    operation: u16,
    flags: u32,
    /// How much the sender has room for in total, and how much of what it got it has used up.
    room: u32,
    used: u32,
}

const STREAM: u16 = 1;

impl Head {
    fn bytes(&self) -> [u8; HEAD] {
        let parts = [
            &self.from.to_le_bytes()[..],
            &self.to.to_le_bytes(),
            &self.from_port.to_le_bytes(),
            &self.to_port.to_le_bytes(),
            &self.size.to_le_bytes(),
            &self.kind.to_le_bytes(),
            &self.operation.to_le_bytes(),
            &self.flags.to_le_bytes(),
            &self.room.to_le_bytes(),
            &self.used.to_le_bytes(),
        ];
        parts.concat().try_into().expect("the parts add up to 44 bytes")
    }

    fn parse(bytes: &[u8; HEAD]) -> Self {
        let number = |at: usize, size: usize| {
            let mut value = [0; 8];
            value[..size].copy_from_slice(&bytes[at..at + size]);
            u64::from_le_bytes(value)
        };
        let small = |at| number(at, 4) as u32;
        Self {
            from: number(0, 8),
            to: number(8, 8),
            from_port: small(16),
            to_port: small(20),
            size: small(24),
            kind: number(28, 2) as u16,
            operation: number(30, 2) as u16,
            flags: small(32),
            room: small(36),
            used: small(40),
        }
    }
}

impl Kept for Head {
    fn keep(&mut self, record: &mut Record) {
        let mut bytes = self.bytes();
        bytes.keep(record);
        *self = Self::parse(&bytes);
    }
}

/// A connection on Windows' side, and the port in the guest it wants.
type Call = (u32, TcpStream);

/// Joins connections to the guest, from any thread.
#[derive(Clone)]
pub struct Caller {
    calls: Sender<Call>,
    bell: Arc<OnceLock<Arc<dyn Bell>>>,
}

impl Caller {
    /// Joins `stream` to `port` in the guest. If nobody listens there, `stream` is closed.
    pub fn call(&self, port: u32, stream: TcpStream) {
        // It fails when the machine has ended, which closes the stream too.
        if self.calls.send((port, stream)).is_ok()
            && let Some(bell) = self.bell.get()
        {
            bell.ring();
        }
    }
}

/// The ports that a connection has on the two sides. No other connection has the same two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Ports {
    ours: u32,
    guests: u32,
}

/// Who the guest is talking to.
enum Peer {
    Windows(Stream),
    Service(Reception),
}

/// A connection on Windows' side.
struct Stream {
    stream: TcpStream,
    /// When we called the guest for it.
    called: Instant,
    /// What Windows sent. There from the moment the guest has accepted.
    incoming: Option<Incoming>,
    /// What the guest sent, on its way to Windows.
    outgoing: Option<Outgoing>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // The thread that reads notices this. The one that writes first finishes what it has, so only
        // that direction stays open for it.
        let _ = self.stream.shutdown(Shutdown::Read);
    }
}

/// One connection, as the device's thread sees it.
struct Connection {
    peer: Peer,
    /// What the peer said and the guest has not been given yet.
    rest: VecDeque<u8>,
    /// How much the guest sent, how much of it the peer has taken, and what we last told the guest about it.
    heard: u32,
    passed_on: Arc<AtomicU32>,
    told: u32,
    /// How much the guest has room for, how much of ours it has used up, and how much we have sent.
    room: u32,
    used: u32,
    sent: u32,
}

impl Connection {
    fn new(peer: Peer) -> Self {
        let (rest, passed_on) = (VecDeque::new(), Arc::default());
        Self { peer, rest, heard: 0, passed_on, told: 0, room: 0, used: 0, sent: 0 }
    }

    /// How much more the guest has room for.
    fn credit(&self) -> usize {
        self.room.saturating_sub(self.sent.wrapping_sub(self.used)) as usize
    }
}

pub struct Vsock {
    calls: Receiver<Call>,
    bell: Arc<OnceLock<Arc<dyn Bell>>>,
    services: Directory,
    connections: HashMap<Ports, Connection>,
    next_port: u32,
    /// Packets without content that the guest has given us no room for yet.
    waiting: VecDeque<Head>,
    /// How long the guest may take to answer a call.
    patience: Duration,
}

impl Vsock {
    pub fn new(services: Directory) -> (Self, Caller) {
        let (sender, calls) = channel();
        let bell = Arc::new(OnceLock::new());
        let (connections, waiting) = (HashMap::new(), VecDeque::new());
        let patience = Duration::from_secs(2);
        let device = Self { calls, bell: bell.clone(), services, connections, next_port: 1 << 16, waiting, patience };
        (device, Caller { calls: sender, bell })
    }

    /// Queues a packet without content for a connection.
    fn tell(&mut self, ports: Ports, operation: u16, flags: u32) {
        if let Some(connection) = self.connections.get_mut(&ports) {
            self.waiting.push_back(head(ports, connection, operation, flags));
        }
    }

    fn take_calls(&mut self) {
        while let Ok((guests, stream)) = self.calls.try_recv() {
            let ports = Ports { ours: self.next_port, guests };
            self.next_port = self.next_port.checked_add(1).unwrap_or(1 << 16);
            // Small packets at once: adb talks back and forth.
            let _ = stream.set_nodelay(true);
            let peer = Peer::Windows(Stream { stream, called: Instant::now(), incoming: None, outgoing: None });
            self.connections.insert(ports, Connection::new(peer));
            self.tell(ports, operation::CALL, 0);
            // For `give_up`. If there is no thread for it, the next thing that happens here has to do.
            let (bell, patience) = (self.bell.clone(), self.patience);
            let _ = std::thread::Builder::new().name("patience".to_string()).spawn(move || {
                std::thread::sleep(patience);
                if let Some(bell) = bell.get() {
                    bell.ring();
                }
            });
        }
    }

    /// Hangs up on calls that the guest leaves unanswered. Linux does that to one that comes while its driver
    /// is still starting: it refuses, and loses the refusal.
    fn give_up(&mut self) {
        let unanswered = |connection: &Connection| {
            matches!(&connection.peer, Peer::Windows(stream) if stream.outgoing.is_none() && stream.called.elapsed() >= self.patience)
        };
        let late: Vec<Ports> =
            self.connections.iter().filter(|(_, connection)| unanswered(connection)).map(|(ports, _)| *ports).collect();
        for ports in late {
            self.tell(ports, operation::RESET, 0);
            self.connections.remove(&ports);
        }
    }

    /// A connection to a service.
    fn reception(&self) -> Connection {
        let mut reception = Reception::new(self.services.clone());
        if let Some(bell) = self.bell.get().cloned() {
            reception.attach(Arc::new(move || bell.ring()));
        }
        Connection::new(Peer::Service(reception))
    }

    /// Takes one packet from the guest.
    fn hear(&mut self, chain: &mut Chain) {
        let mut bytes = [0; HEAD];
        if chain.read(&mut bytes) != Ok(HEAD) {
            return;
        }
        let packet = Head::parse(&bytes);
        let ports = Ports { ours: packet.to_port, guests: packet.from_port };
        let ours = packet.to == HOST && packet.kind == STREAM;
        if ours && packet.operation == operation::CALL && ports.ours == SERVICES && self.connections.len() < CALLS_MOST {
            let mut connection = self.reception();
            (connection.room, connection.used) = (packet.room, packet.used);
            self.connections.insert(ports, connection);
            self.tell(ports, operation::ACCEPT, 0);
            return;
        }
        let Some(connection) = self.connections.get_mut(&ports).filter(|_| ours) else {
            if packet.operation == operation::CALL {
                trace!("a call to port {}", ports.ours);
            }
            if packet.operation != operation::RESET {
                self.waiting.push_back(Head {
                    from: packet.to,
                    to: packet.from,
                    from_port: packet.to_port,
                    to_port: packet.from_port,
                    kind: packet.kind,
                    operation: operation::RESET,
                    ..Head::default()
                });
            }
            return;
        };
        (connection.room, connection.used) = (packet.room, packet.used);
        let alive = match (packet.operation, &mut connection.peer) {
            (operation::ACCEPT, Peer::Windows(stream)) if stream.incoming.is_none() => {
                join(stream, &connection.passed_on, self.bell.get().cloned()).is_ok()
            }
            (operation::DATA, peer) => {
                // What the chain holds, at most what the head says. Checked before anything is copied: a guest
                // that sends more than we have room for is not to be trusted.
                let size = chain.readable().min(packet.size as usize);
                let outstanding = connection.heard.wrapping_sub(connection.passed_on.load(Ordering::Acquire));
                size <= ROOM.saturating_sub(outstanding) as usize && {
                    let mut data = vec![0; size];
                    let whole = chain.read(&mut data).is_ok();
                    let size = size as u32;
                    connection.heard = connection.heard.wrapping_add(size);
                    whole
                        && match peer {
                            // Without its thread, Windows' side has closed. Empty packets are not queued:
                            // they use up no room, so nothing would limit how many wait.
                            Peer::Windows(stream) => stream
                                .outgoing
                                .as_ref()
                                .is_some_and(|outgoing| data.is_empty() || outgoing.send(data).is_ok()),
                            Peer::Service(service) => {
                                let mut answer = Vec::new();
                                let goes_on = service.hear(&data, &mut answer);
                                // A long message that the service said unasked may be waiting: that is no fault
                                // of the guest's, so only what it asks for counts.
                                let unread_fits = answer.is_empty() || connection.rest.len() + answer.len() <= UNREAD_MOST;
                                connection.rest.extend(answer);
                                connection.passed_on.fetch_add(size, Ordering::AcqRel);
                                goes_on && unread_fits
                            }
                        }
                }
            }
            (operation::SHUTDOWN, _) => packet.flags & BOTH_WAYS != BOTH_WAYS,
            (operation::ROOM, _) => true,
            (operation::ASK_ROOM, _) => {
                self.tell(ports, operation::ROOM, 0);
                true
            }
            _ => {
                self.connections.remove(&ports);
                return;
            }
        };
        if !alive {
            self.tell(ports, operation::RESET, 0);
            self.connections.remove(&ports);
        }
    }

    /// Lets the guest know when we have used up a good part of the room it counts on.
    fn tell_room(&mut self) {
        let low: Vec<Ports> = self
            .connections
            .iter()
            .filter(|(_, connection)| {
                connection.passed_on.load(Ordering::Acquire).wrapping_sub(connection.told) >= ROOM / 4
            })
            .map(|(ports, _)| *ports)
            .collect();
        for ports in low {
            self.tell(ports, operation::ROOM, 0);
        }
    }

    /// Gives the guest one packet, if there is one to give.
    fn give(&mut self, queue: &mut Queue) -> bool {
        if let Some(packet) = self.waiting.front() {
            let Some(mut chain) = queue.pop() else { return false };
            let _ = chain.write(&packet.bytes());
            queue.push(chain);
            self.waiting.pop_front();
            return true;
        }
        let mut closed = None;
        for (ports, connection) in &mut self.connections {
            if connection.rest.is_empty() {
                match &mut connection.peer {
                    Peer::Service(service) => {
                        let mut message = Vec::new();
                        if !service.say(&mut message) {
                            closed = Some(*ports);
                            break;
                        }
                        connection.rest = message.into();
                    }
                    Peer::Windows(Stream { incoming: Some(incoming), .. }) => match incoming.try_recv() {
                        Ok(data) => connection.rest = data.into(),
                        Err(TryRecvError::Empty) => {}
                        Err(TryRecvError::Disconnected) => {
                            closed = Some(*ports);
                            break;
                        }
                    },
                    Peer::Windows(_) => {}
                }
            }
            if connection.rest.is_empty() || connection.credit() == 0 {
                continue;
            }
            let Some(mut chain) = queue.pop() else { return false };
            let size = connection.rest.len().min(connection.credit()).min(chain.writable().saturating_sub(HEAD));
            let mut packet = head(*ports, connection, operation::DATA, 0);
            packet.size = size as u32;
            let _ = chain.write(&packet.bytes());
            // The bytes lie in at most two stretches.
            let (first, second) = connection.rest.as_slices();
            let split = size.min(first.len());
            let _ = chain.write(&first[..split]);
            let _ = chain.write(&second[..size - split]);
            connection.rest.drain(..size);
            connection.sent = connection.sent.wrapping_add(size as u32);
            queue.push(chain);
            return true;
        }
        if let Some(ports) = closed {
            if let Some(Connection { peer: Peer::Windows(stream), .. }) = self.connections.get_mut(&ports) {
                // Windows' side has hung up. The guest answers with a reset, which removes the connection.
                stream.incoming = None;
                self.tell(ports, operation::SHUTDOWN, BOTH_WAYS);
            } else {
                self.tell(ports, operation::RESET, 0);
                self.connections.remove(&ports);
            }
        }
        closed.is_some()
    }
}

/// The head of a packet to the guest. It carries what we have room for, so the guest then knows.
fn head(ports: Ports, connection: &mut Connection, operation: u16, flags: u32) -> Head {
    connection.told = connection.passed_on.load(Ordering::Acquire);
    Head {
        from: HOST,
        to: GUEST,
        from_port: ports.ours,
        to_port: ports.guests,
        size: 0,
        kind: STREAM,
        operation,
        flags,
        room: ROOM,
        used: connection.told,
    }
}

/// Starts the two threads of a connection to Windows.
fn join(stream: &mut Stream, passed_on: &Arc<AtomicU32>, bell: Option<Arc<dyn Bell>>) -> std::io::Result<()> {
    let bell = bell.ok_or(std::io::ErrorKind::NotConnected)?;
    let (their_bell, passed_on) = (bell.clone(), passed_on.clone());
    let sent = move |size| {
        let before = passed_on.fetch_add(size as u32, Ordering::AcqRel);
        // Ring only when the device has something to tell the guest.
        if (before.wrapping_add(size as u32) ^ before) & !(ROOM / 4 - 1) != 0 {
            their_bell.ring();
        }
    };
    let (incoming, outgoing) = streams::carry(&stream.stream, move || bell.ring(), sent)?;
    (stream.incoming, stream.outgoing) = (Some(incoming), Some(outgoing));
    Ok(())
}

/// Connections to Windows do not outlive the machine. The guest is told as soon as it runs again.
impl Kept for Vsock {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.next_port, &mut self.waiting]);
        let mut all: Vec<(u32, u32)> = self.connections.keys().map(|ports| (ports.ours, ports.guests)).collect();
        all.keep(record);
        for (ours, guests) in all {
            let ports = Ports { ours, guests };
            if record.is_read() {
                self.connections.insert(ports, self.reception());
            }
            let connection = self.connections.get_mut(&ports).expect("one of them, or put there just now");
            let mut is_service = matches!(connection.peer, Peer::Service(_));
            is_service.keep(record);
            if let Peer::Service(service) = &mut connection.peer
                && is_service
            {
                let mut passed_on = connection.passed_on.load(Ordering::Acquire);
                record.keep([&mut connection.rest, &mut connection.heard, &mut passed_on, &mut connection.told]);
                record.keep([&mut connection.room, &mut connection.used, &mut connection.sent]);
                connection.passed_on.store(passed_on, Ordering::Release);
                service.keep(record);
            } else if record.is_read() {
                self.tell(ports, operation::RESET, 0);
                self.connections.remove(&ports);
            }
        }
    }
}

impl Device for Vsock {
    fn kind(&self) -> Kind {
        Kind::Vsock
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> Vec<u16> {
        // The third is for events, of which there are none.
        vec![256, 256, 16]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        Arc::new(GUEST.to_le_bytes().to_vec())
    }

    fn attach(&mut self, bell: Arc<dyn Bell>) {
        let _ = self.bell.set(bell);
    }

    fn start(&mut self, _: u64) {
        self.connections.clear();
        self.waiting.clear();
    }

    fn work(&mut self, queues: &mut [Queue]) {
        self.take_calls();
        self.give_up();
        loop {
            // A guest that sends and sends without taking our answers has to wait.
            while self.waiting.len() < WAITING_MOST
                && let Some(mut chain) = queues[FROM_GUEST].pop()
            {
                self.hear(&mut chain);
                queues[FROM_GUEST].push(chain);
            }
            queues[FROM_GUEST].signal();
            let was_full = self.waiting.len() >= WAITING_MOST;
            self.tell_room();
            while self.give(&mut queues[TO_GUEST]) {}
            queues[TO_GUEST].signal();
            // Go on with what had to wait, unless the guest has yet to take our answers.
            if !was_full || self.waiting.len() >= WAITING_MOST {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};

    use super::*;
    use crate::services::clipboard::{Clipboard, TEXT_MOST};
    use crate::virtio::PlainBell;
    use crate::virtio::queue::tests::{Driver, queue};

    struct Guest {
        device: Vsock,
        queues: Vec<Queue>,
        drivers: Vec<Driver>,
        bell: Arc<dyn Bell>,
    }

    impl Guest {
        fn send(&mut self, packet: Head, data: &[u8]) {
            self.drivers[FROM_GUEST].offer(&[&Head { size: data.len() as u32, ..packet }.bytes(), data], &[]);
            self.device.work(&mut self.queues);
        }

        /// Gives the device room for one packet, and waits for it.
        fn receive(&mut self) -> (Head, Vec<u8>) {
            self.drivers[TO_GUEST].offer(&[], &[HEAD as u32, 100]);
            loop {
                self.device.work(&mut self.queues);
                if let Some(size) = self.drivers[TO_GUEST].finished() {
                    let head = Head::parse(&self.drivers[TO_GUEST].piece(0, HEAD).try_into().unwrap());
                    return (head, self.drivers[TO_GUEST].piece(1, size as usize - HEAD));
                }
                self.bell.wait();
            }
        }
    }

    /// Repeats what it hears.
    struct Echo;

    impl Kept for Echo {
        fn keep(&mut self, _: &mut Record) {}
    }

    impl Service for Echo {
        fn hear(&mut self, data: &[u8], answer: &mut Vec<u8>) -> bool {
            answer.extend(data);
            true
        }
    }

    fn guest() -> (Guest, Caller) {
        let services = Arc::new(|name: &str| (name == "echo").then(|| Box::new(Echo) as Box<dyn Service>));
        let (mut device, caller) = Vsock::new(services);
        let bell: Arc<dyn Bell> = Arc::new(PlainBell::default());
        device.attach(bell.clone());
        let (queues, drivers) = (0..3).map(|_| queue(false)).unzip();
        (Guest { device, queues, drivers, bell }, caller)
    }

    /// Two ends of a network connection.
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (near, listener.accept().unwrap().0)
    }

    fn answer(call: Head, operation: u16) -> Head {
        Head { from: GUEST, to: HOST, from_port: call.to_port, to_port: call.from_port, kind: STREAM, operation, room: 1000, ..Head::default() }
    }

    #[test]
    fn a_connection_from_call_to_goodbye() {
        let (mut guest, caller) = guest();
        let (mut near, far) = pair();
        caller.call(5555, far);
        let (call, _) = guest.receive();
        assert_eq!((call.from, call.to, call.to_port, call.operation, call.room), (HOST, GUEST, 5555, operation::CALL, ROOM));
        guest.send(answer(call, operation::ACCEPT), &[]);

        near.write_all(b"hello guest").unwrap();
        let (packet, data) = guest.receive();
        assert_eq!((packet.operation, packet.size, &data[..]), (operation::DATA, 11, &b"hello guest"[..]));
        guest.send(answer(call, operation::DATA), b"hello Windows");
        let mut heard = [0; 13];
        near.read_exact(&mut heard).unwrap();
        assert_eq!(&heard, b"hello Windows");
        // What has arrived is no longer in the way. The thread that writes counts it a moment later.
        let used = (0..1000).find_map(|_| {
            guest.send(answer(call, operation::ASK_ROOM), &[]);
            let (packet, _) = guest.receive();
            assert_eq!(packet.operation, operation::ROOM);
            std::thread::sleep(std::time::Duration::from_millis(u64::from(packet.used == 0)));
            (packet.used > 0).then_some(packet.used)
        });
        assert_eq!(used, Some(13));

        // Goodbye from Windows...
        drop(near);
        let (packet, _) = guest.receive();
        assert_eq!((packet.operation, packet.flags), (operation::SHUTDOWN, BOTH_WAYS));
        guest.send(answer(call, operation::RESET), &[]);
        assert!(guest.device.connections.is_empty());

        // ...and from the guest, whose last words still arrive.
        let (mut near, far) = pair();
        caller.call(5555, far);
        let (call, _) = guest.receive();
        guest.send(answer(call, operation::ACCEPT), &[]);
        guest.send(answer(call, operation::DATA), b"bye");
        guest.send(Head { flags: BOTH_WAYS, ..answer(call, operation::SHUTDOWN) }, &[]);
        assert_eq!(guest.receive().0.operation, operation::RESET);
        let mut heard = Vec::new();
        near.read_to_end(&mut heard).unwrap();
        assert_eq!(heard, b"bye");
    }

    #[test]
    fn a_guest_without_room_is_not_flooded() {
        let (mut guest, caller) = guest();
        let (mut near, far) = pair();
        caller.call(1, far);
        let (call, _) = guest.receive();
        guest.send(Head { room: 10, ..answer(call, operation::ACCEPT) }, &[]);
        near.write_all(&[7; 25]).unwrap();
        assert_eq!(guest.receive().1.len(), 10);
        guest.send(Head { room: 10, used: 10, ..answer(call, operation::ROOM) }, &[]);
        assert_eq!(guest.receive().1.len(), 10);
        guest.send(Head { room: 10, used: 13, ..answer(call, operation::ROOM) }, &[]);
        assert_eq!(guest.receive().1.len(), 3);
    }

    #[test]
    fn a_guest_that_asks_too_much_waits_or_loses_its_connection() {
        let (mut guest, caller) = guest();
        let (_near, far) = pair();
        caller.call(1, far);
        let (call, _) = guest.receive();
        guest.send(answer(call, operation::ACCEPT), &[]);
        assert!(guest.drivers[FROM_GUEST].finished().is_some());
        // It takes no answers, so nobody listens to it either, until it takes one.
        guest.device.waiting = vec![Head::default(); WAITING_MOST].into();
        guest.send(answer(call, operation::ROOM), &[]);
        assert!(guest.drivers[FROM_GUEST].finished().is_none());
        guest.receive();
        assert!(guest.drivers[FROM_GUEST].finished().is_some());
        // It sends more than we have room for.
        guest.device.waiting.clear();
        guest.device.connections.values_mut().next().unwrap().heard = ROOM;
        guest.send(answer(call, operation::DATA), b"!");
        assert_eq!(guest.receive().0.operation, operation::RESET);
        assert!(guest.device.connections.is_empty());
    }

    #[test]
    fn empty_packets_do_not_wait_for_windows() {
        let (mut guest, caller) = guest();
        let (_near, far) = pair();
        caller.call(1, far);
        let (call, _) = guest.receive();
        guest.send(answer(call, operation::ACCEPT), &[]);
        // In place of the thread that writes to Windows: one that has not got round to anything.
        let (outgoing, waiting) = channel();
        let Peer::Windows(stream) = &mut guest.device.connections.values_mut().next().unwrap().peer else { panic!() };
        stream.outgoing = Some(outgoing);
        guest.send(answer(call, operation::DATA), &[]);
        guest.send(answer(call, operation::DATA), b"!");
        assert_eq!(waiting.try_iter().collect::<Vec<_>>(), [b"!"]);
        assert_eq!(guest.device.connections.len(), 1);
    }

    #[test]
    fn the_guest_calls_a_service() {
        let (mut guest, _caller) = guest();
        let to_us = |from_port, operation| Head { from: GUEST, to: HOST, from_port, to_port: SERVICES, kind: STREAM, operation, room: 4, ..Head::default() };
        guest.send(to_us(9, operation::CALL), &[]);
        let (packet, _) = guest.receive();
        assert_eq!((packet.operation, packet.from_port, packet.to_port), (operation::ACCEPT, SERVICES, 9));
        // A second call at the same time, for a service that is not there.
        guest.send(to_us(10, operation::CALL), &[]);
        assert_eq!(guest.receive().0.operation, operation::ACCEPT);
        guest.send(to_us(10, operation::DATA), b"pipe:nobody\0");
        let (packet, _) = guest.receive();
        assert_eq!((packet.operation, packet.to_port), (operation::RESET, 10));
        // The answer comes as fast as the guest has room for it.
        guest.send(to_us(9, operation::DATA), b"pipe:echo\0hello");
        assert_eq!(guest.receive().1, b"hell");
        guest.send(Head { used: 4, ..to_us(9, operation::ROOM) }, &[]);
        assert_eq!(guest.receive().1, b"o");
        guest.send(Head { flags: BOTH_WAYS, ..to_us(9, operation::SHUTDOWN) }, &[]);
        assert_eq!(guest.receive().0.operation, operation::RESET);
        assert!(guest.device.connections.is_empty());
    }

    #[test]
    fn services_outlive_the_machine_and_windows_does_not() {
        let ((mut before, caller), (mut after, _)) = (guest(), guest());
        let (_near, far) = pair();
        caller.call(5555, far);
        let (call, _) = before.receive();
        before.send(answer(call, operation::ACCEPT), &[]);
        let to_us = |operation| Head { from: GUEST, to: HOST, from_port: 9, to_port: SERVICES, kind: STREAM, operation, room: 4, ..Head::default() };
        before.send(to_us(operation::CALL), &[]);
        assert_eq!(before.receive().0.operation, operation::ACCEPT);
        before.send(to_us(operation::DATA), b"echo\0hello");
        assert_eq!(before.receive().1, b"hell");

        crate::record::test::pass(&mut before.device, &mut after.device);
        let (packet, _) = after.receive();
        assert_eq!((packet.operation, packet.from_port, packet.to_port), (operation::RESET, call.from_port, 5555));
        after.send(Head { used: 4, ..to_us(operation::ROOM) }, &[]);
        assert_eq!(after.receive().1, b"o");
        after.send(Head { used: 5, ..to_us(operation::DATA) }, b"you");
        let (packet, data) = after.receive();
        assert_eq!((packet.used, data), (13, b"you".to_vec()));
        assert_eq!(after.device.connections.len(), 1);
    }

    #[test]
    fn a_service_speaks_unasked() {
        let clipboard = Clipboard::new(|_| {});
        let theirs = clipboard.clone();
        let (mut device, _) = Vsock::new(Arc::new(move |_| Some(theirs.channel())));
        let bell: Arc<dyn Bell> = Arc::new(PlainBell::default());
        device.attach(bell.clone());
        let (queues, drivers) = (0..3).map(|_| queue(false)).unzip();
        let mut guest = Guest { device, queues, drivers, bell };
        let hello = Head { from: GUEST, to: HOST, from_port: 9, to_port: SERVICES, kind: STREAM, ..Head::default() };
        let to_us = |operation| Head { operation, ..hello };
        guest.send(to_us(operation::CALL), &[]);
        assert_eq!(guest.receive().0.operation, operation::ACCEPT);
        guest.send(to_us(operation::DATA), b"pipe:clipboard\0");

        // Another thread copies, and the device is woken without the guest doing anything.
        guest.bell.ring();
        guest.bell.wait();
        std::thread::scope(|scope| {
            scope.spawn(|| clipboard.copied_on_pc(Some("x".repeat(TEXT_MOST))));
        });
        guest.bell.wait();
        // The guest has no room yet. It may still talk, and what waits for it does not count against it.
        guest.device.work(&mut guest.queues);
        guest.send(to_us(operation::DATA), b"\x02\0\0\0hi");
        clipboard.copied_on_pc(Some("later".to_string()));
        guest.send(Head { room: 8, ..to_us(operation::ROOM) }, &[]);
        let (packet, data) = guest.receive();
        assert_eq!((packet.operation, &data[..]), (operation::DATA, &b"\0\0\x10\0xxxx"[..]));
        assert_eq!(guest.device.connections.values().next().unwrap().rest.len(), TEXT_MOST - 4, "one message");
    }

    #[test]
    fn nobody_waits_for_ever() {
        let (mut guest, caller) = guest();
        guest.device.patience = Duration::from_millis(50);
        let (mut near, far) = pair();
        caller.call(5555, far);
        assert_eq!(guest.receive().0.operation, operation::CALL);
        assert_eq!(guest.receive().0.operation, operation::RESET, "after a while without an answer");
        assert_eq!(near.read(&mut [0; 1]).unwrap(), 0, "closed");
    }

    #[test]
    fn strangers_are_refused() {
        let (mut guest, caller) = guest();
        let to_us = Head { from: GUEST, to: HOST, from_port: 9, to_port: 5001, kind: STREAM, operation: operation::CALL, ..Head::default() };
        guest.send(to_us, &[]);
        let (packet, _) = guest.receive();
        assert_eq!((packet.operation, packet.from_port, packet.to_port), (operation::RESET, 5001, 9));
        // And when nobody listens in the guest, Windows' side is closed.
        let (mut near, far) = pair();
        caller.call(5555, far);
        let (call, _) = guest.receive();
        guest.send(answer(call, operation::RESET), &[]);
        assert_eq!(near.read(&mut [0]).unwrap(), 0);
    }
}
