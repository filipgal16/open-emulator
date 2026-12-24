//! Orders from another program while the machine runs: fingers, keys, questions. Each is a line of text.
//!
//! | Order | What it does |
//! |---|---|
//! | `touch 0 540 960 512 1 40 80 0` | for each finger its number, its place, and how hard it presses; zero lifts it |
//! | `key GoHome` | presses the key with this name |
//! | `type a line\nand another` | types a text; `\n` is a new line, and `\\` a backslash |
//! | `state` | answers `open-vmm 1`, the number of this process, and the port for adb or 0 |
//! | `stop` | ends the machine at once, like a pulled plug |
//!
//! Only `state` has an answer.

use std::io::{BufRead, BufReader, Read, Result, Write};
use std::sync::{Arc, Mutex};

use crate::bus::lock;
use crate::power::{Ending, Switch};
use crate::virtio::input::{Finger, Keys, Touch};

/// What `state` answers first. The number changes with the orders, because the program that asks may be newer
/// than this one.
const GREETING: &str = "open-vmm 1";

/// Carries out orders.
#[derive(Clone)]
pub struct Control {
    pub touch: Arc<Mutex<Touch>>,
    pub keys: Arc<Keys>,
    pub adb_port: Option<u16>,
    pub switch: Switch,
}

impl Control {
    /// Does what a caller says until it hangs up. Fingers it has left on the screen are lifted then.
    pub fn serve(&self, caller: impl Read + Write) {
        let mut down = Vec::new();
        let _ = self.obey(caller, &mut down);
        let lifted: Vec<Finger> = down.into_iter().map(|id| Finger { id, x: 0, y: 0, pressure: 0 }).collect();
        lock(&self.touch).touch(&lifted);
    }

    fn obey(&self, caller: impl Read + Write, down: &mut Vec<i32>) -> Result<()> {
        let mut caller = BufReader::new(caller);
        let mut line = String::new();
        while caller.read_line(&mut line)? > 0 {
            let order = line.trim_end_matches(['\r', '\n']);
            let (word, rest) = order.split_once(' ').unwrap_or((order, ""));
            let understood = match word {
                "touch" => fingers(rest).map(|fingers| {
                    down.retain(|id| fingers.iter().all(|finger| finger.id != *id));
                    down.extend(fingers.iter().filter(|finger| finger.pressure > 0).map(|finger| finger.id));
                    lock(&self.touch).touch(&fingers);
                }),
                "key" => self.keys.press(rest).then_some(()),
                "type" => {
                    self.keys.write(&unescaped(rest));
                    Some(())
                }
                "state" => {
                    let answer = format!("{GREETING} {} {}\n", std::process::id(), self.adb_port.unwrap_or(0));
                    Some(caller.get_mut().write_all(answer.as_bytes())?)
                }
                "stop" => {
                    self.switch.end(Ending::Stopped);
                    Some(())
                }
                _ => None,
            };
            if understood.is_none() {
                eprintln!("open-vmm: there is no order {order:?}");
            }
            line.clear();
        }
        Ok(())
    }
}

/// Reads the fingers of a `touch`: four numbers for each.
fn fingers(text: &str) -> Option<Vec<Finger>> {
    let numbers: Vec<i32> = text.split(' ').map(|number| number.parse().ok()).collect::<Option<_>>()?;
    let fingers = numbers.chunks(4).map(|finger| {
        let &[id, x, y, pressure] = finger else { return None };
        // A finger that is dragged beyond the edge stays at the edge.
        let [x, y, pressure] = [x, y, pressure].map(|number| number.max(0) as u32);
        Some(Finger { id, x, y, pressure })
    });
    fingers.collect()
}

fn unescaped(text: &str) -> String {
    let mut characters = text.chars();
    std::iter::from_fn(|| match characters.next()? {
        '\\' => characters.next().map(|character| if character == 'n' { '\n' } else { character }),
        character => Some(character),
    })
    .collect()
}

/// Serves every caller, until the program ends.
#[cfg(windows)]
pub fn listen(mut listener: oe_win::pipe::Listener, control: Control) -> Result<()> {
    let start = |name: &str| std::thread::Builder::new().name(name.to_string());
    start("control").spawn(move || {
        loop {
            // A caller that is gone already is no reason to stop listening.
            let Ok(caller) = listener.accept() else { continue };
            let control = control.clone();
            let _ = start("caller").spawn(move || control.serve(caller));
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::virtio::input::{Input, keyboard, touch_screen};

    /// Somebody who has said all of this already, and what they hear.
    struct Caller(Cursor<Vec<u8>>, Vec<u8>);

    impl Read for Caller {
        fn read(&mut self, data: &mut [u8]) -> Result<usize> {
            self.0.read(data)
        }
    }

    impl Write for Caller {
        fn write(&mut self, data: &[u8]) -> Result<usize> {
            self.1.write(data)
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn machine() -> (Control, Input, Input) {
        let ((screen, touch), (keyboard, keys)) = (touch_screen(100, 200), keyboard());
        let control = Control { touch: Arc::new(Mutex::new(touch)), keys: Arc::new(keys), adb_port: Some(5555), switch: Switch::default() };
        (control, screen, keyboard)
    }

    fn say(control: &Control, orders: &str) -> String {
        let mut caller = Caller(Cursor::new(orders.as_bytes().to_vec()), Vec::new());
        control.serve(&mut caller);
        String::from_utf8(caller.1).unwrap()
    }

    #[test]
    fn orders_reach_their_devices() {
        let (control, screen, keyboard) = machine();
        assert_eq!(say(&control, "touch 3 10 20 512 4 -5 7 1\r\ntouch 3 0 0 0 4 0 0 0\n"), "");
        let places: Vec<_> = screen.events().into_iter().filter(|event| matches!(event.1, 0x35 | 0x36)).map(|event| event.2).collect();
        assert_eq!(places, [10, 20, 0, 7]);
        say(&control, "key GoBack\ntype a\\nb\\\\\n");
        let pressed: Vec<_> = keyboard.events().into_iter().filter(|event| event.2 == 1).map(|event| event.1).collect();
        assert_eq!(pressed, [158, 30, 28, 48, 43]);
        assert_eq!(say(&control, "state\nstate"), format!("open-vmm 1 {} 5555\n", std::process::id()).repeat(2));
        assert!(!control.switch.ended());
        say(&control, "stop\n");
        assert_eq!(control.switch.wait(), Ending::Stopped);
    }

    #[test]
    fn nonsense_does_nothing() {
        let (control, screen, keyboard) = machine();
        assert_eq!(say(&control, "touch\ntouch 1 2 3\ntouch 1 2 3 x\ntouch 1 2 3 99999999999\nkey\nkey F99\n\nhello\ntype \\\n"), "");
        assert_eq!((screen.events().len(), keyboard.events().len()), (0, 0));
        let mut noise = Caller(Cursor::new(vec![0xFF; 100]), Vec::new());
        control.serve(&mut noise);
    }

    #[test]
    fn fingers_do_not_stay_when_their_caller_goes() {
        const LIFTED: (u16, u16, u32) = (3, 0x39, u32::MAX);
        let (control, screen, _) = machine();
        say(&control, "touch 1 10 10 1 2 20 20 1\ntouch 1 0 0 0\n");
        assert_eq!(screen.events().iter().filter(|event| **event == LIFTED).count(), 2);
        // Another caller's fingers are not its business.
        lock(&control.touch).touch(&[Finger { id: 7, x: 1, y: 1, pressure: 1 }]);
        say(&control, "state\n");
        assert!(!screen.events().contains(&LIFTED));
    }
}
