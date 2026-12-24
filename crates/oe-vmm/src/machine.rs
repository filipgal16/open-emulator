//! Puts the machine together and runs it on the Windows Hypervisor Platform.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use oe_whp::{Access, Config, Delivery, Doorbell, Event, Interrupt, LongMode, Outside, Partition, Stop, Vcpu};

use crate::boot::{self, Linux};
use crate::bus::{Bus, Shared, lock};
use crate::clock::Clock;
use crate::goldfish::battery::{self, Battery};
use crate::goldfish::fences::{self, Fences, Timelines};
use crate::goldfish::pipe::{self, Pipe};
use crate::goldfish::shared::{self, Area, SharedMemory, Stage};
use crate::goldfish::{Renderer, Sides};
use crate::hda::{self, Hda};
use crate::ioapic::{IoApic, Message, Processors, Wire};
use crate::memory::{GuestMemory, OutOfRange, PAGE};
use crate::pci::{self, PciBus};
use crate::power::{self, Ending, PowerPorts, Switch};
use crate::serial::Serial;
use crate::services::Directory;
use crate::speaker::Speaker;
use crate::virtio::pci::{Transport, Worker};
use crate::virtio::{self, Bell};
use crate::{acpi, cpuid, layout};

/// More would need interrupt messages that reach beyond the number 255, and no PC of our users has them.
pub const PROCESSORS_MOST: u32 = 64;

/// Why a machine could not be put together.
#[derive(Debug)]
pub enum Error {
    Hypervisor(oe_whp::Error),
    Boot(boot::Error),
    /// Windows refused something, for want of resources.
    Windows(std::io::Error),
    /// A number of processors or an amount of memory that makes no machine.
    Size(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hypervisor(error) => error.fmt(f),
            Self::Boot(error) => error.fmt(f),
            Self::Windows(error) => error.fmt(f),
            Self::Size(problem) => f.write_str(problem),
        }
    }
}

impl std::error::Error for Error {}

impl From<oe_whp::Error> for Error {
    fn from(error: oe_whp::Error) -> Self {
        Self::Hypervisor(error)
    }
}

impl From<boot::Error> for Error {
    fn from(error: boot::Error) -> Self {
        Self::Boot(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Windows(error)
    }
}

impl From<OutOfRange> for Error {
    fn from(_: OutOfRange) -> Self {
        Self::Boot(boot::Error::NotEnoughMemory)
    }
}

/// What the machine is made of.
pub struct Spec<'a> {
    pub processors: u32,
    /// In bytes; whole pages of 4 KB.
    pub memory: u64,
    pub linux: Linux<'a>,
    /// Where the serial port writes to.
    pub serial: Box<dyn Write + Send>,
    /// The devices on the PCI bus, each with its place there: 1 to 31.
    pub devices: Vec<(u8, Box<dyn virtio::Device>)>,
    /// The sound card for Android 11, with its place on the bus.
    pub old_sound: Option<(u8, Option<Box<dyn Speaker>>)>,
    /// For a guest that draws.
    pub graphics: Option<Graphics>,
}

/// Who draws for the guest, and the services that its programs reach through pipes.
pub struct Graphics {
    pub renderer: Arc<dyn Renderer>,
    pub services: Directory,
}

/// Everything around the processors.
struct Board {
    memory: GuestMemory,
    ports: Bus,
    devices: Bus,
    io_apic: Shared<IoApic>,
    clock: Clock,
}

impl Outside for Board {
    fn port_read(&self, port: u16, data: &mut [u8]) {
        self.ports.read(u64::from(port), data);
    }

    fn port_write(&self, port: u16, data: &[u8]) {
        self.ports.write(u64::from(port), data);
    }

    fn memory_read(&self, address: u64, data: &mut [u8]) {
        self.devices.read(address, data);
    }

    fn memory_write(&self, address: u64, data: &[u8]) {
        self.devices.write(address, data);
    }

    fn msr_read(&self, _: u32, register: u32) -> Option<u64> {
        let value = cpuid::register(register);
        if value.is_none() {
            trace!("read of register 0x{register:X}");
        }
        value
    }

    fn msr_write(&self, _: u32, register: u32, value: u64) -> bool {
        // An address outside memory is the guest's mistake; it gets the same answer as a register that
        // does not exist.
        let known = self.clock.write(&self.memory, register, value).is_some_and(|written| written.is_ok());
        if !known {
            trace!("write of 0x{value:X} to register 0x{register:X}");
        }
        known
    }

    fn cpuid(&self, leaf: u32, _: u32, default: [u32; 4]) -> [u32; 4] {
        cpuid::answer(leaf, default)
    }

    fn hypercall(&self, number: u64) -> u64 {
        trace!("call {number} to the hypervisor");
        cpuid::NO_SUCH_CALL
    }

    fn end_of_interrupt(&self, vector: u8) {
        lock(&self.io_apic).end_of_interrupt(vector);
    }
}

/// Hands on to the hypervisor what the devices want from it.
struct ToPartition(Arc<Partition>);

impl Stage for ToPartition {
    unsafe fn show(&self, host: *mut u8, address: u64, size: u64) -> bool {
        // SAFETY: as the caller promises.
        let shown = unsafe { self.0.map(host, address, size, Access::ReadWriteExecute) };
        if let Err(error) = &shown {
            eprintln!("open-vmm: no shared memory: {error}");
        }
        shown.is_ok()
    }

    fn hide(&self, address: u64, size: u64) {
        // Only what is shown is hidden, so this cannot fail.
        let _ = self.0.unmap(address, size);
    }
}

impl Processors for ToPartition {
    fn interrupt(&self, message: Message) {
        let delivery = match message.delivery {
            1 => Delivery::LowestPriority,
            4 => Delivery::Nmi,
            _ => Delivery::Fixed,
        };
        // It fails when the guest names a vector or a processor that does not exist. A PC drops such an
        // interrupt too.
        let _ = self.0.interrupt(&Interrupt {
            vector: message.vector,
            destination: message.destination,
            logical: message.logical,
            level: message.level,
            delivery,
        });
    }
}

impl Bell for Event {
    fn ring(&self) {
        self.set();
    }

    fn wait(&self) {
        Event::wait(self);
    }
}

/// A machine that is ready to start.
pub struct Machine {
    partition: Arc<Partition>,
    processors: Vec<Vcpu>,
    workers: Vec<Worker>,
    old_sound: Option<Shared<Hda>>,
    board: Board,
    serial: Shared<Serial>,
    switch: Switch,
}

impl Machine {
    pub fn new(spec: Spec<'_>) -> Result<Self, Error> {
        if !(1..=PROCESSORS_MOST).contains(&spec.processors) {
            return Err(Error::Size("a machine has 1 to 64 processors"));
        }
        if spec.memory < 64 << 20 || !spec.memory.is_multiple_of(PAGE) {
            return Err(Error::Size("a machine has at least 64 MB of memory, in whole pages"));
        }
        let partition = Partition::new(&Config { processors: spec.processors, cpuid_leaves: cpuid::LEAVES.to_vec() })?;
        let memory = GuestMemory::new(spec.memory);
        partition.keep(memory.clone());
        for region in memory.regions() {
            // SAFETY: the partition keeps the memory, and `GuestMemory` hands out no references into it.
            unsafe { partition.map(memory.host(region), region.address, region.size, Access::ReadWriteExecute)? };
        }

        let interrupts: Arc<dyn Processors> = Arc::new(ToPartition(Arc::clone(&partition)));
        let io_apic = Arc::new(Mutex::new(IoApic::new(interrupts.clone())));
        let line = |number| {
            let wire = Wire::new(Arc::clone(&io_apic), number);
            Box::new(move |up| wire.set(up))
        };
        let serial = Arc::new(Mutex::new(Serial::new(spec.serial, line(layout::SERIAL_INTERRUPT))));
        let switch = Switch::default();
        let mut ports = Bus::default();
        ports.add(u64::from(layout::SERIAL_PORT), 8, serial.clone());
        ports.add(u64::from(layout::POWER_PORT), u64::from(power::PORTS), Arc::new(Mutex::new(PowerPorts(switch.clone()))));
        let mut devices = Bus::default();
        devices.add(layout::IO_APIC, layout::IO_APIC_SIZE, io_apic.clone());
        devices.add(layout::BATTERY, battery::SIZE, Arc::new(Mutex::new(Battery)));

        let mut bus = PciBus::default();
        let mut workers = Vec::new();
        for (slot, device) in spec.devices {
            let address = layout::DEVICES + u64::from(slot) * u64::from(virtio::pci::SIZE);
            let bell = Arc::new(Event::new()?);
            let (transport, worker) =
                Transport::new(device, address as u32, memory.clone(), interrupts.clone(), bell.clone());
            // The hypervisor rings the bell by itself, without stopping the processor.
            for offset in transport.bells() {
                partition.ring(&Doorbell { address: address + offset, size: 2, value: None }, &*bell)?;
            }
            let transport = Arc::new(Mutex::new(transport));
            devices.add(address, u64::from(virtio::pci::SIZE), transport.clone());
            bus.add(slot, transport);
            workers.push(worker);
        }
        let old_sound = spec.old_sound.map(|(slot, speaker)| {
            let address = layout::DEVICES + u64::from(slot) * u64::from(virtio::pci::SIZE);
            let card = Arc::new(Mutex::new(Hda::new(address as u32, memory.clone(), interrupts.clone(), speaker)));
            devices.add(address, u64::from(hda::SIZE), card.clone());
            bus.add(slot, card.clone());
            card
        });
        let area = if let Some(Graphics { renderer, services }) = spec.graphics {
            let start = memory.end().next_multiple_of(shared::AREA_SIZE);
            let area = Arc::new(Area::new(start, Arc::new(ToPartition(Arc::clone(&partition)))));
            let timelines = Arc::new(Timelines::new(line(layout::FENCES_INTERRUPT)));
            renderer.connect(Arc::new(Sides { memory: memory.clone(), area: area.clone(), timelines: timelines.clone() }));
            let pipe = Pipe::start(memory.clone(), services, line(layout::PIPE_INTERRUPT))?;
            devices.add(layout::PIPE, pipe::SIZE, pipe);
            let fences = Fences::new(memory.clone(), renderer.clone(), timelines);
            devices.add(layout::FENCES, fences::SIZE, Arc::new(Mutex::new(fences)));
            let address = layout::DEVICES + u64::from(layout::SHARED_MEMORY_SLOT) * u64::from(virtio::pci::SIZE);
            let shared = Arc::new(Mutex::new(SharedMemory::new(address as u32, memory.clone(), area, renderer)));
            devices.add(address, u64::from(shared::REGISTERS_SIZE), shared.clone());
            bus.add(layout::SHARED_MEMORY_SLOT, shared);
            Some(start)
        } else {
            None
        };
        ports.add(u64::from(pci::PORTS), u64::from(pci::PORTS_SIZE), Arc::new(Mutex::new(bus)));

        memory.write(layout::FIRMWARE_START, &power::FIRMWARE)?;
        let tables = acpi::write(&memory, spec.processors, area)?;
        let entry = spec.linux.load(&memory, tables)?;
        let mut processors = (0..spec.processors).map(|index| partition.processor(index)).collect::<Result<Vec<_>, _>>()?;
        let (first, others) = processors.split_first_mut().expect("at least one processor");
        first.start_in_long_mode(&LongMode {
            entry,
            argument: layout::BOOT_PARAMS,
            page_table: layout::PAGE_TABLES,
            segments: layout::SEGMENTS,
            segments_size: boot::SEGMENTS_SIZE,
        })?;
        for processor in others {
            processor.wait_for_startup()?;
        }
        // The counters of all processors run as one, so the first one speaks for all.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let clock = Clock::new(processors[0].tsc()?, partition.tsc_frequency()?, now);

        Ok(Self { partition, processors, workers, old_sound, board: Board { memory, ports, devices, io_apic, clock }, serial, switch })
    }

    /// Ends the machine from outside while it runs.
    pub fn switch(&self) -> Switch {
        self.switch.clone()
    }

    /// Types into the serial port while the machine runs.
    pub fn serial(&self) -> Shared<Serial> {
        self.serial.clone()
    }

    /// Runs the machine until it ends.
    pub fn run(self) -> Ending {
        let Self { partition, processors, workers, old_sound, board, switch, .. } = self;
        let count = processors.len() as u32;
        let sound_bell = old_sound.as_ref().map(|card| lock(card).bell());
        let bells: Vec<_> = workers.iter().map(Worker::bell).chain(sound_bell.clone()).collect();
        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for (index, mut worker) in workers.into_iter().enumerate() {
                let (over, switch) = (&over, &switch);
                std::thread::Builder::new()
                    .name(format!("device {index}"))
                    .spawn_scoped(scope, move || {
                        let _end = EndOnPanic(switch);
                        while !over.load(Ordering::Acquire) {
                            worker.turn();
                        }
                    })
                    .expect("Windows starts a thread for every device");
            }
            if let (Some(card), Some(bell)) = (&old_sound, &sound_bell) {
                let (over, switch) = (&over, &switch);
                std::thread::Builder::new()
                    .name("sound card".to_string())
                    .spawn_scoped(scope, move || {
                        let _end = EndOnPanic(switch);
                        while !over.load(Ordering::Acquire) {
                            Hda::turn(card, &**bell);
                        }
                    })
                    .expect("Windows starts a thread for every device");
            }
            for mut processor in processors {
                let (board, switch) = (&board, &switch);
                std::thread::Builder::new()
                    .name(format!("processor {}", processor.index()))
                    .spawn_scoped(scope, move || {
                        // A panic in a device must end the machine, not leave it waiting for ever.
                        let _end = EndOnPanic(switch);
                        let problem = match processor.run(board) {
                            Ok(Stop::Canceled) => return,
                            Ok(Stop::TripleFault { rip }) => format!("the guest crashed at 0x{rip:X}"),
                            Ok(Stop::Unexpected { reason, rip }) => {
                                format!("the hypervisor stopped the guest at 0x{rip:X} (reason 0x{reason:X})")
                            }
                            Err(error) => error.to_string(),
                        };
                        switch.end(Ending::Broken(format!("processor {}: {problem}", processor.index())));
                    })
                    .expect("Windows starts a thread for every processor");
            }
            let ending = switch.wait();
            for index in 0..count {
                // It fails for a processor that has already ended.
                let _ = partition.cancel(index);
            }
            over.store(true, Ordering::Release);
            bells.iter().for_each(|bell| bell.ring());
            ending
        })
    }
}

struct EndOnPanic<'a>(&'a Switch);

impl Drop for EndOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.end(Ending::Broken("a device of the machine failed".to_string()));
        }
    }
}
