//! One TCP connection of the guest, and the connection of Windows that stands for it.
//!
//! To the guest we are the other side: we take its segments, confirm them, and send ours. The way to it is
//! a queue in memory that loses nothing, so this needs no congestion control. The guest itself may still
//! throw a segment away when it is short of memory. So what it has not confirmed is kept, and sent again.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::time::{Duration, Instant};

use crate::net::packet::{ACK, FIN, PSH, RST, SYN, Segment};

/// How much of either direction is kept here at most.
const ROOM: usize = 1 << 20;
/// Our windows count in units of 1 << 7 bytes.
const SCALE: u8 = 7;
/// The most data in one segment. The guest's network card cuts it into pieces of the usual size.
const SEGMENT: usize = 60 << 10;
/// And the most pieces of the size the guest takes that one segment may make. A card that cuts it here
/// needs a buffer of the guest's for each, all at once.
const PIECES_MOST: usize = 64;
/// How long to wait for a confirmation, at first and at most, and how often to try.
const PATIENCE: Duration = Duration::from_millis(500);
const PATIENCE_MOST: Duration = Duration::from_secs(30);
const TRIES: u32 = 8;

/// The connection on Windows' side.
pub trait Stream: Read + Write {
    /// Whether it is connected by now, or why it never will be.
    fn is_connected(&mut self) -> std::io::Result<bool>;
    fn shutdown(&mut self, how: Shutdown) -> std::io::Result<()>;
}

/// Where segments to the guest go. The data comes in two pieces.
pub trait Link {
    /// Says no when the guest has no room for a packet now.
    fn send(&mut self, segment: &Segment<'_>, data: [&[u8]; 2]) -> bool;
}

/// Whether a connection is to be kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Keep,
    /// There is more to do, but others should have their turn first, or the guest has to make room.
    Again,
    Forget,
}

pub struct Connection<S> {
    pub stream: S,
    guest_port: u16,
    port: u16,
    /// The number the guest began with.
    first: u32,
    connected: bool,
    /// The guest's first segment has been answered.
    opened: bool,

    /// What the guest sent and Windows has not taken yet, and the number of the next byte to come.
    from_guest: VecDeque<u8>,
    expected: u32,
    guest_is_done: bool,
    told_windows: bool,
    /// The window the guest knows of, and whether it waits for a confirmation.
    offered: usize,
    owes: bool,

    /// What is for the guest: the front is the first byte it has not confirmed, which has this number.
    to_guest: VecDeque<u8>,
    confirmed: u32,
    /// How much of it is on its way, counting the end of the stream as one byte.
    under_way: usize,
    windows_is_done: bool,
    /// The guest has confirmed even the end.
    end_is_confirmed: bool,
    window: usize,
    scale: Option<u8>,
    largest: u16,
    repeated: u32,
    /// When to send again what is under way.
    again_at: Option<Instant>,
    tries: u32,
}

impl<S: Stream> Connection<S> {
    /// Answers the guest's first segment, once `stream` is connected. `start` is the number of our first
    /// byte.
    pub fn new(stream: S, first: &Segment<'_>, start: u32) -> Self {
        Self {
            stream,
            guest_port: first.from,
            port: first.to,
            first: first.sequence,
            connected: false,
            opened: false,
            from_guest: VecDeque::new(),
            expected: first.sequence.wrapping_add(1),
            guest_is_done: false,
            told_windows: false,
            offered: 0,
            owes: false,
            to_guest: VecDeque::new(),
            confirmed: start,
            under_way: 0,
            windows_is_done: false,
            end_is_confirmed: false,
            window: usize::from(first.window),
            scale: first.scale,
            largest: first.largest.unwrap_or(536),
            repeated: 0,
            again_at: None,
            tries: 0,
        }
    }

    /// The largest segment on the guest's side.
    pub fn largest(&self) -> u16 {
        self.largest
    }

    /// Whether this is the segment that opened this connection, repeated, and not one that opens another.
    pub fn began_with(&self, segment: &Segment<'_>) -> bool {
        self.first == segment.sequence
    }

    /// Whether the guest has an answer to its first segment, or gets it soon. Until then it repeats that one.
    pub fn is_open(&self) -> bool {
        self.opened
    }

    pub fn again_at(&self) -> Option<Instant> {
        self.again_at
    }

    /// Whether we would take what Windows has for us: there is more to come, and room for it.
    pub fn wants_to_read(&self) -> bool {
        self.connected && !self.windows_is_done && self.to_guest.len() < ROOM
    }

    /// Whether something waits until Windows has room for it, or is connected.
    pub fn wants_to_write(&self) -> bool {
        !self.connected || !self.from_guest.is_empty()
    }

    /// Takes a segment from the guest. The connection is over when this says no.
    pub fn receive(&mut self, segment: &Segment<'_>, now: Instant) -> bool {
        if segment.flags & RST != 0 {
            return false;
        }
        if !self.opened {
            // The guest repeats its first segment because Windows takes its time.
            return true;
        }
        if segment.flags & SYN != 0 {
            // Our answer to it got lost. Give it again.
            self.confirmed = self.confirmed.wrapping_sub(1);
            (self.opened, self.under_way) = (false, 0);
            return true;
        }
        if segment.flags & ACK != 0 {
            self.confirm(segment, now);
        }
        // How much of this segment came before.
        let known = self.expected.wrapping_sub(segment.sequence);
        let end = segment.data.len() as u32 + u32::from(segment.flags & FIN != 0);
        if end == 0 {
            // A guest that asks whether we are still there gets an answer.
            self.owes |= known == 1;
            return true;
        }
        self.owes = true;
        // A segment from the future means that one is missing, and the answer tells the guest which.
        if known >= 1 << 31 || known > end {
            return true;
        }
        let new = segment.data.get(known as usize..).unwrap_or_default();
        let taken = new.len().min(ROOM - self.from_guest.len());
        self.from_guest.extend(&new[..taken]);
        self.expected = self.expected.wrapping_add(taken as u32);
        if segment.flags & FIN != 0 && taken == new.len() && !self.guest_is_done {
            self.expected = self.expected.wrapping_add(1);
            self.guest_is_done = true;
        }
        true
    }

    fn confirm(&mut self, segment: &Segment<'_>, now: Instant) {
        let window = usize::from(segment.window) << self.scale.unwrap_or(0);
        let count = segment.acknowledged.wrapping_sub(self.confirmed) as usize;
        if count == 0 {
            // The same confirmation again and again means that something after it got lost.
            if self.under_way > 0 && segment.data.is_empty() && window == self.window && segment.flags & FIN == 0 {
                self.repeated += 1;
                if self.repeated == 3 {
                    self.under_way = 0;
                }
            }
        } else if count <= self.under_way {
            self.end_is_confirmed |= count > self.to_guest.len();
            self.to_guest.drain(..count.min(self.to_guest.len()));
            self.confirmed = segment.acknowledged;
            self.under_way -= count;
            (self.repeated, self.tries) = (0, 0);
            self.again_at = (self.under_way > 0).then(|| now + PATIENCE);
        }
        self.window = window;
        if window == 0 {
            // It is alive, just busy.
            self.tries = 0;
        }
    }

    /// Moves everything that can move, in both directions.
    pub fn work(&mut self, link: &mut impl Link, buffer: &mut [u8], now: Instant) -> Next {
        if !self.connected {
            match self.stream.is_connected() {
                Ok(true) => self.connected = true,
                Ok(false) => return Next::Keep,
                Err(_) => return self.refuse(link),
            }
        }
        if !self.opened {
            // The answer to the first segment. It counts as one byte, like the end.
            let largest = Some(self.largest);
            let answer = Segment { flags: SYN | ACK, window: 0xFFFF, largest, scale: self.scale.map(|_| SCALE), ..self.segment() };
            if !link.send(&answer, [&[], &[]]) {
                return Next::Again;
            }
            self.confirmed = self.confirmed.wrapping_add(1);
            // This one cannot show a larger window than 64 KB. The next will, and until then that is plenty.
            (self.opened, self.offered) = (true, ROOM);
        }
        let mut ask = false;
        if self.again_at.is_some_and(|at| at <= now) {
            self.tries += 1;
            if self.tries > TRIES {
                return self.refuse(link);
            }
            self.under_way = 0;
            self.again_at = None;
            ask = true;
        }
        if self.pass_on().is_err() {
            return self.refuse(link);
        }
        let more = match self.fetch(buffer) {
            Ok(more) => more,
            Err(_) => return self.refuse(link),
        };
        let sent_all = self.send(link, ask, now);
        let window = self.free_window();
        // Tell the guest about new room when it counts, not for every byte.
        if (self.owes || window >= self.offered + ROOM / 4) && !self.acknowledge(link, window) {
            return Next::Again;
        }
        if self.told_windows && self.end_is_confirmed {
            return Next::Forget;
        }
        if more || !sent_all { Next::Again } else { Next::Keep }
    }

    /// Hands what the guest sent to Windows.
    fn pass_on(&mut self) -> std::io::Result<()> {
        while !self.from_guest.is_empty() {
            match self.stream.write(self.from_guest.as_slices().0) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(size) => drop(self.from_guest.drain(..size)),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        if self.guest_is_done && !self.told_windows {
            self.told_windows = true;
            // Windows may have closed the connection altogether, which is as good.
            let _ = self.stream.shutdown(Shutdown::Write);
        }
        Ok(())
    }

    /// Takes from Windows what there is room for. Says whether there may be more.
    fn fetch(&mut self, buffer: &mut [u8]) -> std::io::Result<bool> {
        if !self.wants_to_read() {
            return Ok(false);
        }
        let size = buffer.len().min(ROOM - self.to_guest.len());
        match self.stream.read(&mut buffer[..size]) {
            Ok(0) => self.windows_is_done = true,
            Ok(size) => {
                self.to_guest.extend(&buffer[..size]);
                return Ok(true);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => return Ok(true),
            Err(error) => return Err(error),
        }
        Ok(false)
    }

    /// Sends what the guest's window allows, and with `ask` at least one byte, to learn whether the window
    /// is still shut. Says no when the guest has to make room for packets first.
    fn send(&mut self, link: &mut impl Link, ask: bool, now: Instant) -> bool {
        let most = SEGMENT.min(PIECES_MOST * usize::from(self.largest.max(1)));
        loop {
            let allowed = self.window.max(usize::from(ask));
            let left = self.to_guest.len().saturating_sub(self.under_way);
            let size = left.min(allowed.saturating_sub(self.under_way)).min(most);
            let is_end =
                self.windows_is_done && !self.end_is_confirmed && size == left && self.under_way <= self.to_guest.len();
            if size == 0 && !is_end {
                // With the window shut and nothing under way, nobody would ever speak again if the
                // guest's word about a new window got lost. So we ask.
                if left > 0 && self.under_way == 0 && self.again_at.is_none() {
                    self.again_at = Some(now + PATIENCE);
                }
                return true;
            }
            let window = self.free_window();
            let segment = Segment {
                sequence: self.confirmed.wrapping_add(self.under_way as u32),
                flags: ACK | if size == left { PSH } else { 0 } | if is_end { FIN } else { 0 },
                window: self.shown(window),
                ..self.segment()
            };
            if !link.send(&segment, pieces(&self.to_guest, self.under_way, size)) {
                return false;
            }
            (self.offered, self.owes) = (window, false);
            self.under_way += size + usize::from(is_end);
            if self.again_at.is_none() {
                self.again_at = Some(now + (PATIENCE * 2u32.pow(self.tries)).min(PATIENCE_MOST));
            }
        }
    }

    fn acknowledge(&mut self, link: &mut impl Link, window: usize) -> bool {
        let segment = Segment {
            sequence: self.confirmed.wrapping_add(self.under_way as u32),
            flags: ACK,
            window: self.shown(window),
            ..self.segment()
        };
        let sent = link.send(&segment, [&[], &[]]);
        if sent {
            (self.offered, self.owes) = (window, false);
        }
        sent
    }

    /// Ends the connection at once, as Windows did.
    fn refuse(&mut self, link: &mut impl Link) -> Next {
        let sequence = self.confirmed.wrapping_add(self.under_way as u32);
        let segment = Segment { sequence, flags: RST | ACK, ..self.segment() };
        if link.send(&segment, [&[], &[]]) { Next::Forget } else { Next::Again }
    }

    fn free_window(&self) -> usize {
        ROOM - self.from_guest.len()
    }

    /// A window as the segment's 16 bits show it.
    fn shown(&self, window: usize) -> u16 {
        let scale = if self.scale.is_some() { SCALE } else { 0 };
        (window >> scale).min(0xFFFF) as u16
    }

    fn segment(&self) -> Segment<'static> {
        Segment { from: self.port, to: self.guest_port, sequence: self.confirmed, acknowledged: self.expected, ..Segment::default() }
    }
}

/// `size` bytes from `start` on, in the two pieces in which they lie.
fn pieces(data: &VecDeque<u8>, start: usize, size: usize) -> [&[u8]; 2] {
    let (first, second) = data.as_slices();
    let end = start + size;
    let split = first.len();
    [&first[start.min(split)..end.min(split)], &second[start.saturating_sub(split)..end.saturating_sub(split)]]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows' side: what it has for us, what it got, and how it behaves.
    #[derive(Default)]
    struct Fake {
        incoming: VecDeque<u8>,
        closed: bool,
        got: Vec<u8>,
        /// How much it takes before it says "not now".
        takes: usize,
        heard_the_end: bool,
        refuses: bool,
    }

    impl Read for Fake {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.incoming.is_empty() && !self.closed { Err(ErrorKind::WouldBlock.into()) } else { self.incoming.read(buffer) }
        }
    }

    impl Write for Fake {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let size = data.len().min(self.takes);
            if size == 0 {
                return Err(ErrorKind::WouldBlock.into());
            }
            self.takes -= size;
            self.got.extend(&data[..size]);
            Ok(size)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Stream for Fake {
        fn is_connected(&mut self) -> std::io::Result<bool> {
            if self.refuses { Err(ErrorKind::ConnectionRefused.into()) } else { Ok(true) }
        }
        fn shutdown(&mut self, _: Shutdown) -> std::io::Result<()> {
            self.heard_the_end = true;
            Ok(())
        }
    }

    /// The guest's side: every segment that reached it.
    #[derive(Default)]
    struct Guest(Vec<(Segment<'static>, Vec<u8>)>);

    impl Link for Guest {
        fn send(&mut self, segment: &Segment<'_>, data: [&[u8]; 2]) -> bool {
            self.0.push((Segment { data: &[], ..*segment }, data.concat()));
            true
        }
    }

    struct Test {
        connection: Connection<Fake>,
        now: Instant,
        next: Next,
    }

    impl Test {
        /// A connection the guest has opened, with number 1000 of the guest's and 500 of ours next.
        fn open() -> Self {
            let first = Segment { from: 4000, to: 80, sequence: 999, flags: SYN, window: 100, largest: Some(1460), scale: Some(2), ..Segment::default() };
            let stream = Fake { takes: usize::MAX, ..Fake::default() };
            let mut test = Self { connection: Connection::new(stream, &first, 499), now: Instant::now(), next: Next::Keep };
            let answer = test.work();
            assert_eq!(answer.len(), 1);
            let (answer, _) = &answer[0];
            assert_eq!((answer.flags, answer.sequence, answer.acknowledged, answer.scale), (SYN | ACK, 499, 1000, Some(7)));
            assert!(test.hear(Segment { acknowledged: 500, window: 25, ..guest(1000) }).is_empty());
            test
        }

        fn work(&mut self) -> Vec<(Segment<'static>, Vec<u8>)> {
            let mut guest = Guest::default();
            loop {
                self.next = self.connection.work(&mut guest, &mut [0; 1000], self.now);
                if self.next != Next::Again {
                    return guest.0;
                }
            }
        }

        fn hear(&mut self, segment: Segment<'_>) -> Vec<(Segment<'static>, Vec<u8>)> {
            assert!(self.connection.receive(&segment, self.now));
            self.work()
        }
    }

    /// A segment of the guest's with a window of 25 << 2 = 100 bytes.
    fn guest(sequence: u32) -> Segment<'static> {
        Segment { from: 4000, to: 80, sequence, acknowledged: 500, flags: ACK, window: 25, ..Segment::default() }
    }

    #[test]
    fn data_goes_both_ways_and_both_say_goodbye() {
        let mut test = Test::open();
        let answer = test.hear(Segment { data: b"question", ..guest(1000) });
        assert_eq!(test.connection.stream.got, b"question");
        assert_eq!((answer.len(), answer[0].0.acknowledged, answer[0].0.flags), (1, 1008, ACK));
        // The same again, with a bit more: only what is new counts.
        test.hear(Segment { data: b"question!", ..guest(1000) });
        assert_eq!(test.connection.stream.got, b"question!");

        test.connection.stream.incoming.extend(b"answer");
        test.connection.stream.closed = true;
        let answer = test.work();
        let (segment, data) = answer.last().unwrap();
        assert_eq!((segment.flags, &answer.iter().flat_map(|(_, data)| data.clone()).collect::<Vec<_>>()[..]), (ACK | PSH | FIN, &b"answer"[..]));
        let end = segment.sequence + data.len() as u32 + 1;
        assert_eq!(end, 507);
        assert!(test.hear(Segment { acknowledged: 507, ..guest(1009) }).is_empty());
        assert_eq!(test.next, Next::Keep, "the guest may still talk");
        let answer = test.hear(Segment { acknowledged: 507, flags: ACK | FIN, data: b"bye", ..guest(1009) });
        assert_eq!((answer.len(), answer[0].0.acknowledged, answer[0].0.sequence), (1, 1013, 507));
        assert_eq!((test.next, test.connection.stream.heard_the_end), (Next::Forget, true));
        assert_eq!(test.connection.stream.got, b"question!bye");
    }

    #[test]
    fn what_the_guest_lost_is_sent_again() {
        let mut test = Test::open();
        test.connection.stream.incoming.extend([1; 60]);
        assert_eq!(test.work()[0].1.len(), 60);
        assert!(test.work().is_empty(), "there is time");
        test.now += PATIENCE;
        let again = test.work();
        assert_eq!((again.len(), again[0].0.sequence, again[0].1.len()), (1, 500, 60));
        // Part of it arrived. Three times the same confirmation: the rest did not.
        assert!(test.hear(Segment { acknowledged: 520, ..guest(1000) }).is_empty());
        assert!(test.hear(Segment { acknowledged: 520, ..guest(1000) }).is_empty());
        assert!(test.hear(Segment { acknowledged: 520, ..guest(1000) }).is_empty());
        let again = test.hear(Segment { acknowledged: 520, ..guest(1000) });
        assert_eq!((again[0].0.sequence, again[0].1.len()), (520, 40));
        assert!(test.hear(Segment { acknowledged: 560, ..guest(1000) }).is_empty());
        assert_eq!(test.connection.again_at(), None);

        // A guest that never answers is given up.
        test.connection.stream.incoming.extend([2; 5]);
        let mut rounds = 0;
        while test.next != Next::Forget {
            test.work();
            test.now += PATIENCE_MOST;
            rounds += 1;
        }
        assert_eq!(rounds, TRIES + 2);
    }

    #[test]
    fn windows_are_respected_on_both_sides() {
        let mut test = Test::open();
        test.connection.stream.incoming.extend([1; 250]);
        let sent = test.work();
        assert_eq!(sent.iter().map(|(_, data)| data.len()).sum::<usize>(), 100);
        let sent = test.hear(Segment { acknowledged: 600, window: 0, ..guest(1000) });
        assert!(sent.is_empty());
        // Shut for as long as it likes. Now and then we ask with one byte.
        for _ in 0..3 * TRIES {
            test.now += PATIENCE_MOST;
            let asked = test.work();
            assert_eq!((asked.len(), asked[0].1.len()), (1, 1));
            test.hear(Segment { acknowledged: 600, window: 0, ..guest(1000) });
        }
        let sent = test.hear(Segment { acknowledged: 601, ..guest(1000) });
        assert_eq!(sent.iter().map(|(_, data)| data.len()).sum::<usize>(), 100);

        // The other way: Windows takes nothing, so our window shrinks to nothing, and opens again.
        let mut test = Test::open();
        test.connection.stream.takes = 0;
        let (piece, mut number) = (vec![7; 1 << 16], 1000);
        for _ in 0..16 {
            test.hear(Segment { data: &piece, ..guest(number) });
            number += 1 << 16;
        }
        let answer = test.hear(Segment { data: b"too much", ..guest(number) });
        assert_eq!((answer[0].0.window, answer[0].0.acknowledged), (0, number));
        test.connection.stream.takes = usize::MAX;
        let answer = test.work();
        assert_eq!((answer.len(), usize::from(answer[0].0.window) << SCALE), (1, ROOM));
        test.hear(Segment { data: b"too much", ..guest(number) });
        assert_eq!(test.connection.stream.got.len(), ROOM + 8);
    }

    #[test]
    fn one_send_makes_no_more_pieces_than_a_card_has_buffers_for() {
        let mut test = Test::open();
        test.connection.largest = 10;
        test.connection.window = 2000;
        test.connection.stream.incoming.extend([1; 1000]);
        let sizes: Vec<_> = test.work().iter().map(|(_, data)| data.len()).collect();
        assert_eq!(sizes, [10 * PIECES_MOST, 1000 - 10 * PIECES_MOST]);
    }

    #[test]
    fn a_refusal_reaches_the_guest() {
        let first = Segment { from: 4000, to: 80, sequence: 999, flags: SYN, window: 100, ..Segment::default() };
        let mut connection = Connection::new(Fake { refuses: true, ..Fake::default() }, &first, 499);
        let mut sent = Guest::default();
        assert_eq!(connection.work(&mut sent, &mut [0; 10], Instant::now()), Next::Forget);
        assert_eq!((sent.0[0].0.flags, sent.0[0].0.acknowledged), (RST | ACK, 1000));
        assert!(!Test::open().connection.receive(&Segment { flags: RST, ..guest(1000) }, Instant::now()));
    }
}
