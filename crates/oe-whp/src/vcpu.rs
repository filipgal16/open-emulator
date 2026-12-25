//! One virtual processor, and everything the guest finds outside its memory.

// The bindings keep Microsoft's own spelling of the constants matched on below.
#![allow(non_upper_case_globals)]

use std::sync::Arc;

use windows_sys::Win32::Foundation::{E_FAIL, S_OK};
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::core::HRESULT;

use crate::{Error, Partition, Result, check};

/// What lies outside the guest's memory: its ports, its devices, and the registers and `cpuid` leaves
/// that Windows does not answer by itself. All processors call it, at the same time.
pub trait Outside: Sync {
    /// Reads 1, 2 or 4 bytes from a port.
    fn port_read(&self, port: u16, data: &mut [u8]);
    fn port_write(&self, port: u16, data: &[u8]);
    /// Reads up to 8 bytes from an address with no memory behind it.
    fn memory_read(&self, address: u64, data: &mut [u8]);
    fn memory_write(&self, address: u64, data: &[u8]);
    /// Reads a model-specific register; `None` if there is no such register.
    fn msr_read(&self, processor: u32, register: u32) -> Option<u64>;
    /// Writes one; `false` if there is no such register.
    fn msr_write(&self, processor: u32, register: u32, value: u64) -> bool;
    /// Answers one of [`Config::cpuid_leaves`](crate::Config::cpuid_leaves). `default` is what Windows
    /// would say; all four are in the order `eax`, `ebx`, `ecx`, `edx`.
    fn cpuid(&self, leaf: u32, subleaf: u32, default: [u32; 4]) -> [u32; 4];
    /// Answers a call the guest makes to its hypervisor; the result goes into `rax`.
    fn hypercall(&self, number: u64) -> u64;
    /// The guest is done with a level interrupt.
    fn end_of_interrupt(&self, vector: u8);
}

/// Why a processor came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Someone called [`Partition::cancel`].
    Canceled,
    /// The guest broke so badly that a real processor would reset itself.
    TripleFault { rip: u64 },
    /// Windows gave a reason this crate does not know what to do with.
    Unexpected { reason: i32, rip: u64 },
}

/// The state a 64-bit kernel is started in: paging on, and every segment covering everything.
#[derive(Debug, Clone, Copy)]
pub struct LongMode {
    pub entry: u64,
    /// The register that carries the kernel's first argument (`rsi`).
    pub argument: u64,
    /// Where the page tables start.
    pub page_table: u64,
    /// Where the segment descriptors are: code in slot 2, data in slot 3, the task segment in slot 4.
    pub segments: u64,
    pub segments_size: u16,
}

/// The hypervisor wants register values on 16-byte boundaries, which the bindings do not say.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub(crate) struct Value(pub(crate) WHV_REGISTER_VALUE);

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        // The upper half has to be zero: some registers are 128 bits wide.
        Self(WHV_REGISTER_VALUE { Reg128: WHV_UINT128 { Anonymous: WHV_UINT128_0 { Low64: value, High64: 0 } } })
    }
}

/// One virtual processor.
pub struct Vcpu {
    pub(crate) partition: Arc<Partition>,
    pub(crate) index: u32,
    emulator: Emulator,
}

impl Vcpu {
    pub(crate) fn new(partition: Arc<Partition>, index: u32) -> Result<Self> {
        let emulator = Emulator::new(&partition)?;
        // SAFETY: the partition exists and is set up.
        let result = unsafe { (partition.api.WHvCreateVirtualProcessor)(partition.handle, index, 0) };
        check("WHvCreateVirtualProcessor", result)?;
        Ok(Self { partition, index, emulator })
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    /// Readies the processor to start a 64-bit kernel.
    pub fn start_in_long_mode(&mut self, start: &LongMode) -> Result<()> {
        // Present, accessed, whole address space: read+execute in 64-bit mode, read+write, and a busy
        // 64-bit task segment.
        let segment = |selector: u16, attributes: u16, limit: u32| {
            Value(WHV_REGISTER_VALUE {
                Segment: WHV_X64_SEGMENT_REGISTER {
                    Base: 0,
                    Limit: limit,
                    Selector: selector,
                    Anonymous: WHV_X64_SEGMENT_REGISTER_0 { Attributes: attributes },
                },
            })
        };
        let code = segment(0x10, 0xA09B, u32::MAX);
        let data = segment(0x18, 0xC093, u32::MAX);
        let task = segment(0x20, 0x008B, 0xFFFF);
        let descriptors = Value(WHV_REGISTER_VALUE {
            Table: WHV_X64_TABLE_REGISTER { Pad: [0; 3], Limit: start.segments_size - 1, Base: start.segments },
        });
        const PROTECTED_PAGED: u64 = 1 << 31 | 1 << 5 | 1 << 4 | 1 << 1 | 1;
        const LARGE_ADDRESSES: u64 = 1 << 5;
        const LONG_MODE_ACTIVE: u64 = 1 << 10 | 1 << 8;
        self.set(&[
            (WHvX64RegisterCs, code),
            (WHvX64RegisterDs, data),
            (WHvX64RegisterEs, data),
            (WHvX64RegisterFs, data),
            (WHvX64RegisterGs, data),
            (WHvX64RegisterSs, data),
            (WHvX64RegisterTr, task),
            (WHvX64RegisterGdtr, descriptors),
            (WHvX64RegisterCr3, start.page_table.into()),
            (WHvX64RegisterCr4, LARGE_ADDRESSES.into()),
            (WHvX64RegisterCr0, PROTECTED_PAGED.into()),
            (WHvX64RegisterEfer, LONG_MODE_ACTIVE.into()),
            (WHvX64RegisterRip, start.entry.into()),
            (WHvX64RegisterRsi, start.argument.into()),
            (WHvX64RegisterRflags, 2.into()),
            // All but the first would wait for another one to start them.
            (WHvRegisterInternalActivityState, 0.into()),
        ])
    }

    /// Readies the processor to wait until another one starts it.
    pub fn wait_for_startup(&mut self) -> Result<()> {
        const STARTUP_SUSPEND: u64 = 1;
        self.set(&[(WHvRegisterInternalActivityState, STARTUP_SUSPEND.into())])
    }

    /// The guest's time stamp counter, now.
    pub fn tsc(&self) -> Result<u64> {
        self.get(WHvX64RegisterTsc)
    }

    /// Runs the guest and answers it through `outside` until something ends the run.
    pub fn run(&mut self, outside: &dyn Outside) -> Result<Stop> {
        // SAFETY: the exit context is plain data, for which all zeros is a value.
        let mut exit: WHV_RUN_VP_EXIT_CONTEXT = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: the buffer is `exit`, with its real size. `&mut self` keeps a second thread from
            // running the same processor.
            let result = unsafe {
                (self.partition.api.WHvRunVirtualProcessor)(
                    self.partition.handle,
                    self.index,
                    (&raw mut exit).cast(),
                    size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )
            };
            check("WHvRunVirtualProcessor", result)?;
            let rip = exit.VpContext.Rip;
            // SAFETY (each access to the union): the exit reason says which member Windows filled in.
            match exit.ExitReason {
                WHvRunVpExitReasonX64IoPortAccess => {
                    self.port(&exit.VpContext, unsafe { &exit.Anonymous.IoPortAccess }, outside)?;
                }
                WHvRunVpExitReasonMemoryAccess => {
                    self.emulator.memory(self, &exit.VpContext, unsafe { &exit.Anonymous.MemoryAccess }, outside)?;
                }
                WHvRunVpExitReasonX64MsrAccess => {
                    self.msr(&exit.VpContext, unsafe { &exit.Anonymous.MsrAccess }, outside)?;
                }
                WHvRunVpExitReasonX64Cpuid => {
                    self.cpuid(&exit.VpContext, unsafe { &exit.Anonymous.CpuidAccess }, outside)?;
                }
                WHvRunVpExitReasonHypercall => {
                    let answer = outside.hypercall(unsafe { exit.Anonymous.Hypercall.Rax });
                    // Both forms of the instruction are three bytes long; Windows leaves the length out.
                    self.set(&[(WHvX64RegisterRip, (rip + 3).into()), (WHvX64RegisterRax, answer.into())])?;
                }
                WHvRunVpExitReasonX64ApicEoi => {
                    outside.end_of_interrupt(unsafe { exit.Anonymous.ApicEoi.InterruptVector } as u8);
                }
                WHvRunVpExitReasonCanceled => return Ok(Stop::Canceled),
                WHvRunVpExitReasonUnrecoverableException => return Ok(Stop::TripleFault { rip }),
                reason => return Ok(Stop::Unexpected { reason, rip }),
            }
        }
    }

    /// The address of the instruction after the one that stopped the processor.
    fn next(context: &WHV_VP_EXIT_CONTEXT) -> u64 {
        context.Rip + u64::from(context._bitfield & 0xF)
    }

    fn port(&self, context: &WHV_VP_EXIT_CONTEXT, access: &WHV_X64_IO_PORT_ACCESS_CONTEXT, outside: &dyn Outside) -> Result<()> {
        // SAFETY: every bit pattern is a number.
        let info = unsafe { access.AccessInfo.AsUINT32 };
        let (is_write, size, string_or_repeat) = (info & 1 != 0, (info >> 1 & 7) as usize, info >> 4 & 3 != 0);
        // Copying between a port and memory needs the guest's page tables; the library does that. A
        // plain read or write is answered here, which saves its four extra calls.
        if string_or_repeat || !matches!(size, 1 | 2 | 4) {
            return self.emulator.port(self, context, access, outside);
        }
        let next = Self::next(context);
        if is_write {
            outside.port_write(access.PortNumber, &access.Rax.to_le_bytes()[..size]);
            return self.set(&[(WHvX64RegisterRip, next.into())]);
        }
        let mut data = [0; 8];
        outside.port_read(access.PortNumber, &mut data[..size]);
        let read = u64::from_le_bytes(data);
        // A 32-bit result clears the upper half of the register; narrower ones leave the rest alone.
        let rax = match size {
            1 => access.Rax & !0xFF | read,
            2 => access.Rax & !0xFFFF | read,
            _ => read,
        };
        self.set(&[(WHvX64RegisterRip, next.into()), (WHvX64RegisterRax, rax.into())])
    }

    fn msr(&self, context: &WHV_VP_EXIT_CONTEXT, access: &WHV_X64_MSR_ACCESS_CONTEXT, outside: &dyn Outside) -> Result<()> {
        // SAFETY: every bit pattern is a number.
        let is_write = unsafe { access.AccessInfo.AsUINT32 } & 1 != 0;
        let next = Self::next(context);
        if is_write {
            let value = access.Rdx << 32 | access.Rax & 0xFFFF_FFFF;
            if outside.msr_write(self.index, access.MsrNumber, value) {
                return self.set(&[(WHvX64RegisterRip, next.into())]);
            }
        } else if let Some(value) = outside.msr_read(self.index, access.MsrNumber) {
            return self.set(&[
                (WHvX64RegisterRip, next.into()),
                (WHvX64RegisterRax, (value & 0xFFFF_FFFF).into()),
                (WHvX64RegisterRdx, (value >> 32).into()),
            ]);
        }
        self.general_protection_fault()
    }

    /// Answers a register that does not exist the way a real processor does.
    fn general_protection_fault(&self) -> Result<()> {
        const PENDING: u32 = 1;
        const WITH_ERROR_CODE: u32 = 1 << 8;
        const GENERAL_PROTECTION: u32 = 13 << 16;
        let event = WHV_X64_PENDING_EXCEPTION_EVENT {
            Anonymous: WHV_X64_PENDING_EXCEPTION_EVENT_0 {
                _bitfield: PENDING | WITH_ERROR_CODE | GENERAL_PROTECTION,
                ErrorCode: 0,
                ExceptionParameter: 0,
            },
        };
        self.set(&[(WHvRegisterPendingEvent, Value(WHV_REGISTER_VALUE { ExceptionEvent: event }))])
    }

    fn cpuid(&self, context: &WHV_VP_EXIT_CONTEXT, access: &WHV_X64_CPUID_ACCESS_CONTEXT, outside: &dyn Outside) -> Result<()> {
        let default = [access.DefaultResultRax, access.DefaultResultRbx, access.DefaultResultRcx, access.DefaultResultRdx];
        let [eax, ebx, ecx, edx] = outside.cpuid(access.Rax as u32, access.Rcx as u32, default.map(|value| value as u32));
        self.set(&[
            (WHvX64RegisterRip, Self::next(context).into()),
            (WHvX64RegisterRax, u64::from(eax).into()),
            (WHvX64RegisterRbx, u64::from(ebx).into()),
            (WHvX64RegisterRcx, u64::from(ecx).into()),
            (WHvX64RegisterRdx, u64::from(edx).into()),
        ])
    }

    fn set(&self, registers: &[(WHV_REGISTER_NAME, Value)]) -> Result<()> {
        // No caller sets more than this many at once, and the answer to every exit goes through here.
        const MOST: usize = 16;
        let mut names = [0; MOST];
        let mut values = [Value::from(0); MOST];
        for (slot, (name, value)) in registers.iter().enumerate() {
            names[slot] = *name;
            values[slot] = *value;
        }
        // SAFETY: both arrays hold at least `registers.len()` entries, or the loop above had panicked.
        let result = unsafe { self.set_raw(names.as_ptr(), registers.len() as u32, values.as_ptr().cast()) };
        check("WHvSetVirtualProcessorRegisters", result)
    }

    fn get(&self, name: WHV_REGISTER_NAME) -> Result<u64> {
        let mut value = Value::from(0);
        // SAFETY: one name, one value.
        let result = unsafe { self.get_raw(&name, 1, (&raw mut value).cast()) };
        check("WHvGetVirtualProcessorRegisters", result)?;
        // SAFETY: every bit pattern is a number.
        Ok(unsafe { value.0.Reg64 })
    }

    /// # Safety
    /// Both pointers lead to `count` entries.
    pub(crate) unsafe fn set_raw(&self, names: *const WHV_REGISTER_NAME, count: u32, values: *const WHV_REGISTER_VALUE) -> HRESULT {
        // SAFETY: passed on to the caller.
        unsafe { (self.partition.api.WHvSetVirtualProcessorRegisters)(self.partition.handle, self.index, names, count, values) }
    }

    /// # Safety
    /// Both pointers lead to `count` entries.
    pub(crate) unsafe fn get_raw(&self, names: *const WHV_REGISTER_NAME, count: u32, values: *mut WHV_REGISTER_VALUE) -> HRESULT {
        // SAFETY: passed on to the caller.
        unsafe { (self.partition.api.WHvGetVirtualProcessorRegisters)(self.partition.handle, self.index, names, count, values) }
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: `self` is the only user of this processor, and it is not running.
        unsafe { (self.partition.api.WHvDeleteVirtualProcessor)(self.partition.handle, self.index) };
    }
}

/// Windows' library that takes apart the instruction behind an access, calls back for the access itself
/// and puts the result where the instruction wants it.
struct Emulator {
    handle: *mut core::ffi::c_void,
    api: &'static crate::api::Api,
}

// SAFETY: the library keeps no state per thread; the handle is used by one thread at a time because
// it belongs to a `Vcpu`.
unsafe impl Send for Emulator {}

/// What the library hands back to the callbacks.
struct Call<'a> {
    vcpu: &'a Vcpu,
    outside: &'a dyn Outside,
}

impl Emulator {
    fn new(partition: &Partition) -> Result<Self> {
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(on_port),
            WHvEmulatorMemoryCallback: Some(on_memory),
            WHvEmulatorGetVirtualProcessorRegisters: Some(on_get),
            WHvEmulatorSetVirtualProcessorRegisters: Some(on_set),
            WHvEmulatorTranslateGvaPage: Some(on_translate),
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: the library copies the callbacks and fills in the handle.
        let result = unsafe { (partition.api.WHvEmulatorCreateEmulator)(&callbacks, &mut handle) };
        check("WHvEmulatorCreateEmulator", result)?;
        Ok(Self { handle, api: partition.api })
    }

    fn port(&self, vcpu: &Vcpu, context: &WHV_VP_EXIT_CONTEXT, access: &WHV_X64_IO_PORT_ACCESS_CONTEXT, outside: &dyn Outside) -> Result<()> {
        let call = Call { vcpu, outside };
        let mut status = WHV_EMULATOR_STATUS { AsUINT32: 0 };
        // SAFETY: `call` outlives the call, and the callbacks read it as what it is.
        let result = unsafe {
            (self.api.WHvEmulatorTryIoEmulation)(self.handle, (&raw const call).cast(), context, access, &mut status)
        };
        check("WHvEmulatorTryIoEmulation", result)?;
        Self::succeeded(status, u64::from(access.PortNumber))
    }

    fn memory(&self, vcpu: &Vcpu, context: &WHV_VP_EXIT_CONTEXT, access: &WHV_MEMORY_ACCESS_CONTEXT, outside: &dyn Outside) -> Result<()> {
        let call = Call { vcpu, outside };
        let mut status = WHV_EMULATOR_STATUS { AsUINT32: 0 };
        // SAFETY: as above.
        let result = unsafe {
            (self.api.WHvEmulatorTryMmioEmulation)(self.handle, (&raw const call).cast(), context, access, &mut status)
        };
        check("WHvEmulatorTryMmioEmulation", result)?;
        Self::succeeded(status, access.Gpa)
    }

    fn succeeded(status: WHV_EMULATOR_STATUS, address: u64) -> Result<()> {
        // SAFETY: every bit pattern is a number.
        let status = unsafe { status.AsUINT32 };
        if status & 1 != 0 { Ok(()) } else { Err(Error::Emulation { address, status }) }
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        // SAFETY: the handle came from the library and is not used again.
        unsafe { (self.api.WHvEmulatorDestroyEmulator)(self.handle) };
    }
}

/// Runs a callback's body. A panic must not run into the library, which is not Rust: it ends the
/// program here instead, with its message printed.
macro_rules! callback {
    ($context:ident, $call:ident => $body:expr) => {{
        // SAFETY: the context is the `Call` that `Emulator::port` or `Emulator::memory` passed in.
        let $call = unsafe { &*$context.cast::<Call<'_>>() };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| $body)) {
            Ok(result) => result,
            Err(_) => std::process::abort(),
        }
    }};
}

unsafe extern "system" fn on_port(context: *const core::ffi::c_void, access: *mut WHV_EMULATOR_IO_ACCESS_INFO) -> HRESULT {
    callback!(context, call => {
        // SAFETY: the library passes a valid description.
        let access = unsafe { &mut *access };
        let size = usize::from(access.AccessSize);
        if !matches!(size, 1 | 2 | 4) {
            return E_FAIL;
        }
        let mut data = access.Data.to_le_bytes();
        if access.Direction == 0 {
            data = [0; 4];
            call.outside.port_read(access.Port, &mut data[..size]);
            access.Data = u32::from_le_bytes(data);
        } else {
            call.outside.port_write(access.Port, &data[..size]);
        }
        S_OK
    })
}

unsafe extern "system" fn on_memory(context: *const core::ffi::c_void, access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO) -> HRESULT {
    callback!(context, call => {
        // SAFETY: the library passes a valid description.
        let access = unsafe { &mut *access };
        let address = access.GpaAddress;
        let Some(data) = access.Data.get_mut(..usize::from(access.AccessSize)) else { return E_FAIL };
        if access.Direction == 0 {
            call.outside.memory_read(address, data);
        } else {
            call.outside.memory_write(address, data);
        }
        S_OK
    })
}

unsafe extern "system" fn on_get(context: *const core::ffi::c_void, names: *const WHV_REGISTER_NAME, count: u32, values: *mut WHV_REGISTER_VALUE) -> HRESULT {
    // SAFETY: the library passes `count` names and room for as many values.
    callback!(context, call => unsafe { call.vcpu.get_raw(names, count, values) })
}

unsafe extern "system" fn on_set(context: *const core::ffi::c_void, names: *const WHV_REGISTER_NAME, count: u32, values: *const WHV_REGISTER_VALUE) -> HRESULT {
    // SAFETY: the library passes `count` names and as many values.
    callback!(context, call => unsafe { call.vcpu.set_raw(names, count, values) })
}

unsafe extern "system" fn on_translate(
    context: *const core::ffi::c_void,
    address: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    outcome: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    physical: *mut u64,
) -> HRESULT {
    callback!(context, call => {
        let mut result = WHV_TRANSLATE_GVA_RESULT { ResultCode: 0, Reserved: 0 };
        let partition = &call.vcpu.partition;
        // SAFETY: the library passes room for the address and for the outcome.
        unsafe {
            let code = (partition.api.WHvTranslateGva)(partition.handle, call.vcpu.index, address, flags, &mut result, physical);
            *outcome = result.ResultCode;
            code
        }
    })
}
