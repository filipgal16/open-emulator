//! One virtual machine: its settings, its memory, and the interrupts sent into it.

use std::any::Any;
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, Mutex, PoisonError};

use windows_sys::Win32::System::Hypervisor::*;

use crate::api::{Api, api, fetching, saving};
use crate::{Result, Vcpu, capability, check};

/// What has to be known before the machine exists.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// How many processors it has.
    pub processors: u32,
    /// The `cpuid` leaves that [`Outside::cpuid`](crate::Outside::cpuid) answers. Windows answers the
    /// others by itself, without a stop.
    pub cpuid_leaves: Vec<u32>,
}

/// What the guest may do with a piece of memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWriteExecute,
}

/// How an interrupt picks the processor it goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    #[default]
    Fixed,
    LowestPriority,
    Nmi,
}

/// An interrupt for one or more processors, as an interrupt message describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Interrupt {
    pub vector: u8,
    pub destination: u32,
    /// The destination is a set of processors, not the number of one.
    pub logical: bool,
    /// It lasts until the device is served. The guest's "done" is then reported back.
    pub level: bool,
    pub delivery: Delivery,
}

/// A write that sets an event in this process and never stops the processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Doorbell {
    pub address: u64,
    /// The width of the write, in bytes.
    pub size: u32,
    /// Only this value counts; without one, every value does.
    pub value: Option<u64>,
}

impl Doorbell {
    fn raw(&self) -> WHV_DOORBELL_MATCH_DATA {
        const MATCH_VALUE: u32 = 1;
        const MATCH_SIZE: u32 = 2;
        WHV_DOORBELL_MATCH_DATA {
            GuestAddress: self.address,
            Value: self.value.unwrap_or(0),
            Length: self.size,
            _bitfield: MATCH_SIZE | if self.value.is_some() { MATCH_VALUE } else { 0 },
        }
    }
}

/// One virtual machine. It goes away when the last user of it does, processors included.
pub struct Partition {
    pub(crate) handle: WHV_PARTITION_HANDLE,
    pub(crate) api: &'static Api,
    /// What must not go away before the partition does.
    kept: Mutex<Vec<Box<dyn Any + Send>>>,
}

// SAFETY: the handle is a number to the hypervisor, whose functions may be called from any thread.
unsafe impl Send for Partition {}
// SAFETY: as above.
unsafe impl Sync for Partition {}

impl Partition {
    pub fn new(config: &Config) -> Result<Arc<Self>> {
        crate::availability()?;
        let api = api()?;
        let mut handle = 0;
        // SAFETY: `handle` receives the new partition.
        check("WHvCreatePartition", unsafe { (api.WHvCreatePartition)(&mut handle) })?;
        // From here on, dropping it deletes the partition.
        let partition = Self { handle, api, kept: Mutex::default() };

        partition.set(WHvPartitionPropertyCodeProcessorCount, &config.processors)?;
        partition.set(WHvPartitionPropertyCodeLocalApicEmulationMode, &WHvX64LocalApicEmulationModeX2Apic)?;
        const CPUID_EXITS: u64 = 1;
        const MSR_EXITS: u64 = 1 << 1;
        const HYPERCALL_EXITS: u64 = 1 << 5;
        partition.set(WHvPartitionPropertyCodeExtendedVmExits, &(CPUID_EXITS | MSR_EXITS | HYPERCALL_EXITS))?;
        // Stop for the registers Windows does not know, and for no others.
        const UNHANDLED_MSRS: u64 = 1;
        partition.set(WHvPartitionPropertyCodeX64MsrExitBitmap, &UNHANDLED_MSRS)?;
        if !config.cpuid_leaves.is_empty() {
            partition.set_slice(WHvPartitionPropertyCodeCpuidExitList, &config.cpuid_leaves)?;
        }
        // SAFETY: the partition exists and is not set up yet.
        check("WHvSetupPartition", unsafe { (api.WHvSetupPartition)(handle) })?;
        Ok(Arc::new(partition))
    }

    fn set<T: Copy>(&self, property: WHV_PARTITION_PROPERTY_CODE, value: &T) -> Result<()> {
        self.set_slice(property, std::slice::from_ref(value))
    }

    fn set_slice<T: Copy>(&self, property: WHV_PARTITION_PROPERTY_CODE, values: &[T]) -> Result<()> {
        // SAFETY: the buffer is `values`, with its real size.
        let result = unsafe {
            (self.api.WHvSetPartitionProperty)(self.handle, property, values.as_ptr().cast(), size_of_val(values) as u32)
        };
        check("WHvSetPartitionProperty", result)
    }

    /// Shows `size` bytes of this process's memory to the guest at `address`. All three are whole
    /// pages of 4 KB.
    ///
    /// # Safety
    /// The memory has to stay valid until it is unmapped or the partition is gone, and the guest's
    /// processors may change it at any moment, so nothing may hold a Rust reference into it.
    pub unsafe fn map(&self, host: *mut u8, address: u64, size: u64, access: Access) -> Result<()> {
        let flags = match access {
            Access::ReadOnly => WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagExecute,
            Access::ReadWriteExecute => WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute,
        };
        // SAFETY: the caller vouches for the memory.
        check("WHvMapGpaRange", unsafe { (self.api.WHvMapGpaRange)(self.handle, host.cast(), address, size, flags) })
    }

    /// Puts memory that was [mapped](Partition::map) at hand. Without this the hypervisor looks up each page only when
    /// the guest first touches it, and every time the guest waits ten times as long as this takes for one page.
    pub fn fetch(&self, address: u64, size: u64) -> Result<()> {
        let range = WHV_MEMORY_RANGE_ENTRY { GuestAddress: address, SizeInBytes: size };
        let advice = WHV_ADVISE_GPA_RANGE_POPULATE { Flags: Default::default(), AccessType: WHvMemoryAccessWrite };
        // SAFETY: there is one range, and the advice is of the kind that goes with this code.
        let result = unsafe {
            let (advice, size) = ((&raw const advice).cast(), size_of_val(&advice) as u32);
            (fetching()?.WHvAdviseGpaRange)(self.handle, &range, 1, WHvAdviseGpaRangeCodePopulate, advice, size)
        };
        check("WHvAdviseGpaRange", result)
    }

    /// Holds on to `owner` for as long as the partition exists. For whatever owns mapped memory.
    pub fn keep(&self, owner: impl Send + 'static) {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner).push(Box::new(owner));
    }

    /// Takes memory away from the guest again.
    pub fn unmap(&self, address: u64, size: u64) -> Result<()> {
        // SAFETY: only the guest's view changes.
        check("WHvUnmapGpaRange", unsafe { (self.api.WHvUnmapGpaRange)(self.handle, address, size) })
    }

    /// Sends an interrupt into the guest. Any thread may do it, also while the processors run.
    pub fn interrupt(&self, interrupt: &Interrupt) -> Result<()> {
        let kind = match interrupt.delivery {
            Delivery::Fixed => WHvX64InterruptTypeFixed,
            Delivery::LowestPriority => WHvX64InterruptTypeLowestPriority,
            Delivery::Nmi => WHvX64InterruptTypeNmi,
        };
        let control = WHV_INTERRUPT_CONTROL {
            // Eight bits of kind, four of destination mode, four of trigger mode.
            _bitfield: kind as u64 | u64::from(interrupt.logical) << 8 | u64::from(interrupt.level) << 12,
            Destination: interrupt.destination,
            Vector: u32::from(interrupt.vector),
        };
        // SAFETY: `control` lives through the call and its size is right.
        let result = unsafe {
            (self.api.WHvRequestInterrupt)(self.handle, &control, size_of::<WHV_INTERRUPT_CONTROL>() as u32)
        };
        check("WHvRequestInterrupt", result)
    }

    /// Sets `event` whenever the guest makes the write that `doorbell` describes.
    pub fn ring(&self, doorbell: &Doorbell, event: &impl AsRawHandle) -> Result<()> {
        // SAFETY: the hypervisor takes its own reference to the event.
        let result = unsafe {
            (self.api.WHvRegisterPartitionDoorbellEvent)(self.handle, &doorbell.raw(), event.as_raw_handle())
        };
        check("WHvRegisterPartitionDoorbellEvent", result)
    }

    /// Ends what [`Partition::ring`] began.
    pub fn unring(&self, doorbell: &Doorbell) -> Result<()> {
        // SAFETY: only the description is read.
        let result = unsafe { (self.api.WHvUnregisterPartitionDoorbellEvent)(self.handle, &doorbell.raw()) };
        check("WHvUnregisterPartitionDoorbellEvent", result)
    }

    /// Adds processor number `index`, counted from zero.
    pub fn processor(self: &Arc<Self>, index: u32) -> Result<Vcpu> {
        Vcpu::new(Arc::clone(self), index)
    }

    /// Makes processor `index` come back from [`Vcpu::run`]: at once if it runs, else the next time.
    pub fn cancel(&self, index: u32) -> Result<()> {
        // SAFETY: any thread may call it at any time.
        let result = unsafe { (self.api.WHvCancelRunVirtualProcessor)(self.handle, index, 0) };
        check("WHvCancelRunVirtualProcessor", result)
    }

    /// Stops the guest's time: the counters of all processors, and their timers. None of them may run.
    pub fn stop_time(&self) -> Result<()> {
        // SAFETY: the partition exists.
        check("WHvSuspendPartitionTime", unsafe { (saving()?.WHvSuspendPartitionTime)(self.handle) })
    }

    /// Has the guest's time go on from where it stands.
    pub fn go_on(&self) -> Result<()> {
        // SAFETY: the partition exists.
        check("WHvResumePartitionTime", unsafe { (saving()?.WHvResumePartitionTime)(self.handle) })
    }

    /// How many times a second the guest's time stamp counter ticks.
    pub fn tsc_frequency(&self) -> Result<u64> {
        capability(self.api, WHvCapabilityCodeProcessorClockFrequency)
    }
}

impl Drop for Partition {
    fn drop(&mut self) {
        // SAFETY: nobody else has the handle any more: every processor holds a reference to `self`.
        // What was kept is dropped after this.
        unsafe { (self.api.WHvDeletePartition)(self.handle) };
    }
}
