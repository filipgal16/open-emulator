//! Pictures that Android's machine has left on the graphics card.
//!
//! It draws them with Direct3D 11, and we with Direct3D 12. Both can use the same texture, which has a name in Windows.

use iced::wgpu;
use iced::wgpu::hal::api::Dx12;
use oe_win::pictures::Texture;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    ID3D12Device, ID3D12Resource, D3D12_FEATURE_D3D12_OPTIONS3, D3D12_FEATURE_DATA_D3D12_OPTIONS3, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

fn number(device: &ID3D12Device) -> u64 {
    // SAFETY: it only returns a number.
    let number = unsafe { device.GetAdapterLuid() };
    u64::from(number.LowPart) | u64::from(number.HighPart as u32) << 32
}

/// The graphics card that this draws with, by Windows' number for it (its LUID), if pictures on it can be shown from there.
pub fn card(device: &wgpu::Device) -> Option<u64> {
    // SAFETY: nothing is done to the device. There is room for the answer.
    unsafe {
        let device = device.as_hal::<Dx12>()?.raw_device().clone();
        // The machine writes plain numbers, and we take them for colours as a screen has them.
        let mut can = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
        device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS3, (&raw mut can).cast(), size_of_val(&can) as u32).ok()?;
        can.CastingFullyTypedFormatSupported.as_bool().then(|| number(&device))
    }
}

/// The machine's texture as one of ours. Only while the [`Texture`] is held is there a picture in it that stays the same.
pub fn open(device: &wgpu::Device, texture: &Texture, format: wgpu::TextureFormat) -> Option<wgpu::Texture> {
    let name = oe_win::system::wide(&texture.name);
    // SAFETY: the name ends in a zero, and the handle is closed once. The texture is what it is said to be.
    unsafe {
        let direct = device.as_hal::<Dx12>()?.raw_device().clone();
        if number(&direct) != texture.card {
            return None;
        }
        let handle: HANDLE = direct.OpenSharedHandleByName(PCWSTR(name.as_ptr()), GENERIC_ALL.0).ok()?;
        let mut resource = None::<ID3D12Resource>;
        let opened = direct.OpenSharedHandle(handle, &mut resource);
        let _ = CloseHandle(handle);
        let resource = opened.ok().and(resource)?;
        let what = resource.GetDesc();
        let size = (what.Dimension, what.Width, what.Height, what.DepthOrArraySize, what.MipLevels, what.SampleDesc.Count, what.Format);
        let (width, height) = (texture.width, texture.height);
        if size != (D3D12_RESOURCE_DIMENSION_TEXTURE2D, width.into(), height, 1, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM) {
            return None;
        }
        let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };
        let resource = wgpu::hal::dx12::Device::texture_from_raw(resource, format, wgpu::TextureDimension::D2, size, 1, 1);
        let what = wgpu::TextureDescriptor {
            label: Some("Android's picture"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        Some(device.create_texture_from_hal::<Dx12>(resource, &what))
    }
}
