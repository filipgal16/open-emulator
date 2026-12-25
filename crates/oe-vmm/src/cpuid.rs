//! What the guest is told about its processor and its hypervisor.

/// The leaves answered here. The hypervisor answers all others by itself.
pub const LEAVES: [u32; 4] = [1, ABILITIES, SIGNATURE, FEATURES];

/// The model-specific registers that say something about the processor and that the hypervisor leaves to
/// us. Linux complains, at length, when they are missing.
pub fn register(register: u32) -> Option<u64> {
    const AMD_KNOWN_FAULTS: u32 = 0xC001_0140;
    // How many faults AMD lists for this processor: none that we know of.
    (register == AMD_KNOWN_FAULTS).then_some(0)
}

/// What KVM answers to a call it does not know ("-ENOSYS"). Its calls are optional, and we have none.
pub const NO_SUCH_CALL: u64 = -1000i64 as u64;

/// More of what the processor can do.
const ABILITIES: u32 = 7;
const SIGNATURE: u32 = 0x4000_0000;
const FEATURES: u32 = 0x4000_0001;

/// Answers one of [`LEAVES`]; `default` is what the hypervisor would say. The order is `eax`, `ebx`,
/// `ecx`, `edx`.
pub fn answer(leaf: u32, subleaf: u32, default: [u32; 4]) -> [u32; 4] {
    match leaf {
        // Says that there is a hypervisor at all. The rest names this very processor, so it stays.
        1 => {
            const HYPERVISOR: u32 = 1 << 31;
            let [eax, ebx, ecx, edx] = default;
            [eax, ebx, ecx | HYPERVISOR, edx]
        }
        // Not the register that tells how far this processor's counter is ahead of the others. A guest that goes on after
        // it was saved finds another number there. Linux takes that for a mistake of the PC, and "corrects" the counter.
        ABILITIES if subleaf == 0 => {
            const COUNTER_ADJUSTMENT: u32 = 1 << 1;
            let [eax, ebx, ecx, edx] = default;
            [eax, ebx & !COUNTER_ADJUSTMENT, ecx, edx]
        }
        // "KVMKVMKVM": Android's kernels know this hypervisor and no other that we could be.
        SIGNATURE => [FEATURES, u32::from_le_bytes(*b"KVMK"), u32::from_le_bytes(*b"VMKV"), u32::from_le_bytes(*b"M\0\0\0")],
        FEATURES => {
            const NO_IO_DELAY: u32 = 1 << 1;
            const CLOCK: u32 = 1 << 3;
            const CLOCK_IS_STABLE: u32 = 1 << 24;
            [NO_IO_DELAY | CLOCK | CLOCK_IS_STABLE, 0, 0, 0]
        }
        _ => default,
    }
}
