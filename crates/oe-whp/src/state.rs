//! Everything a processor knows, to be written down, and to go on from later in another partition.
//!
//! The guest's time has to [stand still](crate::Partition::stop_time) all the while: the counters of all processors
//! run as one, and a timer that went off in between would be neither in what was written down nor in the guest.

// The bindings keep Microsoft's own spelling of the constants used below.
#![allow(non_upper_case_globals)]

use core::ffi::c_void;

use windows_sys::Win32::Foundation::WHV_E_INSUFFICIENT_BUFFER;
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::core::HRESULT;

use crate::api::saving;
use crate::vcpu::Value;
use crate::{Result, Vcpu, check};

/// What one processor knows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// The registers in the order in which they are set again. For each the hypervisor's number, and the lower and
    /// the upper half of its value.
    pub registers: Vec<(u32, (u64, u64))>,
    /// The wide registers that programs calculate with, as the processor itself writes them down.
    pub wide: Vec<u8>,
    /// The interrupt controller.
    pub interrupts: Vec<u8>,
}

/// What every processor has.
const ALWAYS: &[WHV_REGISTER_NAME] = &[
    WHvX64RegisterRax,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRbx,
    WHvX64RegisterRsp,
    WHvX64RegisterRbp,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
    WHvX64RegisterRip,
    WHvX64RegisterRflags,
    WHvX64RegisterCr0,
    WHvX64RegisterCr2,
    WHvX64RegisterCr3,
    WHvX64RegisterCr4,
    WHvX64RegisterCr8,
    WHvX64RegisterEfer,
    WHvX64RegisterCs,
    WHvX64RegisterDs,
    WHvX64RegisterEs,
    WHvX64RegisterFs,
    WHvX64RegisterGs,
    WHvX64RegisterSs,
    WHvX64RegisterTr,
    WHvX64RegisterLdtr,
    WHvX64RegisterGdtr,
    WHvX64RegisterIdtr,
    // What it was about to do: to wait, or to take an interrupt. The interrupt controller has handed that over
    // already, and takes it for done. Without these the guest would wait for it for ever.
    WHvRegisterInternalActivityState,
    WHvRegisterPendingInterruption,
    WHvRegisterInterruptState,
    WHvRegisterPendingEvent,
    WHvX64RegisterDr0,
    WHvX64RegisterDr1,
    WHvX64RegisterDr2,
    WHvX64RegisterDr3,
    WHvX64RegisterDr6,
    WHvX64RegisterDr7,
    WHvX64RegisterXCr0,
    WHvX64RegisterKernelGsBase,
    WHvX64RegisterSysenterCs,
    WHvX64RegisterSysenterEip,
    WHvX64RegisterSysenterEsp,
    WHvX64RegisterStar,
    WHvX64RegisterLstar,
    WHvX64RegisterCstar,
    WHvX64RegisterSfmask,
    WHvX64RegisterPat,
    WHvX64RegisterMsrMtrrDefType,
    WHvX64RegisterMsrMtrrFix64k00000,
    WHvX64RegisterMsrMtrrFix16k80000,
    WHvX64RegisterMsrMtrrFix16kA0000,
    WHvX64RegisterMsrMtrrFix4kC0000,
    WHvX64RegisterMsrMtrrFix4kC8000,
    WHvX64RegisterMsrMtrrFix4kD0000,
    WHvX64RegisterMsrMtrrFix4kD8000,
    WHvX64RegisterMsrMtrrFix4kE0000,
    WHvX64RegisterMsrMtrrFix4kE8000,
    WHvX64RegisterMsrMtrrFix4kF0000,
    WHvX64RegisterMsrMtrrFix4kF8000,
    // Which kind of interrupt controller it is. That has to be right before the controller itself is set.
    WHvX64RegisterApicBase,
];

/// What only some have. This version of Windows may not even know them all.
const SOMETIMES: &[WHV_REGISTER_NAME] = &[
    WHvX64RegisterMsrMtrrPhysBase0,
    WHvX64RegisterMsrMtrrPhysMask0,
    WHvX64RegisterMsrMtrrPhysBase1,
    WHvX64RegisterMsrMtrrPhysMask1,
    WHvX64RegisterMsrMtrrPhysBase2,
    WHvX64RegisterMsrMtrrPhysMask2,
    WHvX64RegisterMsrMtrrPhysBase3,
    WHvX64RegisterMsrMtrrPhysMask3,
    WHvX64RegisterMsrMtrrPhysBase4,
    WHvX64RegisterMsrMtrrPhysMask4,
    WHvX64RegisterMsrMtrrPhysBase5,
    WHvX64RegisterMsrMtrrPhysMask5,
    WHvX64RegisterMsrMtrrPhysBase6,
    WHvX64RegisterMsrMtrrPhysMask6,
    WHvX64RegisterMsrMtrrPhysBase7,
    WHvX64RegisterMsrMtrrPhysMask7,
    WHvX64RegisterTscAux,
    WHvX64RegisterXss,
    WHvX64RegisterSpecCtrl,
    WHvX64RegisterTsxCtrl,
    WHvX64RegisterUmwaitControl,
    WHvX64RegisterXfd,
    WHvX64RegisterXfdErr,
    WHvX64RegisterUCet,
    WHvX64RegisterSCet,
    WHvX64RegisterSsp,
    WHvX64RegisterPl0Ssp,
    WHvX64RegisterPl1Ssp,
    WHvX64RegisterPl2Ssp,
    WHvX64RegisterPl3Ssp,
    WHvX64RegisterInterruptSspTableAddr,
    WHvX64RegisterBndcfgs,
];

/// The counter comes after the interrupt controller, whose timer counts by it. The moment at which that goes off
/// comes last, or it would be moved by all of this.
const COUNTER: WHV_REGISTER_NAME = WHvX64RegisterTsc;
const TIMER: WHV_REGISTER_NAME = WHvX64RegisterTscDeadline;

type Registers = Vec<(u32, (u64, u64))>;

impl State {
    /// What the processor's counter shows.
    pub fn counter(&self) -> u64 {
        self.registers.iter().find(|(name, _)| *name == COUNTER as u32).map_or(0, |(_, (value, _))| *value)
    }
}

impl Vcpu {
    /// Writes down everything the processor knows.
    pub fn save(&mut self) -> Result<State> {
        let functions = saving()?;
        let mut registers = self.read(ALWAYS)?;
        registers.extend(self.read_some(SOMETIMES));
        registers.extend(self.read(&[COUNTER])?);
        registers.extend(self.read_some(&[TIMER]));
        // SAFETY: both are of the kind that `read_whole` asks for.
        let (wide, interrupts) = unsafe {
            (
                self.read_whole("WHvGetVirtualProcessorXsaveState", functions.WHvGetVirtualProcessorXsaveState)?,
                self.read_whole(
                    "WHvGetVirtualProcessorInterruptControllerState2",
                    functions.WHvGetVirtualProcessorInterruptControllerState2,
                )?,
            )
        };
        Ok(State { registers, wide, interrupts })
    }

    /// Takes over what a processor knew that had the same number in a partition of the same kind.
    pub fn load(&mut self, state: &State) -> Result<()> {
        let functions = saving()?;
        let is_last = |(name, _): &&(u32, _)| [COUNTER as u32, TIMER as u32].contains(name);
        let (last, first): (Registers, Registers) = state.registers.iter().partition(is_last);
        self.write(&first)?;
        let (handle, index, size) = (self.partition.handle, self.index, |part: &[u8]| part.len() as u32);
        // SAFETY: each buffer is passed with its real size.
        unsafe {
            let (wide, interrupts) = (&state.wide, &state.interrupts);
            let result = (functions.WHvSetVirtualProcessorXsaveState)(handle, index, wide.as_ptr().cast(), size(wide));
            check("WHvSetVirtualProcessorXsaveState", result)?;
            let set_interrupts = functions.WHvSetVirtualProcessorInterruptControllerState2;
            let result = set_interrupts(handle, index, interrupts.as_ptr().cast(), size(interrupts));
            check("WHvSetVirtualProcessorInterruptControllerState2", result)?;
        }
        self.write(&last)
    }

    fn read(&self, names: &[WHV_REGISTER_NAME]) -> Result<Registers> {
        let mut values = vec![Value::from(0); names.len()];
        // SAFETY: there are as many values as names.
        let result = unsafe { self.get_raw(names.as_ptr(), names.len() as u32, values.as_mut_ptr().cast()) };
        check("WHvGetVirtualProcessorRegisters", result)?;
        // SAFETY: every bit pattern is a number.
        let halves = |value: &Value| unsafe { (value.0.Reg128.Anonymous.Low64, value.0.Reg128.Anonymous.High64) };
        Ok(names.iter().zip(&values).map(|(name, value)| (*name as u32, halves(value))).collect())
    }

    /// Reads those that are there, and that can also be set.
    fn read_some(&self, names: &[WHV_REGISTER_NAME]) -> Registers {
        let read = |name| self.read(&[name]).ok().filter(|value| self.write(value).is_ok());
        names.iter().filter_map(|name| read(*name)).flatten().collect()
    }

    fn write(&self, registers: &[(u32, (u64, u64))]) -> Result<()> {
        let value = |(low, high): (u64, u64)| {
            let halves = WHV_UINT128_0 { Low64: low, High64: high };
            Value(WHV_REGISTER_VALUE { Reg128: WHV_UINT128 { Anonymous: halves } })
        };
        let names: Vec<_> = registers.iter().map(|(name, _)| *name as WHV_REGISTER_NAME).collect();
        let values: Vec<_> = registers.iter().map(|(_, halves)| value(*halves)).collect();
        // SAFETY: there are as many values as names.
        let result = unsafe { self.set_raw(names.as_ptr(), names.len() as u32, values.as_ptr().cast()) };
        check("WHvSetVirtualProcessorRegisters", result)
    }

    /// Calls a function that fills a buffer, and says how much it has filled or how much it needs.
    ///
    /// # Safety
    /// The function is one of the hypervisor's, and does that.
    unsafe fn read_whole(
        &self,
        name: &'static str,
        function: unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *mut c_void, u32, *mut u32) -> HRESULT,
    ) -> Result<Vec<u8>> {
        let mut whole = vec![0; 4096];
        let mut size = 0;
        let mut read = |whole: &mut Vec<u8>| {
            // SAFETY: the buffer is passed with its real size, and the caller vouches for the function.
            unsafe { function(self.partition.handle, self.index, whole.as_mut_ptr().cast(), whole.len() as u32, &mut size) }
        };
        let mut result = read(&mut whole);
        if result == WHV_E_INSUFFICIENT_BUFFER {
            whole.resize(1 << 16, 0);
            result = read(&mut whole);
        }
        check(name, result)?;
        whole.truncate(size as usize);
        Ok(whole)
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::State;
    use crate::{Access, Config, LongMode, Outside, Partition, Stop, Vcpu};

    // The guest: counts for ever, in an ordinary register and in the upper half of a wide one. At rsi it leaves both
    // numbers and the time.
    std::arch::global_asm!(
        ".globl oe_count_start",
        ".globl oe_count_end",
        "oe_count_start:",
        // The wide registers have to be switched on.
        "    mov rax, cr4",
        "    or eax, 0x40600",
        "    mov cr4, rax",
        "    mov eax, 7",
        "    xor ecx, ecx",
        "    xor edx, edx",
        "    xsetbv",
        "    mov eax, 1",
        "    vmovq xmm1, rax",
        "    xor ebx, ebx",
        "2:  inc rbx",
        "    vextractf128 xmm0, ymm2, 1",
        "    vpaddq xmm0, xmm0, xmm1",
        "    vinsertf128 ymm2, ymm2, xmm0, 1",
        "    rdtsc",
        "    shl rdx, 32",
        "    or rax, rdx",
        "    mov [rsi], rbx",
        "    vmovq qword ptr [rsi + 8], xmm0",
        "    mov [rsi + 16], rax",
        "    jmp 2b",
        "oe_count_end:",
    );

    unsafe extern "C" {
        static oe_count_start: u8;
        static oe_count_end: u8;
    }

    const SIZE: u64 = 2 << 20;
    /// On whole pages.
    const LAYOUT: Layout = match Layout::from_size_align(SIZE as usize, 4096) {
        Ok(layout) => layout,
        Err(_) => unreachable!(),
    };
    const TABLES: u64 = 0x1000;
    const CODE: u64 = 0x5000;
    const NUMBERS: u64 = 0x6000;

    /// The guest's memory: page tables, the code, and a place for each processor's numbers.
    struct Memory(*mut u8);

    impl Memory {
        fn new() -> Self {
            // SAFETY: the size is not zero.
            let memory = Self(unsafe { alloc_zeroed(LAYOUT) });
            // Each table has one entry, which leads to the next. The last one covers all of the memory at once.
            const PRESENT_WRITABLE: u64 = 3;
            const LARGE: u64 = 1 << 7;
            for (at, entry) in [(TABLES, 0x2000), (0x2000, 0x3000), (0x3000, LARGE)] {
                // SAFETY: it lies in the memory.
                unsafe { memory.0.add(at as usize).cast::<u64>().write(entry | PRESENT_WRITABLE) };
            }
            // SAFETY: the two labels enclose the code above, and there is room for it.
            unsafe {
                let (start, end) = (&raw const oe_count_start, &raw const oe_count_end);
                memory.0.add(CODE as usize).copy_from(start, end.offset_from(start) as usize);
            }
            memory
        }

        /// What a processor has left there.
        fn numbers(&self, index: usize) -> [u64; 3] {
            // SAFETY: it lies in the memory. A processor may write there meanwhile, but only whole numbers.
            unsafe { self.0.add(NUMBERS as usize + 64 * index).cast::<[u64; 3]>().read_volatile() }
        }
    }

    impl Drop for Memory {
        fn drop(&mut self) {
            // SAFETY: it was allocated with this layout.
            unsafe { dealloc(self.0, LAYOUT) };
        }
    }

    /// This guest never needs anything.
    struct Nothing;

    impl Outside for Nothing {
        fn port_read(&self, _: u16, _: &mut [u8]) {
            unreachable!()
        }
        fn port_write(&self, _: u16, _: &[u8]) {
            unreachable!()
        }
        fn memory_read(&self, _: u64, _: &mut [u8]) {
            unreachable!()
        }
        fn memory_write(&self, _: u64, _: &[u8]) {
            unreachable!()
        }
        fn msr_read(&self, _: u32, _: u32) -> Option<u64> {
            unreachable!()
        }
        fn msr_write(&self, _: u32, _: u32, _: u64) -> bool {
            unreachable!()
        }
        fn cpuid(&self, _: u32, _: u32, _: [u32; 4]) -> [u32; 4] {
            unreachable!()
        }
        fn hypercall(&self, _: u64) -> u64 {
            unreachable!()
        }
        fn end_of_interrupt(&self, _: u8) {
            unreachable!()
        }
    }

    fn machine(memory: &Memory) -> (Arc<Partition>, Vec<Vcpu>) {
        let partition = Partition::new(&Config { processors: 2, cpuid_leaves: Vec::new() }).unwrap();
        // SAFETY: the memory outlives the partition in the test below.
        unsafe { partition.map(memory.0, 0, SIZE, Access::ReadWriteExecute).unwrap() };
        let processors = (0..2).map(|index| partition.processor(index).unwrap()).collect();
        (partition, processors)
    }

    /// Lets the processors run until each has counted on, and a moment longer.
    fn run(partition: &Partition, processors: Vec<Vcpu>, memory: &Memory) -> Vec<Vcpu> {
        let counts = || [0, 1].map(|index| memory.numbers(index)[0]);
        let before = counts();
        let run = |mut processor: Vcpu| {
            std::thread::spawn(move || {
                assert_eq!(processor.run(&Nothing), Ok(Stop::Canceled));
                processor
            })
        };
        let threads: Vec<_> = processors.into_iter().map(run).collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        while counts().iter().zip(before).any(|(now, before)| *now == before) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(5));
        (0..2).for_each(|index| partition.cancel(index).unwrap());
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    }

    /// A processor may leave out the part for the old way to calculate with fractions as long as that is as it was
    /// at the start. This writes it out.
    fn whole(mut state: State) -> State {
        const WHAT_IS_THERE: usize = 512;
        if state.wide[WHAT_IS_THERE] & 1 == 0 {
            state.wide[WHAT_IS_THERE] |= 1;
            state.wide[..24].fill(0);
            state.wide[32..160].fill(0);
            state.wide[..2].copy_from_slice(&0x037F_u16.to_le_bytes());
        }
        state
    }

    #[test]
    fn processors_go_on_in_another_partition() {
        if let Err(reason) = crate::availability() {
            return eprintln!("skipped: {reason}");
        }
        let memory = Memory::new();
        let (mut partition, mut processors) = machine(&memory);
        for (index, processor) in (0..).zip(&mut processors) {
            let argument = NUMBERS + 64 * index;
            processor.start_in_long_mode(&LongMode { entry: CODE, argument, page_table: TABLES, segments: 0, segments_size: 8 }).unwrap();
        }
        let mut last = [[0; 3]; 2];
        for _ in 0..5 {
            processors = run(&partition, processors, &memory);
            partition.stop_time().unwrap();
            let states: Vec<_> = processors.iter_mut().map(|processor| processor.save().unwrap()).collect();
            assert_eq!(states[0].counter(), states[1].counter(), "they run as one");
            for (index, last) in last.iter_mut().enumerate() {
                let [count, wide, time] = memory.numbers(index);
                assert!(count == wide || count == wide + 1, "{count} and {wide} were counted together");
                assert!(count > last[0] && (last[2]..states[0].counter()).contains(&time));
                *last = [count, wide, time];
            }
            // There may only be one of them in a program.
            drop((processors, partition));
            (partition, processors) = machine(&memory);
            partition.stop_time().unwrap();
            for (processor, state) in processors.iter_mut().zip(&states) {
                processor.load(state).unwrap();
                assert_eq!(whole(processor.save().unwrap()), whole(state.clone()), "it knows it all");
            }
            partition.go_on().unwrap();
        }
    }
}
