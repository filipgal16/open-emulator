//! Puts the machine together and runs it on the Windows Hypervisor Platform.

use std::io::{ErrorKind, Write};
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{Builder, ScopedJoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use oe_whp::{Access, Config, Delivery, Doorbell, Event, Interrupt, LongMode, Outside, Partition, State, Stop, Vcpu};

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
use crate::memory::{GuestMemory, OutOfRange, PAGE, Region};
use crate::pci::{self, PciBus};
use crate::power::{self, Ending, PowerPorts, Switch};
use crate::record::{Damaged, Kept, Record};
use crate::saved::{Saved, Saving, Shelf};
use crate::serial::Serial;
use crate::services::Directory;
use crate::speaker::Speaker;
use crate::together::together;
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
    /// What was saved cannot be right.
    Damaged(Damaged),
    /// It cannot be saved now.
    Busy(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hypervisor(error) => error.fmt(f),
            Self::Boot(error) => error.fmt(f),
            Self::Windows(error) => error.fmt(f),
            Self::Damaged(error) => error.fmt(f),
            Self::Size(problem) | Self::Busy(problem) => f.write_str(problem),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// Whether the same may work another time, when Windows has more memory to give.
    fn may_pass(&self) -> bool {
        matches!(self, Self::Windows(error) if error.kind() == ErrorKind::OutOfMemory)
    }
}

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

impl From<Damaged> for Error {
    fn from(error: Damaged) -> Self {
        Self::Damaged(error)
    }
}

impl From<OutOfRange> for Error {
    fn from(_: OutOfRange) -> Self {
        Self::Boot(boot::Error::NotEnoughMemory)
    }
}

/// How a machine begins.
pub enum Start<'a> {
    /// It is switched on.
    Linux(Linux<'a>),
    /// It goes on from where one was saved that was made of the same things.
    Saved(Saved),
}

/// What the machine is made of.
pub struct Spec<'a> {
    pub processors: u32,
    /// In bytes; whole pages of 4 KB.
    pub memory: u64,
    pub start: Start<'a>,
    /// Where it writes itself down when it is told to [save](Ending::Save).
    pub shelf: Option<Shelf>,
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

impl Kept for State {
    fn keep(&mut self, record: &mut Record) {
        record.keep([&mut self.registers, &mut self.wide, &mut self.interrupts]);
    }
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

    fn cpuid(&self, leaf: u32, subleaf: u32, default: [u32; 4]) -> [u32; 4] {
        cpuid::answer(leaf, subleaf, default)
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
            say!("no shared memory: {error}");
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
        let sent = self.0.interrupt(&Interrupt {
            vector: message.vector,
            destination: message.destination,
            logical: message.logical,
            level: message.level,
            delivery,
        });
        if let Err(error) = sent {
            trace!("interrupt {:#x} for processor {:#x}: {error}", message.vector, message.destination);
        }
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

/// Who draws, and the channels through which the guest says what.
struct Drawing {
    renderer: Arc<dyn Renderer>,
    channels: Shared<SharedMemory>,
}

impl Drawing {
    /// Has everything that draws pause. That takes as long as it takes them to do what the guest has sent.
    fn pause(&self, most: Duration) -> Result<(), Error> {
        let end = Instant::now() + most;
        let channels = lock(&self.channels).channels();
        channels.iter().for_each(|channel| channel.pause());
        let all = channels.iter().all(|channel| channel.has_paused(end));
        if all { Ok(()) } else { Err(Error::Busy("a program has not finished what it is drawing")) }
    }

    /// Takes that back.
    fn go_on(&self) {
        lock(&self.channels).channels().iter().for_each(|channel| channel.go_on());
    }

    /// Has everything go on that was loaded, before the guest does.
    fn resume(&self) {
        self.renderer.resume();
        lock(&self.channels).channels().iter().for_each(|channel| channel.resume());
    }
}

/// How long the programs in the guest have to finish what they are drawing.
const PAUSE: Duration = Duration::from_secs(10);

/// The same for those that have only just begun, when the guest no longer runs.
const LAST_PAUSE: Duration = Duration::from_secs(1);

/// If after this time everything has not stopped and been looked at, something hangs, and the machine ends like one
/// whose plug is pulled. After that it takes as long as the disk needs.
const STOPPING_MOST: Duration = Duration::from_secs(60);

/// A machine that is ready to start.
pub struct Machine {
    partition: Arc<Partition>,
    processors: Vec<Vcpu>,
    workers: Vec<Worker>,
    old_sound: Option<Shared<Hda>>,
    drawing: Option<Drawing>,
    board: Board,
    serial: Shared<Serial>,
    switch: Switch,
    shelf: Option<Shelf>,
    /// Once it is stopped to be saved, until it is, or goes on.
    saving: Option<Saving>,
    /// Until everything has stopped. See [`end_unless_stopped`].
    stopping: Option<Sender<()>>,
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
        let memory = match &spec.start {
            Start::Linux(_) => GuestMemory::new(spec.memory).ok_or(std::io::Error::from(ErrorKind::OutOfMemory))?,
            Start::Saved(saved) if saved.memory.pages().size() == spec.memory => saved.memory.clone(),
            Start::Saved(_) => return Err(Damaged.into()),
        };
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
        let mut drawing = None;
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
            let shared = SharedMemory::new(address as u32, memory.clone(), area, renderer.clone());
            let channels = Arc::new(Mutex::new(shared));
            devices.add(address, u64::from(shared::REGISTERS_SIZE), channels.clone());
            bus.add(layout::SHARED_MEMORY_SLOT, channels.clone());
            drawing = Some(Drawing { renderer, channels });
            Some(start)
        } else {
            None
        };
        ports.add(u64::from(pci::PORTS), u64::from(pci::PORTS_SIZE), Arc::new(Mutex::new(bus)));

        let processors = (0..spec.processors).map(|index| partition.processor(index)).collect::<Result<Vec<_>, _>>()?;
        // The counters of all processors run as one, so the first one speaks for all.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let clock = Clock::new(processors[0].tsc()?, partition.tsc_frequency()?, now);
        let board = Board { memory, ports, devices, io_apic, clock };
        let (shelf, saving, stopping) = (spec.shelf, None, None);
        let mut machine =
            Self { partition, processors, workers, old_sound, drawing, board, serial, switch, shelf, saving, stopping };
        let ready = match spec.start {
            Start::Linux(linux) => machine.switch_on(&linux, area),
            // If it does not work now, it would not work the next time either, unless this PC is only busy.
            Start::Saved(saved) => machine.go_on(saved).inspect_err(|error| {
                if !error.may_pass() {
                    machine.clear_shelf();
                }
            }),
        };
        if let Err(error) = ready {
            // As in `run`.
            std::mem::forget(machine);
            return Err(error);
        }
        Ok(machine)
    }

    /// Readies it to start a kernel. `area` is where shared memory appears.
    fn switch_on(&mut self, linux: &Linux<'_>, area: Option<u64>) -> Result<(), Error> {
        let memory = &self.board.memory;
        memory.write(layout::FIRMWARE_START, &power::FIRMWARE)?;
        let tables = acpi::write(memory, self.processors.len() as u32, area)?;
        let entry = linux.load(memory, tables)?;
        let (first, others) = self.processors.split_first_mut().expect("at least one processor");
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
        self.fetch();
        Ok(())
    }

    /// Readies it to go on.
    fn go_on(&mut self, saved: Saved) -> Result<(), Error> {
        let Saved { mut record, pictures, filling, .. } = saved;
        self.partition.stop_time()?;
        if let Some(drawing) = &self.drawing {
            let mut drawn = Vec::<u8>::new();
            drawn.keep(&mut record);
            drawing.renderer.load(&drawn, pictures)?;
        }
        let mut states = Vec::new();
        self.keep(&mut record, &mut states);
        if record.is_short() {
            return Err(std::io::Error::from(ErrorKind::OutOfMemory).into());
        }
        record.check()?;
        if states.len() != self.processors.len() {
            return Err(Damaged.into());
        }
        for (processor, state) in self.processors.iter_mut().zip(&states) {
            processor.load(state)?;
        }
        filling.join().unwrap_or_else(|panic| resume_unwind(panic))?;
        self.fetch();
        if let Some(drawing) = &self.drawing {
            drawing.resume();
        }
        self.board.ports.resume();
        self.board.devices.resume();
        // Whether a device had already heard that there is something to do is forgotten.
        self.bells().iter().for_each(|bell| bell.ring());
        // From here on the guest changes its disks.
        self.shelf.as_ref().map_or(Ok(()), Shelf::clear)?;
        Ok(self.partition.go_on()?)
    }

    fn clear_shelf(&self) {
        if let Some(Err(problem)) = self.shelf.as_ref().map(Shelf::clear) {
            say!("cannot throw away what was saved: {problem}");
        }
    }

    /// Puts all of its memory at hand. It works without this too, only slower at first.
    fn fetch(&self) {
        const PART: u64 = 1 << 26;
        let parts = |region: &Region| {
            let (start, size) = (region.address, region.size);
            (0..size.div_ceil(PART)).map(move |index| (start + index * PART, PART.min(size - index * PART)))
        };
        let parts: Vec<_> = self.board.memory.regions().iter().flat_map(parts).collect();
        let partition = &*self.partition;
        let fetch = |index: usize| partition.fetch(parts[index].0, parts[index].1);
        if let Err(problem) = together(parts.len(), || Ok(fetch)) {
            trace!("the memory is not at hand: {problem}");
        }
    }

    /// Everything that it has to remember, besides its memory and what was drawn.
    fn keep(&mut self, record: &mut Record, processors: &mut Vec<State>) {
        record.keep([&mut self.board.ports, &mut self.board.devices]);
        Worker::keep_all(&mut self.workers, record);
        record.keep([&mut self.board.clock, processors]);
    }

    /// Gets everything ready to be saved, while the guest still runs. If that does not work, it notices nothing.
    fn prepare(&self) -> Result<Saving, Error> {
        let shelf = self.shelf.as_ref().ok_or(Error::Busy("there is no place for it"))?;
        if let Some(trouble) = self.drawing.as_ref().and_then(|drawing| drawing.renderer.trouble()) {
            return Err(Error::Busy(trouble));
        }
        let saving = shelf.begin(self.board.memory.pages().size())?;
        if let Some(drawing) = &self.drawing {
            // The second time is for those that begin to draw while the others finish.
            drawing.pause(PAUSE).and_then(|()| drawing.pause(PAUSE))?;
        }
        Ok(saving)
    }

    /// It cannot be saved, and goes on.
    fn refuse(&self, problem: &Error) {
        say!("it cannot be saved, and goes on: {problem}");
        self.clear_shelf();
        if let Some(drawing) = &self.drawing {
            drawing.go_on();
        }
        self.switch.go_on(problem.to_string());
    }

    /// Writes it down. All its threads have ended, and whatever draws has paused. It cannot be used after this.
    fn save(&mut self, saving: Saving) -> Result<(), Error> {
        self.partition.stop_time()?;
        let mut states = self.processors.iter_mut().map(Vcpu::save).collect::<Result<Vec<_>, _>>()?;
        let mut others = Record::default();
        self.keep(&mut others, &mut states);
        // Only now nobody draws any more. But it is the first thing needed to go on.
        let mut record = Record::default();
        if let Some(drawing) = &self.drawing {
            drawing.renderer.save(saving.pictures()?)?.keep(&mut record);
        }
        record.add(others);
        // This closes the guest's disks.
        self.workers.clear();
        self.stopping = None;
        Ok(saving.finish(&self.board.memory, record)?)
    }

    /// What wakes the threads of its devices.
    fn bells(&self) -> Vec<Arc<dyn Bell>> {
        let sound = self.old_sound.as_ref().map(|card| lock(card).bell());
        self.workers.iter().map(Worker::bell).chain(sound).collect()
    }

    /// Ends the machine from outside while it runs.
    pub fn switch(&self) -> Switch {
        self.switch.clone()
    }

    /// Types into the serial port while the machine runs.
    pub fn serial(&self) -> Shared<Serial> {
        self.serial.clone()
    }

    /// Runs the machine until it ends. When it is told to save itself it does, and then the program has to end too. If
    /// it cannot, it goes on.
    pub fn run(mut self) -> Ending {
        let ending = loop {
            let ending = self.run_on();
            let Some(saving) = self.saving.take() else { return ending };
            if ending != Ending::Save {
                break ending;
            }
            // Some may have begun to draw just before the processors stopped.
            if let Some(Err(problem)) = self.drawing.as_ref().map(|drawing| drawing.pause(LAST_PAUSE)) {
                drop(saving);
                self.stopping = None;
                self.refuse(&problem);
                continue;
            }
            match self.save(saving) {
                Ok(()) => break Ending::Saved,
                Err(problem) => break Ending::Broken(format!("the machine was not saved: {problem}")),
            }
        };
        // This closes the guest's disks.
        self.workers.clear();
        if ending != Ending::Saved {
            // Half a machine is of no use, and it may be what has filled the disk.
            self.clear_shelf();
        }
        // Whoever draws still pauses, and would keep us waiting for ever. Windows takes back everything at once.
        std::mem::forget(self);
        ending
    }

    /// Runs it until its processors and devices have stopped.
    fn run_on(&mut self) -> Ending {
        const THREADS: &str = "Windows starts a thread for every processor and device";
        let bells = self.bells();
        let mut saving = None;
        let (workers, processors) = (std::mem::take(&mut self.workers), std::mem::take(&mut self.processors));
        let (over, switch, board) = (&AtomicBool::new(false), &self.switch, &self.board);
        let (workers, processors) = std::thread::scope(|scope| {
            let device = |(index, mut worker): (usize, Worker)| {
                let turns = move || {
                    // A panic in a device must end the machine, not leave it waiting for ever.
                    let _end = EndOnPanic(switch);
                    while !over.load(Ordering::Acquire) {
                        worker.turn();
                    }
                    worker
                };
                Builder::new().name(format!("device {index}")).spawn_scoped(scope, turns).expect(THREADS)
            };
            let processor = |mut processor: Vcpu| {
                let runs = move || {
                    let _end = EndOnPanic(switch);
                    let problem = match processor.run(board) {
                        Ok(Stop::Canceled) => return processor,
                        Ok(Stop::TripleFault { rip }) => format!("the guest crashed at 0x{rip:X}"),
                        Ok(Stop::Unexpected { reason, rip }) => {
                            format!("the hypervisor stopped the guest at 0x{rip:X} (reason 0x{reason:X})")
                        }
                        Err(error) => error.to_string(),
                    };
                    switch.end(Ending::Broken(format!("processor {}: {problem}", processor.index())));
                    processor
                };
                Builder::new().name("processor".to_string()).spawn_scoped(scope, runs).expect(THREADS)
            };
            let workers: Vec<_> = workers.into_iter().enumerate().map(device).collect();
            if let Some(card) = &self.old_sound {
                let turns = move || {
                    let _end = EndOnPanic(switch);
                    let bell = lock(card).bell();
                    while !over.load(Ordering::Acquire) {
                        Hda::turn(card, &*bell);
                    }
                };
                Builder::new().name("sound card".to_string()).spawn_scoped(scope, turns).expect(THREADS);
            }
            let processors: Vec<_> = processors.into_iter().map(processor).collect();

            while switch.wait() == Ending::Save && saving.is_none() {
                match self.prepare() {
                    Ok(prepared) => saving = Some((prepared, end_unless_stopped())),
                    Err(problem) => self.refuse(&problem),
                }
            }
            for index in 0..processors.len() as u32 {
                // It fails for a processor that has already ended.
                let _ = self.partition.cancel(index);
            }
            let processors = all(processors);
            over.store(true, Ordering::Release);
            bells.iter().for_each(|bell| bell.ring());
            (all(workers), processors)
        });
        (self.workers, self.processors) = (workers, processors);
        (self.saving, self.stopping) = saving.unzip();
        self.switch.wait()
    }
}

/// Waits for threads, and gets back what they worked with. One that broke has ended the machine.
fn all<T>(threads: Vec<ScopedJoinHandle<'_, T>>) -> Vec<T> {
    threads.into_iter().filter_map(|thread| thread.join().ok()).collect()
}

/// Ends the program if what this returns is still there after [`STOPPING_MOST`].
fn end_unless_stopped() -> Sender<()> {
    let (stopping, stopped) = channel();
    std::thread::spawn(move || {
        if stopped.recv_timeout(STOPPING_MOST) == Err(RecvTimeoutError::Timeout) {
            say!("the machine was not saved: it does not stop");
            oe_win::process::end(1);
        }
    });
    stopping
}

struct EndOnPanic<'a>(&'a Switch);

impl Drop for EndOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.end(Ending::Broken("a device of the machine failed".to_string()));
        }
    }
}
