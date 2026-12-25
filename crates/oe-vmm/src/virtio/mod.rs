//! `virtio`: devices made for virtual machines, which work through shared memory instead of registers.
//!
//! The standard is OASIS "Virtual I/O Device (VIRTIO) Version 1.2". A device here is a [`Device`]: it says
//! what it is, and does its [`work`](Device::work) on a thread of its own whenever its [`Bell`] rings.
//! [`pci`] is how the guest finds it and sets it up, [`queue`] is the shared memory.

pub mod blk;
pub mod console;
pub mod input;
pub mod net;
pub mod pci;
pub mod queue;
pub mod rng;
pub mod sound;
pub mod vsock;
pub mod wifi;

use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::record::Kept;
use queue::Queue;

/// What a device tells the guest about itself, beyond what all have in common. The guest's processors
/// read it while the device works.
pub trait Settings: Send + Sync {
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(&self, _offset: u64, _data: &[u8]) {}
}

/// Settings that never change.
impl Settings for Vec<u8> {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for (at, byte) in (offset as usize..).zip(data) {
            *byte = self.get(at).copied().unwrap_or(0);
        }
    }
}

/// The kinds of device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Network,
    Disk,
    Console,
    Random,
    Input,
    Vsock,
    Wifi,
    Sound,
}

impl Kind {
    fn number(self) -> u16 {
        match self {
            Self::Network => 1,
            Self::Disk => 2,
            Self::Console => 3,
            Self::Random => 4,
            Self::Input => 18,
            Self::Vsock => 19,
            Self::Wifi => 29,
            Self::Sound => 25,
        }
    }

    fn class(self) -> u32 {
        match self {
            Self::Network => 0x02_0000,
            Self::Wifi => 0x02_8000,
            Self::Disk => 0x01_0000,
            Self::Console => 0x07_8000,
            Self::Random => 0x10_0000,
            Self::Input => 0x09_8000,
            Self::Vsock => 0x07_8000,
            Self::Sound => 0x04_0100,
        }
    }
}

/// A virtio device.
///
/// It hands requests back in the order in which it took them. So nothing about those it still has needs to be
/// [kept](Kept): after the machine was saved, it takes them again. Everything else is kept once the device has
/// [started](Device::start).
pub trait Device: Kept + Send {
    fn kind(&self) -> Kind;
    /// The optional features it has. The guest picks the ones it knows.
    fn features(&self) -> u64;
    /// The length of each of its queues, at most.
    fn queues(&self) -> Vec<u16>;
    fn settings(&self) -> Arc<dyn Settings>;
    /// Gives the device the bell that wakes its thread, for work that comes from outside the guest.
    fn attach(&mut self, _bell: Arc<dyn Bell>) {}
    /// The guest has set the device up, with these features. Also after a reset.
    fn start(&mut self, _features: u64) {}
    /// The guest has reset the device, or not set it up yet: whatever runs for it has to end.
    fn stop(&mut self) {}
    /// Does everything there is to do in the queues. Called after every ring of the bell; a ring may
    /// come without work.
    fn work(&mut self, queues: &mut [Queue]);
}

/// Wakes a device's thread.
pub trait Bell: Send + Sync {
    fn ring(&self);
    /// Returns after a ring. Rings that come while nobody waits count as one.
    fn wait(&self);
}

/// A bell for everything that is not rung by the hypervisor.
#[derive(Default)]
pub struct PlainBell(Mutex<bool>, Condvar);

impl Bell for PlainBell {
    fn ring(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.1.notify_one();
    }

    fn wait(&self) {
        let rung = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *self.1.wait_while(rung, |rung| !*rung).unwrap_or_else(PoisonError::into_inner) = false;
    }
}
