//! A serial port (National Semiconductor's 16550A), where the kernel writes its first words.

use std::collections::VecDeque;
use std::io::Write;

use crate::bus::Device;
use crate::record::{Kept, Record};

/// Where the port's interrupt goes.
pub type Interrupt = Box<dyn Fn(bool) + Send>;

// Bits of the interrupt enable register, and what the identification register says for each.
const ON_RECEIVED: u8 = 1 << 0;
const ON_EMPTY: u8 = 1 << 1;
const IS_RECEIVED: u8 = 0b0100;
const IS_EMPTY: u8 = 0b0010;
const IS_NOTHING: u8 = 0b0001;
/// Bit of the modem control register that connects the port's output to its own input.
const LOOP: u8 = 1 << 4;
/// Bit of the line control register that shows the speed in place of the first two registers.
const SHOW_SPEED: u8 = 1 << 7;

pub struct Serial {
    output: Box<dyn Write + Send>,
    interrupt: Interrupt,
    received: VecDeque<u8>,
    enabled: u8,
    /// The guest has been told that the port is ready for more.
    told_empty: bool,
    queues_on: bool,
    line: u8,
    modem: u8,
    scratch: u8,
    speed: [u8; 2],
}

impl Serial {
    pub fn new(output: Box<dyn Write + Send>, interrupt: Interrupt) -> Self {
        Self {
            output,
            interrupt,
            received: VecDeque::new(),
            enabled: 0,
            told_empty: true,
            queues_on: false,
            line: 0,
            modem: 0,
            scratch: 0,
            speed: [12, 0],
        }
    }

    /// Types into the guest.
    pub fn receive(&mut self, data: &[u8]) {
        self.received.extend(data);
        self.update();
    }

    /// Why the port wants attention.
    fn reason(&self) -> u8 {
        if self.enabled & ON_RECEIVED != 0 && !self.received.is_empty() {
            IS_RECEIVED
        } else if self.enabled & ON_EMPTY != 0 && !self.told_empty {
            IS_EMPTY
        } else {
            IS_NOTHING
        }
    }

    fn update(&self) {
        (self.interrupt)(self.reason() != IS_NOTHING);
    }

    fn send(&mut self, byte: u8) {
        if self.modem & LOOP != 0 {
            self.received.push_back(byte);
        } else {
            // Nobody to tell if the reader has gone, and the guest must not suffer for it.
            let _ = self.output.write_all(&[byte]);
            if byte == b'\n' {
                let _ = self.output.flush();
            }
        }
        // The byte is gone at once. Lower the wire so that being ready again is a new event.
        self.told_empty = true;
        self.update();
        self.told_empty = false;
        self.update();
    }
}

impl Kept for Serial {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.received, &mut self.enabled, &mut self.told_empty, &mut self.queues_on]);
        record.keep([&mut self.line, &mut self.modem, &mut self.scratch, &mut self.speed]);
    }
}

impl Device for Serial {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let speed = self.line & SHOW_SPEED != 0;
        data.fill(0);
        data[0] = match offset {
            0 | 1 if speed => self.speed[offset as usize],
            0 => {
                let byte = self.received.pop_front().unwrap_or(0);
                self.update();
                byte
            }
            1 => self.enabled,
            2 => {
                let reason = self.reason();
                if reason == IS_EMPTY {
                    self.told_empty = true;
                    self.update();
                }
                reason | if self.queues_on { 0xC0 } else { 0 }
            }
            3 => self.line,
            4 => self.modem,
            // Always ready to send; perhaps something to read.
            5 => 0x60 | u8::from(!self.received.is_empty()),
            // The other side is there and ready. In a loop, the port sees its own signals.
            6 if self.modem & LOOP != 0 => {
                (self.modem & 0b0001) << 5 | (self.modem & 0b0010) << 3 | (self.modem & 0b1100) << 4
            }
            6 => 0xB0,
            _ => self.scratch,
        };
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let value = data[0];
        let speed = self.line & SHOW_SPEED != 0;
        match offset {
            0 | 1 if speed => self.speed[offset as usize] = value,
            0 => self.send(value),
            1 => {
                // Switching the "empty" interrupt on reports at once that the port is empty.
                if value & ON_EMPTY != 0 && self.enabled & ON_EMPTY == 0 {
                    self.told_empty = false;
                }
                self.enabled = value & 0x0F;
                self.update();
            }
            2 => {
                self.queues_on = value & 1 != 0;
                if value & 1 << 1 != 0 {
                    self.received.clear();
                    self.update();
                }
            }
            3 => self.line = value,
            4 => self.modem = value & 0x1F,
            7 => self.scratch = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A port, what it wrote, and every change of its interrupt from down to up.
    fn port() -> (Serial, Log, Arc<Mutex<(bool, u32)>>) {
        let (log, wire) = (Log::default(), Arc::new(Mutex::new((false, 0))));
        let interrupt = wire.clone();
        let set = move |up: bool| {
            let mut wire = interrupt.lock().unwrap();
            *wire = (up, wire.1 + u32::from(up && !wire.0));
        };
        (Serial::new(Box::new(log.clone()), Box::new(set)), log, wire)
    }

    fn read(port: &mut Serial, offset: u64) -> u8 {
        let mut data = [0];
        port.read(offset, &mut data);
        data[0]
    }

    #[test]
    fn what_the_guest_writes_comes_out() {
        let (mut port, log, wire) = port();
        for byte in b"hello" {
            assert_eq!(read(&mut port, 5) & 0x20, 0x20);
            port.write(0, &[*byte]);
        }
        assert_eq!(*log.0.lock().unwrap(), b"hello");
        assert_eq!(*wire.lock().unwrap(), (false, 0), "nobody asked for interrupts");
    }

    #[test]
    fn an_interrupt_for_every_byte_sent() {
        let (mut port, _, wire) = port();
        port.write(1, &[ON_EMPTY]);
        assert_eq!(*wire.lock().unwrap(), (true, 1));
        assert_eq!((read(&mut port, 2), read(&mut port, 2)), (IS_EMPTY, IS_NOTHING), "reading it answers it");
        port.write(0, b"a");
        port.write(0, b"b");
        assert_eq!(*wire.lock().unwrap(), (true, 3));
    }

    #[test]
    fn typing_reaches_the_guest() {
        let (mut port, _, wire) = port();
        port.write(1, &[ON_RECEIVED]);
        port.receive(b"ls");
        assert_eq!((read(&mut port, 2), wire.lock().unwrap().0), (IS_RECEIVED, true));
        assert_eq!([read(&mut port, 0), read(&mut port, 0)], *b"ls");
        assert_eq!((read(&mut port, 5) & 1, wire.lock().unwrap().0), (0, false));
    }

    #[test]
    fn linux_recognises_the_chip() {
        let (mut port, log, _) = port();
        // Linux connects the port to itself and looks at the signals, then at the queues.
        port.write(4, &[LOOP | 0x0A]);
        assert_eq!(read(&mut port, 6) & 0xF0, 0x90);
        port.write(0, &[0x55]);
        assert_eq!(read(&mut port, 0), 0x55);
        assert!(log.0.lock().unwrap().is_empty());
        port.write(2, &[1]);
        assert_eq!(read(&mut port, 2) >> 6, 3);
        port.write(3, &[SHOW_SPEED]);
        port.write(0, &[1]);
        assert_eq!((read(&mut port, 0), read(&mut port, 1)), (1, 0));
    }
}
