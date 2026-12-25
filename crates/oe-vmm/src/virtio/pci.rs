//! How a virtio device looks on the PCI bus: the registers through which the guest sets it up, and the
//! interrupt messages it sends ("MSI-X").
//!
//! The registers are touched while the guest starts. After that, work goes through the queues, and only
//! the bell is left: writing to the [bell addresses](Transport::bells).

use std::sync::{Arc, Mutex};

use crate::bus::{self, Shared, lock};
use crate::ioapic::{Message, Processors};
use crate::memory::GuestMemory;
use crate::pci::{Config, Function, Identity};
use crate::record::{Kept, Record};
use crate::virtio::queue::{Place, Queue};
use crate::virtio::{Bell, Device, Settings};

/// How much of the address space a device takes.
pub const SIZE: u32 = 0x8000;

// The parts of it.
const COMMON: u64 = 0x0000;
const STATUS_READ: u64 = 0x1000;
const SETTINGS: u64 = 0x2000;
const BELLS: u64 = 0x3000;
const BELL_STRIDE: u32 = 4;
const VECTORS: u64 = 0x4000;
const PENDING: u64 = 0x5000;

/// Features every device here has: the modern standard, tables of descriptors, and event indices.
const INDIRECT: u64 = 1 << 28;
const EVENT_INDEX: u64 = 1 << 29;
const VERSION_1: u64 = 1 << 32;
const ALWAYS: u64 = INDIRECT | EVENT_INDEX | VERSION_1;

// Bits of the device status.
const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;

/// "No interrupt", in place of a vector's number.
const NO_VECTOR: u16 = 0xFFFF;

/// The table of interrupt messages.
struct Vectors {
    entries: Vec<[u32; 4]>,
    pending: u64,
    /// The guest has switched the table on, and not covered it.
    on: bool,
    covered: bool,
    processors: Arc<dyn Processors>,
}

impl Vectors {
    const MASKED: u32 = 1;

    fn raise(&mut self, vector: u16) {
        let Some(entry) = self.entries.get(usize::from(vector)) else { return };
        if !self.on {
            return;
        }
        if self.covered || entry[3] & Self::MASKED != 0 {
            self.pending |= 1 << vector;
            return;
        }
        let (address, data) = (entry[0], entry[2]);
        self.processors.interrupt(Message::from_memory_write(address, data));
    }

    /// Sends what waited while it was masked.
    fn catch_up(&mut self) {
        for vector in 0..self.entries.len() as u16 {
            if self.pending & 1 << vector != 0 {
                self.pending &= !(1 << vector);
                self.raise(vector);
            }
        }
    }
}

impl Kept for Vectors {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.entries, &mut self.pending, &mut self.on, &mut self.covered]);
    }
}

/// One interrupt of a device.
#[derive(Clone)]
pub struct Line {
    vectors: Arc<Mutex<Vectors>>,
    vector: u16,
}

impl Line {
    pub fn raise(&self) {
        lock(&self.vectors).raise(self.vector);
    }
}

/// The queues of a device the guest has set up. The device's thread holds it while it works.
type Active = Arc<Mutex<Option<Started>>>;

struct Started {
    features: u64,
    /// The device has not seen these queues yet.
    new: bool,
    /// The machine was saved. Whether the guest had heard of everything that was done is not known.
    again: bool,
    queues: Vec<Queue>,
}

#[derive(Debug, Clone, Copy, Default)]
struct QueueSetup {
    place: Place,
    most: u16,
    vector: u16,
    enabled: bool,
}

impl Kept for QueueSetup {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.place, &mut self.most, &mut self.vector, &mut self.enabled]);
    }
}

/// A device's registers.
pub struct Transport {
    config: Config,
    /// Where the interrupt capability's control word lies.
    vectors_control: u8,
    memory: GuestMemory,
    vectors: Arc<Mutex<Vectors>>,
    active: Active,
    bell: Arc<dyn Bell>,
    settings: Arc<dyn Settings>,
    offered: u64,
    accepted: u64,
    offered_half: u32,
    accepted_half: u32,
    settings_vector: u16,
    status: u8,
    selected: u16,
    queues: Vec<QueueSetup>,
}

/// The device's own thread: does its work whenever the bell rings.
pub struct Worker {
    device: Box<dyn Device>,
    active: Active,
    bell: Arc<dyn Bell>,
}

impl Worker {
    /// Waits for the bell once, and works.
    pub fn turn(&mut self) {
        self.bell.wait();
        if let Some(started) = &mut *lock(&self.active) {
            if std::mem::take(&mut started.new) {
                self.device.start(started.features);
            }
            if std::mem::take(&mut started.again) {
                started.queues.iter().for_each(Queue::alert);
            }
            self.device.work(&mut started.queues);
        } else {
            self.device.stop();
        }
    }

    pub fn bell(&self) -> Arc<dyn Bell> {
        self.bell.clone()
    }
}

/// The device itself. Its registers are kept before it.
impl Kept for Worker {
    fn keep(&mut self, record: &mut Record) {
        if record.is_read()
            && let Some(started) = &*lock(&self.active)
        {
            self.device.start(started.features);
        }
        self.device.keep(record);
    }
}

impl Transport {
    /// Puts a device on the bus at `address`. The two halves are the registers and the thread.
    pub fn new(
        mut device: Box<dyn Device>,
        address: u32,
        memory: GuestMemory,
        processors: Arc<dyn Processors>,
        bell: Arc<dyn Bell>,
    ) -> (Self, Worker) {
        device.attach(bell.clone());
        let kind = device.kind();
        let mut config = Config::new(Identity {
            vendor: 0x1AF4,
            device: 0x1040 + kind.number(),
            subsystem: 0x1100,
            revision: 1,
            class: kind.class(),
        });
        config.range(0, address, SIZE);
        let queues: Vec<_> = device
            .queues()
            .into_iter()
            .map(|most| QueueSetup { place: Place { size: most, ..Place::default() }, most, vector: NO_VECTOR, enabled: false })
            .collect();

        // One vector for each queue, and one for changed settings.
        let count = queues.len() + 1;
        assert!(count <= 64, "the bits of the waiting interrupts are one 64-bit number");
        let vectors_control = config.capability(
            0x11,
            &[&(count as u16 - 1).to_le_bytes()[..], &(VECTORS as u32).to_le_bytes(), &(PENDING as u32).to_le_bytes()].concat(),
        );
        config.allow(vectors_control + 1, &[0xC0]);
        for (part, offset, size) in [(1, COMMON, 56), (3, STATUS_READ, 1), (4, SETTINGS, 0x1000)] {
            config.capability(0x09, &part_capability(part, offset, size, &[]));
        }
        let bells = BELL_STRIDE * queues.len() as u32;
        config.capability(0x09, &part_capability(2, BELLS, bells, &BELL_STRIDE.to_le_bytes()));

        let vectors = Vectors { entries: vec![[0, 0, 0, Vectors::MASKED]; count], pending: 0, on: false, covered: false, processors };
        let active = Active::default();
        let transport = Self {
            config,
            vectors_control,
            memory,
            vectors: Arc::new(Mutex::new(vectors)),
            active: active.clone(),
            bell: bell.clone(),
            settings: device.settings(),
            offered: device.features() | ALWAYS,
            accepted: 0,
            offered_half: 0,
            accepted_half: 0,
            settings_vector: NO_VECTOR,
            status: 0,
            selected: 0,
            queues,
        };
        (transport, Worker { device, active, bell })
    }

    /// The offsets of the two-byte writes that ring the bell, one for each queue.
    pub fn bells(&self) -> impl Iterator<Item = u64> + use<> {
        (0..self.queues.len() as u64).map(|queue| BELLS + u64::from(BELL_STRIDE) * queue)
    }

    fn common(&self) -> [u8; 56] {
        let queue = self.queues.get(usize::from(self.selected)).copied().unwrap_or_default();
        let half = |features: u64, half: u32| match half {
            0 => features as u32,
            1 => (features >> 32) as u32,
            _ => 0,
        };
        let mut registers = [0; 56];
        let mut put = |offset: usize, bytes: &[u8]| registers[offset..][..bytes.len()].copy_from_slice(bytes);
        put(0, &self.offered_half.to_le_bytes());
        put(4, &half(self.offered, self.offered_half).to_le_bytes());
        put(8, &self.accepted_half.to_le_bytes());
        put(12, &half(self.accepted, self.accepted_half).to_le_bytes());
        put(16, &self.settings_vector.to_le_bytes());
        put(18, &(self.queues.len() as u16).to_le_bytes());
        put(20, &[self.status, 0]);
        put(22, &self.selected.to_le_bytes());
        put(24, &queue.place.size.to_le_bytes());
        put(26, &queue.vector.to_le_bytes());
        put(28, &u16::from(queue.enabled).to_le_bytes());
        put(30, &self.selected.to_le_bytes());
        put(32, &queue.place.descriptors.to_le_bytes());
        put(40, &queue.place.available.to_le_bytes());
        put(48, &queue.place.used.to_le_bytes());
        registers
    }

    fn set_common(&mut self, offset: u64, data: &[u8]) {
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        let value = u64::from_le_bytes(bytes);
        // The device refuses vectors it does not have, which the guest sees by reading back.
        let vector = if value < lock(&self.vectors).entries.len() as u64 { value as u16 } else { NO_VECTOR };
        match offset {
            0 => self.offered_half = value as u32,
            8 => self.accepted_half = value as u32,
            12 => {
                let shift = match self.accepted_half {
                    0 => 0,
                    1 => 32,
                    _ => return,
                };
                self.accepted = self.accepted & !(0xFFFF_FFFF << shift) | (value & 0xFFFF_FFFF) << shift;
            }
            16 => self.settings_vector = vector,
            20 => self.set_status(value as u8),
            22 => self.selected = value as u16,
            _ => {
                let Some(queue) = self.queues.get_mut(usize::from(self.selected)) else { return };
                let place = &mut queue.place;
                match offset {
                    24 if value != 0 && value <= u64::from(queue.most) => place.size = value as u16,
                    26 => queue.vector = vector,
                    28 => queue.enabled = value & 1 != 0,
                    // The guest writes each address in one go or in halves.
                    32 | 36 => set_half(&mut place.descriptors, offset - 32, data.len(), value),
                    40 | 44 => set_half(&mut place.available, offset - 40, data.len(), value),
                    48 | 52 => set_half(&mut place.used, offset - 48, data.len(), value),
                    _ => {}
                }
            }
        }
    }

    fn set_status(&mut self, status: u8) {
        if status == 0 {
            // Reset. Taking the lock waits until the device's thread has let go of the queues.
            *lock(&self.active) = None;
            // For the device to end what it runs.
            self.bell.ring();
            self.status = 0;
            self.accepted = 0;
            self.settings_vector = NO_VECTOR;
            for queue in &mut self.queues {
                *queue = QueueSetup { place: Place { size: queue.most, ..Place::default() }, most: queue.most, vector: NO_VECTOR, enabled: false };
            }
            return;
        }
        let started = status & DRIVER_OK != 0 && self.status & DRIVER_OK == 0;
        self.status = status;
        // Features we never offered, or a guest from before the modern standard: say no by not keeping
        // the bit.
        if self.accepted & !self.offered != 0 || self.accepted & VERSION_1 == 0 {
            self.status &= !FEATURES_OK;
        }
        if started && self.status & FEATURES_OK != 0 {
            let queues = self.queues.iter().map(|queue| self.queue(queue)).collect();
            *lock(&self.active) = Some(Started { features: self.accepted, new: true, again: false, queues });
            self.bell.ring();
        }
    }

    fn queue(&self, setup: &QueueSetup) -> Queue {
        let line = Line { vectors: self.vectors.clone(), vector: setup.vector };
        let event_index = self.accepted & EVENT_INDEX != 0;
        Queue::new(setup.place, self.memory.clone(), line, event_index).enabled(setup.enabled)
    }

    /// A word of the interrupt table.
    fn vector_word(vectors: &mut Vectors, offset: u64) -> Option<&mut u32> {
        vectors.entries.get_mut(offset as usize / 16).map(|entry| &mut entry[offset as usize % 16 / 4])
    }
}

fn set_half(address: &mut u64, offset: u64, size: usize, value: u64) {
    *address = match (offset, size) {
        (0, 8) => value,
        (0, _) => *address & !0xFFFF_FFFF | value,
        _ => *address & 0xFFFF_FFFF | value << 32,
    };
}

/// The body of a capability that says where one part of the registers is.
fn part_capability(part: u8, offset: u64, size: u32, more: &[u8]) -> Vec<u8> {
    let length = 16 + more.len() as u8;
    [&[length, part, 0, 0, 0, 0][..], &(offset as u32).to_le_bytes(), &size.to_le_bytes(), more].concat()
}

impl Function for Transport {
    fn read_config(&mut self, offset: u8, data: &mut [u8]) {
        self.config.read(offset, data);
    }

    fn write_config(&mut self, offset: u8, data: &[u8]) {
        self.config.write(offset, data);
        let control = self.config.word(self.vectors_control);
        let mut vectors = lock(&self.vectors);
        (vectors.on, vectors.covered) = (control & 1 << 15 != 0, control & 1 << 14 != 0);
        vectors.catch_up();
    }
}

impl Kept for Transport {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.config, &mut *lock(&self.vectors), &mut self.settings_vector, &mut self.status]);
        record.keep([&mut self.accepted, &mut self.offered_half, &mut self.accepted_half]);
        record.keep([&mut self.selected, &mut self.queues]);
        let done = |started: &Started| started.queues.iter().map(Queue::done).collect();
        let mut done: Option<Vec<u16>> = lock(&self.active).as_ref().map(done);
        done.keep(record);
        if record.is_read() {
            let queues = |done: Vec<u16>| self.queues.iter().zip(done).map(|(setup, done)| self.queue(setup).after(done)).collect();
            *lock(&self.active) =
                done.map(|done| Started { features: self.accepted, new: false, again: true, queues: queues(done) });
        }
    }
}

impl bus::Device for Transport {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        match offset & !0xFFF {
            COMMON => self.common().to_vec().read(offset, data),
            SETTINGS => self.settings.read(offset - SETTINGS, data),
            VECTORS if data.len() == 4 => {
                if let Some(word) = Self::vector_word(&mut lock(&self.vectors), offset - VECTORS) {
                    data.copy_from_slice(&word.to_le_bytes());
                }
            }
            PENDING => lock(&self.vectors).pending.to_le_bytes().to_vec().read(offset - PENDING, data),
            // The reason for a wired interrupt, which we never use.
            _ => {}
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        match offset & !0xFFF {
            COMMON => self.set_common(offset, data),
            SETTINGS => self.settings.write(offset - SETTINGS, data),
            BELLS => self.bell.ring(),
            VECTORS => {
                let mut vectors = lock(&self.vectors);
                if let (Some(word), Ok(value)) = (Self::vector_word(&mut vectors, offset - VECTORS), data.try_into()) {
                    *word = u32::from_le_bytes(value);
                    vectors.catch_up();
                }
            }
            _ => {}
        }
    }
}

/// Everything a machine needs to add a device: put `registers` on both buses and let `worker` turn.
pub type Registers = Shared<Transport>;

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::bus::Device as _;
    use crate::record::test;
    use crate::virtio::{Kind, PlainBell};

    /// Counts interrupts.
    #[derive(Default)]
    pub(crate) struct Counter(AtomicU32);

    impl Counter {
        pub fn count(&self) -> u32 {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl Processors for Counter {
        fn interrupt(&self, _: Message) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Line {
        pub(crate) fn for_test(processors: Arc<dyn Processors>) -> Self {
            let vectors = Vectors { entries: vec![[0; 4]], pending: 0, on: true, covered: false, processors };
            Self { vectors: Arc::new(Mutex::new(vectors)), vector: 0 }
        }
    }

    /// Hands every request back with "ok" in it.
    struct Polite(Arc<AtomicU32>);

    impl Kept for Polite {
        fn keep(&mut self, _: &mut Record) {}
    }

    impl Device for Polite {
        fn kind(&self) -> Kind {
            Kind::Random
        }
        fn features(&self) -> u64 {
            1
        }
        fn queues(&self) -> Vec<u16> {
            vec![8]
        }
        fn settings(&self) -> Arc<dyn Settings> {
            Arc::new(b"settings".to_vec())
        }
        fn start(&mut self, features: u64) {
            self.0.store(features as u32 & 1, Ordering::SeqCst);
        }
        fn work(&mut self, queues: &mut [Queue]) {
            while let Some(mut chain) = queues[0].pop() {
                chain.write(b"ok").unwrap();
                queues[0].push(chain);
            }
            queues[0].signal();
        }
    }

    fn device() -> (Transport, Worker, GuestMemory, Arc<Counter>, Arc<AtomicU32>) {
        device_with(GuestMemory::new(1 << 20).unwrap())
    }

    fn device_with(memory: GuestMemory) -> (Transport, Worker, GuestMemory, Arc<Counter>, Arc<AtomicU32>) {
        let (interrupts, features) = (Arc::new(Counter::default()), Arc::default());
        let polite = Box::new(Polite(Arc::clone(&features)));
        let (transport, worker) =
            Transport::new(polite, 0xC000_0000, memory.clone(), interrupts.clone(), Arc::new(PlainBell::default()));
        (transport, worker, memory, interrupts, features)
    }

    fn get(transport: &mut Transport, offset: u64, size: usize) -> u64 {
        let mut data = [0; 8];
        transport.read(offset, &mut data[..size]);
        u64::from_le_bytes(data)
    }

    /// Does what Linux does, in its order.
    fn set_up(transport: &mut Transport) {
        transport.write(20, &[0]);
        transport.write(20, &[3]);
        transport.write(0, &1u32.to_le_bytes());
        assert_eq!(get(transport, 4, 4), 1, "the modern standard");
        transport.write(8, &1u32.to_le_bytes());
        transport.write(12, &1u32.to_le_bytes());
        transport.write(8, &0u32.to_le_bytes());
        transport.write(12, &1u32.to_le_bytes());
        transport.write(20, &[11]);
        assert_eq!(get(transport, 20, 1), 11);
        assert_eq!(get(transport, SETTINGS, 8), u64::from_le_bytes(*b"settings"));
        transport.write(22, &0u16.to_le_bytes());
        assert_eq!((get(transport, 18, 2), get(transport, 24, 2)), (1, 8));
        transport.write(26, &9u16.to_le_bytes());
        assert_eq!(get(transport, 26, 2), 0xFFFF, "there is no vector 9");
        transport.write(26, &1u16.to_le_bytes());
        for (offset, address) in [(32, 0u64), (40, 0x100), (48, 0x200)] {
            transport.write(offset, &(address as u32).to_le_bytes());
            transport.write(offset + 4, &0u32.to_le_bytes());
        }
        transport.write(28, &1u16.to_le_bytes());
        // The interrupt table: switch it on, and unmask vector 1.
        let control = transport.vectors_control;
        transport.write_config(control, &0x8000u16.to_le_bytes());
        transport.write(20, &[15]);
    }

    /// Offers a request of two bytes to fill, always the same, for the `count`th time.
    fn offer(memory: &GuestMemory, count: u16) {
        memory.write(0, &[&0x1000u64.to_le_bytes()[..], &2u32.to_le_bytes(), &2u16.to_le_bytes(), &[0, 0]].concat()).unwrap();
        memory.write(0x1000, &[0; 2]).unwrap();
        memory.store_u16(0x102, count).unwrap();
    }

    #[test]
    fn a_driver_sets_the_device_up_and_uses_it() {
        let (mut transport, mut worker, memory, interrupts, features) = device();
        set_up(&mut transport);
        offer(&memory, 1);
        transport.write(BELLS, &0u16.to_le_bytes());
        worker.turn();
        assert_eq!(features.load(Ordering::SeqCst), 1);
        assert_eq!((memory.read_array(0x1000), memory.load_u16(0x202)), (Ok(*b"ok"), Ok(1)));
        assert_eq!((interrupts.count(), get(&mut transport, PENDING, 8)), (0, 2), "masked, so it waits");
        transport.write(VECTORS + 16 + 12, &0u32.to_le_bytes());
        assert_eq!((interrupts.count(), get(&mut transport, PENDING, 8)), (1, 0));

        transport.write(20, &[0]);
        assert_eq!(get(&mut transport, 20, 1), 0);
        offer(&memory, 2);
        transport.write(BELLS, &0u16.to_le_bytes());
        worker.turn();
        assert_eq!(memory.load_u16(0x202), Ok(1), "a device that was reset leaves memory alone");
    }

    #[test]
    fn a_device_goes_on_after_the_machine_was_saved() {
        let (mut transport, mut worker, memory, ..) = device();
        set_up(&mut transport);
        transport.write(VECTORS + 16 + 12, &0u32.to_le_bytes());
        offer(&memory, 1);
        transport.write(BELLS, &0u16.to_le_bytes());
        worker.turn();
        // Another request, which the device never gets to see.
        offer(&memory, 2);
        let mut record = test::write(|record| {
            transport.keep(record);
            worker.keep(record);
        });
        let (mut transport, mut worker, memory, interrupts, features) = device_with(memory);
        transport.keep(&mut record);
        worker.keep(&mut record);
        assert_eq!(record.check(), Ok(()));
        assert_eq!((get(&mut transport, 20, 1), get(&mut transport, 40, 8)), (15, 0x100));
        assert_eq!((features.load(Ordering::SeqCst), interrupts.count()), (1, 0), "started, and nothing more yet");
        transport.write(BELLS, &0u16.to_le_bytes());
        worker.turn();
        assert_eq!((memory.read_array(0x1000), memory.load_u16(0x202)), (Ok(*b"ok"), Ok(2)));
        assert!(interrupts.count() > 0);
        // One that was never set up stays so.
        let ((mut before, ..), (mut after, mut worker, ..)) = (device(), device());
        test::pass(&mut before, &mut after);
        assert!(lock(&worker.active).is_none());
        test::write(|record| worker.keep(record));
    }

    /// A bell that only counts, so that a missing ring fails a test instead of hanging it.
    #[derive(Default)]
    struct CountingBell(AtomicU32);

    impl Bell for CountingBell {
        fn ring(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wait(&self) {}
    }

    /// Notes that it was told to stop.
    struct Stoppable(Arc<AtomicU32>);

    impl Kept for Stoppable {
        fn keep(&mut self, _: &mut Record) {}
    }

    impl Device for Stoppable {
        fn kind(&self) -> Kind {
            Kind::Random
        }
        fn features(&self) -> u64 {
            0
        }
        fn queues(&self) -> Vec<u16> {
            vec![8]
        }
        fn settings(&self) -> Arc<dyn Settings> {
            Arc::new(Vec::new())
        }
        fn work(&mut self, _: &mut [Queue]) {}
        fn stop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_reset_wakes_the_device_to_stop_what_it_runs() {
        let (stops, bell) = (Arc::new(AtomicU32::default()), Arc::new(CountingBell::default()));
        let device = Box::new(Stoppable(stops.clone()));
        let (memory, interrupts) = (GuestMemory::new(1 << 20).unwrap(), Arc::new(Counter::default()));
        let (mut transport, mut worker) = Transport::new(device, 0xC000_0000, memory, interrupts, bell.clone());
        transport.write(20, &[0]);
        assert_eq!(bell.0.load(Ordering::SeqCst), 1);
        worker.turn();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn features_nobody_offered_are_refused() {
        let (mut transport, ..) = device();
        for (half, value) in [(0u32, 2u32), (1, 1)] {
            transport.write(8, &half.to_le_bytes());
            transport.write(12, &value.to_le_bytes());
        }
        transport.write(20, &[11]);
        assert_eq!(get(&mut transport, 20, 1), 3);
    }
}
