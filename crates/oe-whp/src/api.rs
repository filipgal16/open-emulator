//! The hypervisor's functions, found while the program runs.
//!
//! `WinHvPlatform.dll` is only there when the Windows feature is switched on. A program linked to it
//! would not start at all without it, not even to say what is missing.

use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows_sys::core::{HRESULT, w};

use crate::{Error, Result};

type Void = core::ffi::c_void;

macro_rules! functions {
    ($($library:ident { $($name:ident($($argument:ty),* $(,)?);)* })*) => {
        #[allow(non_snake_case)]
        pub(crate) struct Api {
            $($(pub $name: unsafe extern "system" fn($($argument),*) -> HRESULT,)*)*
        }

        impl Api {
            fn load() -> Result<Self> {
                Ok(Self {
                    $($($name: {
                        let address = find($library()?, concat!(stringify!($name), "\0"))
                            .ok_or(Error::Missing(stringify!($name)))?;
                        // SAFETY: the signature is the one Microsoft's headers declare for this name.
                        unsafe {
                            std::mem::transmute::<
                                unsafe extern "system" fn() -> isize,
                                unsafe extern "system" fn($($argument),*) -> HRESULT,
                            >(address)
                        }
                    },)*)*
                })
            }
        }
    };
}

functions! {
    platform {
        WHvGetCapability(WHV_CAPABILITY_CODE, *mut Void, u32, *mut u32);
        WHvCreatePartition(*mut WHV_PARTITION_HANDLE);
        WHvSetPartitionProperty(WHV_PARTITION_HANDLE, WHV_PARTITION_PROPERTY_CODE, *const Void, u32);
        WHvSetupPartition(WHV_PARTITION_HANDLE);
        WHvDeletePartition(WHV_PARTITION_HANDLE);
        WHvMapGpaRange(WHV_PARTITION_HANDLE, *const Void, u64, u64, WHV_MAP_GPA_RANGE_FLAGS);
        WHvUnmapGpaRange(WHV_PARTITION_HANDLE, u64, u64);
        WHvCreateVirtualProcessor(WHV_PARTITION_HANDLE, u32, u32);
        WHvDeleteVirtualProcessor(WHV_PARTITION_HANDLE, u32);
        WHvRunVirtualProcessor(WHV_PARTITION_HANDLE, u32, *mut Void, u32);
        WHvCancelRunVirtualProcessor(WHV_PARTITION_HANDLE, u32, u32);
        WHvGetVirtualProcessorRegisters(WHV_PARTITION_HANDLE, u32, *const WHV_REGISTER_NAME, u32, *mut WHV_REGISTER_VALUE);
        WHvSetVirtualProcessorRegisters(WHV_PARTITION_HANDLE, u32, *const WHV_REGISTER_NAME, u32, *const WHV_REGISTER_VALUE);
        WHvTranslateGva(WHV_PARTITION_HANDLE, u32, u64, WHV_TRANSLATE_GVA_FLAGS, *mut WHV_TRANSLATE_GVA_RESULT, *mut u64);
        WHvRequestInterrupt(WHV_PARTITION_HANDLE, *const WHV_INTERRUPT_CONTROL, u32);
        WHvRegisterPartitionDoorbellEvent(WHV_PARTITION_HANDLE, *const WHV_DOORBELL_MATCH_DATA, windows_sys::Win32::Foundation::HANDLE);
        WHvUnregisterPartitionDoorbellEvent(WHV_PARTITION_HANDLE, *const WHV_DOORBELL_MATCH_DATA);
    }
    emulation {
        WHvEmulatorCreateEmulator(*const WHV_EMULATOR_CALLBACKS, *mut *mut Void);
        WHvEmulatorDestroyEmulator(*const Void);
        WHvEmulatorTryIoEmulation(*const Void, *const Void, *const WHV_VP_EXIT_CONTEXT, *const WHV_X64_IO_PORT_ACCESS_CONTEXT, *mut WHV_EMULATOR_STATUS);
        WHvEmulatorTryMmioEmulation(*const Void, *const Void, *const WHV_VP_EXIT_CONTEXT, *const WHV_MEMORY_ACCESS_CONTEXT, *mut WHV_EMULATOR_STATUS);
    }
}

fn platform() -> Result<HMODULE> {
    open(w!("WinHvPlatform.dll"))
}

fn emulation() -> Result<HMODULE> {
    open(w!("WinHvEmulation.dll"))
}

/// Loads a library of Windows itself; never one that lies next to the program.
fn open(name: windows_sys::core::PCWSTR) -> Result<HMODULE> {
    // SAFETY: `name` is a zero-terminated literal. The library stays loaded for good: loading it again
    // only counts up its uses.
    let module = unsafe { LoadLibraryExW(name, std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() { Err(Error::NotInstalled) } else { Ok(module) }
}

fn find(module: HMODULE, name: &'static str) -> Option<unsafe extern "system" fn() -> isize> {
    // SAFETY: the module is loaded and the name ends in a zero.
    unsafe { GetProcAddress(module, name.as_ptr()) }
}

/// The functions, looked up once for the whole program.
pub(crate) fn api() -> Result<&'static Api> {
    static API: OnceLock<Result<Api>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref().map_err(Clone::clone)
}
