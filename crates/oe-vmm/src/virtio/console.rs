//! Consoles (section 5.3 of the standard): lines of text from the guest, on as many ports as it takes.
//!
//! Android writes its log to the second one. What the guest wants to read from them does not exist yet.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::Arc;

use crate::record::{Kept, Record};
use crate::virtio::queue::Queue;
use crate::virtio::{Device, Kind, Settings};

const MANY_PORTS: u64 = 1 << 1;

/// The queues that carry [`Event`]s: to the guest, and from it.
const TO_GUEST: usize = 2;
const FROM_GUEST: usize = 3;

/// What the two sides tell each other about ports.
mod event {
    pub const READY: u16 = 0;
    pub const ADD: u16 = 1;
    pub const PORT_READY: u16 = 3;
    pub const IS_CONSOLE: u16 = 4;
    pub const OPEN: u16 = 6;
}

pub struct Console {
    /// Where the output of each port goes.
    ports: Vec<Box<dyn Write + Send>>,
    /// Events the guest has given us no room for yet.
    waiting: VecDeque<[u8; 8]>,
}

impl Console {
    /// A console for each output: `hvc0`, `hvc1` and so on.
    pub fn new(ports: Vec<Box<dyn Write + Send>>) -> Self {
        Self { ports, waiting: VecDeque::new() }
    }

    fn tell(&mut self, port: u32, event: u16, value: u16) {
        let mut message = [0; 8];
        message[..4].copy_from_slice(&port.to_le_bytes());
        message[4..6].copy_from_slice(&event.to_le_bytes());
        message[6..].copy_from_slice(&value.to_le_bytes());
        self.waiting.push_back(message);
    }

    fn hear(&mut self, message: [u8; 8]) {
        let port = u32::from_le_bytes(message[..4].try_into().expect("four bytes"));
        match u16::from_le_bytes([message[4], message[5]]) {
            event::READY => {
                for port in 0..self.ports.len() as u32 {
                    self.tell(port, event::ADD, 1);
                }
            }
            event::PORT_READY if (port as usize) < self.ports.len() => {
                self.tell(port, event::IS_CONSOLE, 1);
                self.tell(port, event::OPEN, 1);
            }
            _ => {}
        }
    }
}

/// The queue on which the guest sends what it writes to a port. The events' queues lie between those of
/// the first port and the rest.
fn output_queue(port: usize) -> usize {
    if port == 0 { 1 } else { 3 + 2 * port }
}

impl Kept for Console {
    fn keep(&mut self, record: &mut Record) {
        self.waiting.keep(record);
    }
}

impl Device for Console {
    fn kind(&self) -> Kind {
        Kind::Console
    }

    fn features(&self) -> u64 {
        MANY_PORTS
    }

    fn queues(&self) -> Vec<u16> {
        vec![64; 2 + 2 * self.ports.len()]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        // Columns, rows, then the number of ports.
        Arc::new([&[0; 4][..], &(self.ports.len() as u32).to_le_bytes(), &[0; 4]].concat())
    }

    fn start(&mut self, _: u64) {
        self.waiting.clear();
    }

    fn work(&mut self, queues: &mut [Queue]) {
        while let Some(mut chain) = queues[FROM_GUEST].pop() {
            let mut message = [0; 8];
            if chain.read(&mut message) == Ok(8) {
                self.hear(message);
            }
            queues[FROM_GUEST].push(chain);
        }
        queues[FROM_GUEST].signal();

        while !self.waiting.is_empty()
            && let Some(mut chain) = queues[TO_GUEST].pop()
        {
            let message = self.waiting.pop_front().expect("checked just above");
            let _ = chain.write(&message);
            queues[TO_GUEST].push(chain);
        }
        queues[TO_GUEST].signal();

        for (port, output) in self.ports.iter_mut().enumerate() {
            let queue = &mut queues[output_queue(port)];
            let mut text = [0; 4096];
            while let Some(mut chain) = queue.pop() {
                while let Ok(size @ 1..) = chain.read(&mut text) {
                    // Whoever listened may have gone. The guest must not notice.
                    let _ = output.write_all(&text[..size]);
                }
                queue.push(chain);
            }
            let _ = output.flush();
            queue.signal();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::virtio::queue::tests::queue;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn ports_introduce_themselves_and_carry_text() {
        let (first, second) = (Shared::default(), Shared::default());
        let mut console = Console::new(vec![Box::new(first.clone()), Box::new(second.clone())]);
        let (mut queues, mut drivers): (Vec<_>, Vec<_>) = (0..console.queues().len()).map(|_| queue(false)).unzip();
        assert_eq!(queues.len(), 6);
        let message = |port: u8, event: u16, value: u8| [port, 0, 0, 0, event as u8, 0, value, 0];

        drivers[FROM_GUEST].offer(&[&message(0, event::READY, 1)], &[]);
        console.work(&mut queues);
        assert_eq!(drivers[FROM_GUEST].finished(), Some(0));
        // There was no room for the answer; now there is.
        for expected in [message(0, event::ADD, 1), message(1, event::ADD, 1)] {
            drivers[TO_GUEST].offer(&[], &[32]);
            console.work(&mut queues);
            assert_eq!((drivers[TO_GUEST].finished(), drivers[TO_GUEST].piece(0, 8)), (Some(8), expected.to_vec()));
        }
        drivers[FROM_GUEST].offer(&[&message(1, event::PORT_READY, 1)], &[]);
        for expected in [message(1, event::IS_CONSOLE, 1), message(1, event::OPEN, 1)] {
            drivers[TO_GUEST].offer(&[], &[32]);
            console.work(&mut queues);
            assert_eq!(drivers[TO_GUEST].piece(0, 8), expected);
        }

        drivers[1].offer(&[b"one"], &[]);
        drivers[5].offer(&[b"tw", b"o"], &[]);
        console.work(&mut queues);
        assert_eq!((&first.0.lock().unwrap()[..], &second.0.lock().unwrap()[..]), (&b"one"[..], &b"two"[..]));
    }
}
