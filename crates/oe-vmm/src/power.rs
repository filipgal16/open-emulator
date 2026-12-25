//! How a machine ends: it switches itself off, restarts, or breaks.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::bus::Device;
use crate::record::{Kept, Record};

/// Why the machine is no longer running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// The guest switched it off.
    PowerOff,
    /// The guest asked for a restart.
    Restart,
    /// It was told to stop from outside.
    Stopped,
    /// It was told to write itself down. After that it is [`Saved`](Ending::Saved).
    Save,
    Saved,
    /// It cannot go on.
    Broken(String),
}

/// Ends the machine once, whoever comes first.
#[derive(Clone, Default)]
pub struct Switch(Arc<(Mutex<State>, Condvar)>);

#[derive(Default)]
struct State {
    ending: Option<Ending>,
    /// Why it has gone on when it was last told to write itself down.
    refusal: Option<String>,
}

impl Switch {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until what is asked for is there.
    fn wait_for<T>(&self, mut look: impl FnMut(&State) -> Option<T>) -> T {
        let mut state = self.state();
        loop {
            if let Some(found) = look(&state) {
                return found;
            }
            state = self.0.1.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Ends the machine. Only the first reason counts. But a machine that ends by itself before it is saved cannot go
    /// on any more.
    pub fn end(&self, ending: Ending) {
        let mut state = self.state();
        if state.ending.as_ref().is_none_or(|first| *first == Ending::Save) {
            *state = State { ending: Some(ending), refusal: None };
        }
        self.0.1.notify_all();
    }

    /// Has the machine write itself down and end. Returns only if that does not come about: with the reason if it goes
    /// on instead, and without one if it has ended in another way.
    pub fn save(&self) -> Option<String> {
        self.end(Ending::Save);
        self.wait_for(|state| (state.ending != Some(Ending::Save)).then(|| state.refusal.clone()))
    }

    /// The machine goes on, because it cannot write itself down.
    pub fn go_on(&self, refusal: String) {
        let mut state = self.state();
        if state.ending == Some(Ending::Save) {
            *state = State { ending: None, refusal: Some(refusal) };
        }
        self.0.1.notify_all();
    }

    pub fn ended(&self) -> bool {
        self.state().ending.is_some()
    }

    /// Whether the machine is writing itself down.
    pub fn is_saving(&self) -> bool {
        self.state().ending == Some(Ending::Save)
    }

    /// Waits until the machine has ended.
    pub fn wait(&self) -> Ending {
        self.wait_for(|state| state.ending.clone())
    }
}

/// The ports the ACPI tables name for sleeping and restarting: [`SLEEP`], [`STATUS`] and [`RESTART`].
pub struct PowerPorts(pub Switch);

pub const SLEEP: u16 = 0;
pub const STATUS: u16 = 1;
pub const RESTART: u16 = 2;
pub const PORTS: u16 = 3;
/// What the guest writes to [`RESTART`].
pub const RESTART_VALUE: u8 = 1;
/// The number of the state "switched off", which ACPI calls S5.
pub const OFF: u8 = 5;

/// What a processor finds where a PC's firmware begins. Linux jumps there to restart a machine of our
/// kind, unless it finds another way first.
pub const FIRMWARE: [u8; 9] = {
    let [low, high] = (crate::layout::POWER_PORT + RESTART).to_le_bytes();
    [
        0xBA, low, high, // mov dx, the restart port
        0xB0, RESTART_VALUE, // mov al, the value
        0xEE, // out dx, al
        0xF4, // hlt
        0xEB, 0xFD, // jmp to the hlt
    ]
};

/// There is nothing to remember.
impl Kept for PowerPorts {
    fn keep(&mut self, _: &mut Record) {}
}

impl Device for PowerPorts {
    fn read(&mut self, _: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        // Three bits of state from bit 2 on, and the bit that means "now".
        const NOW: u8 = 1 << 5;
        let value = data[0];
        match offset as u16 {
            SLEEP if value & NOW != 0 && value >> 2 & 7 == OFF => self.0.end(Ending::PowerOff),
            RESTART if value == RESTART_VALUE => self.0.end(Ending::Restart),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_reason_counts() {
        let switch = Switch::default();
        let mut ports = PowerPorts(switch.clone());
        ports.write(u64::from(SLEEP), &[OFF << 2]);
        ports.write(u64::from(RESTART), &[0]);
        assert!(!switch.ended(), "neither of these means now");
        ports.write(u64::from(SLEEP), &[OFF << 2 | 1 << 5]);
        ports.write(u64::from(RESTART), &[RESTART_VALUE]);
        assert_eq!(switch.wait(), Ending::PowerOff);
    }
}
