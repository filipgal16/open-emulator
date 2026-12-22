//! Puts the machine together and runs it on the Windows Hypervisor Platform.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use oe_whp::{Access, Config, Delivery, Interrupt, LongMode, Outside, Partition, Stop, Vcpu};

use crate::boot::{self, Linux};
use crate::bus::{Bus, Shared, lock};
use crate::clock::Clock;
use crate::ioapic::{IoApic, Message, Processors, Wire};
use crate::memory::{GuestMemory, OutOfRange, PAGE};
use crate::power::{self, Ending, PowerPorts, Switch};
use crate::serial::Serial;
use crate::{acpi, cpuid, layout};

/// More would need interrupt messages that reach beyond the number 255, and no PC of our users has them.
pub const PROCESSORS_MOST: u32 = 64;

/// Why a machine could not be put together.
#[derive(Debug)]
pub enum Error {
    Hypervisor(oe_whp::Error),
    Boot(boot::Error),
    /// A number of processors or an amount of memory that makes no machine.
    Size(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hypervisor(error) => error.fmt(f),
            Self::Boot(error) => error.fmt(f),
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

/// Hands the interrupts of the devices to the hypervisor.
struct ToPartition(Arc<Partition>);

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

/// A machine that is ready to start.
pub struct Machine {
    partition: Arc<Partition>,
    processors: Vec<Vcpu>,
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

        let io_apic = Arc::new(Mutex::new(IoApic::new(Arc::new(ToPartition(Arc::clone(&partition))))));
        let wire = Wire::new(Arc::clone(&io_apic), layout::SERIAL_INTERRUPT);
        let serial = Arc::new(Mutex::new(Serial::new(spec.serial, Box::new(move |up| wire.set(up)))));
        let switch = Switch::default();
        let mut ports = Bus::default();
        ports.add(u64::from(layout::SERIAL_PORT), 8, serial.clone());
        ports.add(u64::from(layout::POWER_PORT), u64::from(power::PORTS), Arc::new(Mutex::new(PowerPorts(switch.clone()))));
        let mut devices = Bus::default();
        devices.add(layout::IO_APIC, layout::IO_APIC_SIZE, io_apic.clone());

        memory.write(layout::FIRMWARE_START, &power::FIRMWARE)?;
        let tables = acpi::write(&memory, spec.processors)?;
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

        Ok(Self { partition, processors, board: Board { memory, ports, devices, io_apic, clock }, serial, switch })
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
        let Self { partition, processors, board, switch, .. } = self;
        let count = processors.len() as u32;
        std::thread::scope(|scope| {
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
