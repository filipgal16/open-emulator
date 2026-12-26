//! The window drawn with Direct3D 12 instead of Vulkan.

use iced::wgpu;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use windows::core::{Interface, HRESULT};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_SCALING_NONE, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
};
use windows::Win32::System::Memory::{VirtualProtect, PAGE_PROTECTION_FLAGS, PAGE_READWRITE};

/// Where wgpu looks for what it is to draw with.
const WHICH: &str = "WGPU_BACKEND";
/// Whether that was set here, and not by whoever started the program.
static IS_OURS: AtomicBool = AtomicBool::new(false);

/// Has the window drawn with Direct3D 12, for only that finds the pictures that our own machine leaves on the card. iced
/// would take Vulkan. This has to come before it opens the window, and it does nothing on a PC whose graphics card cannot
/// do that: iced would draw everything by itself then, without any card.
pub fn use_direct3d() {
    let backends = wgpu::Backends::DX12;
    let is_possible = || {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() });
        instance.enumerate_adapters(backends).iter().any(|card| card.get_info().device_type != wgpu::DeviceType::Cpu)
    };
    if std::env::var_os(WHICH).is_none() && is_possible() {
        // SAFETY: on Windows every thread may do this at any time.
        unsafe { std::env::set_var(WHICH, "dx12") };
        IS_OURS.store(true, Ordering::Release);
        keep_from_stretching();
    }
}

/// A program that this one starts would find [`WHICH`] set. The app itself, started anew, has to decide for itself.
pub fn leave_no_trace() {
    if IS_OURS.swap(false, Ordering::AcqRel) {
        // SAFETY: as above.
        unsafe { std::env::remove_var(WHICH) };
    }
}

type MakeChain = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    HWND,
    *const DXGI_SWAP_CHAIN_DESC1,
    *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    *mut c_void,
    *mut *mut c_void,
) -> HRESULT;

/// Windows' own function that makes the chain of pictures of a window.
static MAKE_CHAIN: OnceLock<MakeChain> = OnceLock::new();

/// While the window changes its size, Windows has only the picture in the old size for a moment. wgpu has it stretched to
/// the new one, and offers no choice. This puts [`make_chain`] in between, which asks for the picture to stay as it is.
fn keep_from_stretching() {
    // SAFETY: all factories share one table of functions, and that stays for as long as the program runs. The place in it
    // holds a function of this very type, and is as readable afterwards as before.
    unsafe {
        let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory2>(DXGI_CREATE_FACTORY_FLAGS(0)) else { return };
        let place = (&raw const Interface::vtable(&factory).CreateSwapChainForHwnd).cast_mut();
        if MAKE_CHAIN.set(place.read()).is_err() {
            return;
        }
        let mut before = PAGE_PROTECTION_FLAGS::default();
        if VirtualProtect(place.cast(), size_of::<MakeChain>(), PAGE_READWRITE, &mut before).is_ok() {
            place.write(make_chain);
            let _ = VirtualProtect(place.cast(), size_of::<MakeChain>(), before, &mut before);
        }
    }
}

unsafe extern "system" fn make_chain(
    factory: *mut c_void,
    queue: *mut c_void,
    window: HWND,
    wanted: *const DXGI_SWAP_CHAIN_DESC1,
    full: *const DXGI_SWAP_CHAIN_FULLSCREEN_DESC,
    output: *mut c_void,
    chain: *mut *mut c_void,
) -> HRESULT {
    let Some(make) = MAKE_CHAIN.get() else { return windows::Win32::Foundation::E_FAIL };
    // SAFETY: everything is handed on as it came, but for a copy of what is wanted.
    unsafe {
        // Windows' own dialogs may come by here too. This is a sign of wgpu.
        const OURS: u32 = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        if let Some(&wanted) = wanted.as_ref()
            && wanted.Flags & OURS != 0
            && wanted.Scaling == DXGI_SCALING_STRETCH
        {
            let unstretched = DXGI_SWAP_CHAIN_DESC1 { Scaling: DXGI_SCALING_NONE, ..wanted };
            let result = make(factory, queue, window, &unstretched, full, output, chain);
            if result.is_ok() {
                return result;
            }
        }
        make(factory, queue, window, wanted, full, output, chain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_that_is_changed_stays_as_protected_as_it_was() {
        use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION};
        // SAFETY: it only looks at the table.
        unsafe {
            let factory = CreateDXGIFactory2::<IDXGIFactory2>(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let place = &raw const Interface::vtable(&factory).CreateSwapChainForHwnd;
            let protection = || {
                let mut what = MEMORY_BASIC_INFORMATION::default();
                assert_ne!(VirtualQuery(Some(place.cast()), &mut what, size_of_val(&what)), 0);
                what.Protect
            };
            let before = protection();
            keep_from_stretching();
            keep_from_stretching();
            assert_eq!(place.read() as usize, make_chain as *const () as usize);
            assert_ne!(*MAKE_CHAIN.get().unwrap() as usize, make_chain as *const () as usize);
            assert_eq!(protection(), before);
        }
    }
}
