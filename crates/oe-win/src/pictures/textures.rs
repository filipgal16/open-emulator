//! Pictures that stay on the graphics card on their way from one program to another.
//!
//! They are textures of Direct3D 11, which any program of the same user finds by their names. OpenGL cannot draw into such
//! a texture with every driver. So it gets one that nobody else sees, the canvas, and the card copies each picture from
//! there.

use std::ffi::c_void;
use std::io::{ErrorKind, Result};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use windows::Win32::Foundation::{HANDLE, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CONTEXT_TYPE_ALL, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Device1,
    ID3D11DeviceContext, ID3D11DeviceContext3, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIFactory4, IDXGIResource1,
};
use windows::core::{Interface, PCWSTR};

use super::{ANY, HELD, Handle, Memory, TEXTURES, newest};
use crate::system::wide;

/// Direct3D 11 on the graphics card with this number.
fn open_card(card: u64) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let number = LUID { LowPart: card as u32, HighPart: (card >> 32) as i32 };
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let (mut device, mut context) = (None, None);
    // SAFETY: both places are there to be written to.
    unsafe {
        let all: IDXGIFactory4 = CreateDXGIFactory1()?;
        let this: IDXGIAdapter = all.EnumAdapterByLuid(number)?;
        let (none, plain) = (HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0));
        let (to_device, to_context) = (Some(&raw mut device), Some(&raw mut context));
        D3D11CreateDevice(&this, D3D_DRIVER_TYPE_UNKNOWN, none, plain, Some(&levels), D3D11_SDK_VERSION, to_device, None, to_context)?;
    }
    device.zip(context).ok_or_else(|| ErrorKind::Unsupported.into())
}

fn make(device: &ID3D11Device, what: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    // SAFETY: the place is there to be written to.
    unsafe { device.CreateTexture2D(what, None, Some(&mut texture))? };
    texture.ok_or_else(|| ErrorKind::Unsupported.into())
}

/// Under which other programs find a texture. One that begins anew has another number, and so other names.
fn name_of(name: &str, maker: u32, index: usize) -> String {
    format!("Local\\{name}-{maker}-{index}")
}

/// The maker's side: something to draw each picture into.
pub struct Canvas {
    memory: Arc<Memory>,
    name: String,
    /// Set by the graphics card when it has copied a picture.
    copied: Arc<Handle>,
    tools: Option<Tools>,
}

struct Tools {
    device: ID3D11Device,
    context: ID3D11DeviceContext3,
    canvas: ID3D11Texture2D,
    /// Those that others can open, and what keeps their names.
    textures: Vec<(ID3D11Texture2D, Handle)>,
}

impl Canvas {
    pub(super) fn new(memory: Arc<Memory>, name: String, copied: Arc<Handle>) -> Self {
        Self { memory, name, copied, tools: None }
    }

    /// Says on which graphics card pictures can stay, by Windows' number for it (its LUID), or with 0 that they cannot.
    pub fn offer(&self, card: u64) {
        self.memory.head().card.store(card, Ordering::Release);
    }

    /// Whether the viewer wants them to.
    pub fn is_wanted(&self) -> bool {
        self.memory.head().wanted.load(Ordering::Acquire) != 0
    }

    /// Gets everything ready on the card that was [offered](Self::offer). The device and the texture to draw into are
    /// objects of Direct3D 11, and stay as long as the canvas.
    pub fn open(&mut self) -> Result<[*mut c_void; 2]> {
        let tools = match self.tools.take() {
            Some(tools) => tools,
            None => self.tools()?,
        };
        let tools = self.tools.insert(tools);
        Ok([tools.device.as_raw(), tools.canvas.as_raw()])
    }

    fn tools(&self) -> Result<Tools> {
        let (device, context) = open_card(self.memory.head().card.load(Ordering::Acquire))?;
        let private = D3D11_TEXTURE2D_DESC {
            Width: self.memory.width,
            Height: self.memory.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        // For Direct3D 12 too, which knows nothing of locks: who may use a texture is up to `turns` alone.
        let open = (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32;
        let shared = D3D11_TEXTURE2D_DESC { MiscFlags: open, ..private };
        let texture = |index| {
            let texture = make(&device, &shared)?;
            let name = wide(name_of(&self.name, std::process::id(), index));
            let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
            // SAFETY: the name ends in a zero.
            let handle = unsafe { texture.cast::<IDXGIResource1>()?.CreateSharedHandle(None, access, PCWSTR(name.as_ptr()))? };
            Ok((texture, Handle::new(handle.0)?))
        };
        Ok(Tools {
            canvas: make(&device, &private)?,
            textures: (0..TEXTURES).map(texture).collect::<Result<_>>()?,
            context: context.cast()?,
            device,
        })
    }

    /// The colours in the corners of the canvas: the two in the first row, then the two in the last. This waits for the card,
    /// and is for trying out whether what is drawn gets there.
    pub fn corners(&self) -> Result<[[u8; 4]; 4]> {
        let tools = self.tools.as_ref().ok_or(ErrorKind::NotConnected)?;
        let four = D3D11_TEXTURE2D_DESC {
            Width: 4,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let copy = make(&tools.device, &four)?;
        let (right, bottom) = (self.memory.width - 1, self.memory.height - 1);
        // SAFETY: both textures belong to this device and are of one kind, and each corner lies in the canvas. What is
        // mapped has room for the four, until it is unmapped.
        unsafe {
            for (at, (x, y)) in (0..).zip([(0, 0), (right, 0), (0, bottom), (right, bottom)]) {
                let corner = D3D11_BOX { left: x, top: y, front: 0, right: x + 1, bottom: y + 1, back: 1 };
                tools.context.CopySubresourceRegion(&copy, 0, at, 0, 0, &tools.canvas, 0, Some(&corner));
            }
            let mut there = D3D11_MAPPED_SUBRESOURCE::default();
            tools.context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut there))?;
            let corners = there.pData.cast::<[[u8; 4]; 4]>().read();
            tools.context.Unmap(&copy, 0);
            Ok(corners)
        }
    }

    /// Has the card copy what is on the canvas into a free texture, for [`finish_texture`](super::Maker::finish_texture).
    /// `None` if there is none, because the viewer is behind. Nobody may draw on the canvas until this returns.
    pub fn copy(&mut self) -> Option<usize> {
        let tools = self.tools.as_ref()?;
        let turns = self.memory.head().turns.load(Ordering::Acquire);
        // The viewer can take no other than the newest. So whichever is free now stays free.
        let is_free = |index: &usize| turns & HELD & 1 << index == 0 && !(turns & ANY != 0 && newest(turns) == *index);
        let index = (0..TEXTURES).find(is_free)?;
        // SAFETY: both textures belong to this device and are of one kind and size. The event stays open.
        unsafe {
            tools.context.CopyResource(&tools.textures[index].0, &tools.canvas);
            tools.context.Flush1(D3D11_CONTEXT_TYPE_ALL, Some(HANDLE(self.copied.0)));
        }
        Some(index)
    }
}

/// The viewer's side: a picture that is still on the graphics card. The maker leaves it alone until this is dropped. Then
/// the card must be done with it, too.
#[derive(Debug)]
pub struct Texture {
    /// Windows' number for the card (its LUID).
    pub card: u64,
    /// Under this name every program finds it. There is never another texture of this name, but other pictures come.
    pub name: String,
    pub width: u32,
    pub height: u32,
    index: usize,
    /// Not held on to: the memory's name has to be free for the next maker.
    memory: Weak<Memory>,
}

impl Texture {
    pub(super) fn new(memory: &Arc<Memory>, name: &str, index: usize) -> Self {
        let head = memory.head();
        Self {
            card: head.card.load(Ordering::Acquire),
            name: name_of(name, head.maker.load(Ordering::Acquire), index),
            width: memory.width,
            height: memory.height,
            index,
            memory: Arc::downgrade(memory),
        }
    }

    /// Gets it from the card after all: red, green, blue and alpha, a byte each, row by row from the top. This takes a
    /// while, and is for the odd picture.
    pub fn read(&self) -> Result<Vec<u8>> {
        let (device, context) = open_card(self.card)?;
        let name = wide(&self.name);
        let row = self.width as usize * 4;
        let mut pixels = Vec::with_capacity(row * self.height as usize);
        // SAFETY: the name ends in a zero. What is mapped has as many rows as the texture, each of them so long and with so
        // much room as it says, until it is unmapped.
        unsafe {
            let texture: ID3D11Texture2D = device.cast::<ID3D11Device1>()?.OpenSharedResourceByName(PCWSTR(name.as_ptr()), DXGI_SHARED_RESOURCE_READ.0)?;
            let mut what = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut what);
            if (what.Width, what.Height, what.Format) != (self.width, self.height, DXGI_FORMAT_R8G8B8A8_UNORM) {
                return Err(ErrorKind::InvalidData.into());
            }
            let (usage, read) = (D3D11_USAGE_STAGING, D3D11_CPU_ACCESS_READ.0 as u32);
            let copy = make(&device, &D3D11_TEXTURE2D_DESC { Usage: usage, BindFlags: 0, CPUAccessFlags: read, MiscFlags: 0, ..what })?;
            context.CopyResource(&copy, &texture);
            let mut there = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut there))?;
            for y in 0..self.height as usize {
                let start = there.pData.cast::<u8>().add(y * there.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start, row));
            }
            context.Unmap(&copy, 0);
        }
        Ok(pixels)
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        if let Some(memory) = self.memory.upgrade() {
            memory.head().turns.fetch_and(!(1 << self.index), Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use windows::Win32::System::Threading::SetEvent;

    use super::super::{Maker, Picture, Pixels, Viewer};
    use super::*;

    fn name(what: &str) -> String {
        format!("open-emulator-texture-test-{what}-{}", std::process::id())
    }

    /// The number of Windows' own software, which can stand in for a graphics card.
    fn software() -> Option<u64> {
        // SAFETY: nothing is passed on.
        let number = unsafe { CreateDXGIFactory1::<IDXGIFactory4>().ok()?.EnumWarpAdapter::<IDXGIAdapter>().ok()?.GetDesc().ok()?.AdapterLuid };
        Some(u64::from(number.LowPart) | (number.HighPart as u32 as u64) << 32)
    }

    /// Fills the canvas, in place of OpenGL.
    fn paint(canvas: &Canvas, pixels: &[u8]) {
        let tools = canvas.tools.as_ref().unwrap();
        let row = canvas.memory.width * 4;
        assert_eq!(pixels.len(), (row * canvas.memory.height) as usize);
        // SAFETY: there are as many pixels as the texture has.
        unsafe { tools.context.UpdateSubresource(&tools.canvas, 0, None, pixels.as_ptr().cast(), row, 0) };
    }

    fn on_card(picture: Option<Picture<'_>>) -> (u32, Texture) {
        let Some(Picture { number, pixels: Pixels::Card(texture), .. }) = picture else { panic!("no picture on the card") };
        (number, texture)
    }

    #[test]
    fn a_picture_gets_to_another_program_on_the_card() {
        let Some(card) = software() else { return };
        let name = name("whole");
        let mut maker = Maker::new(&name, 5, 3).unwrap();
        let mut canvas = maker.canvas();
        let mut viewer = Viewer::open(&name).unwrap();
        assert_eq!((viewer.card(), canvas.is_wanted()), (0, false));
        canvas.offer(card);
        assert_eq!(viewer.card(), card);
        viewer.want_card(true);
        assert!(canvas.is_wanted());
        assert_eq!(canvas.copy(), None, "nothing is ready");
        let places = canvas.open().unwrap();
        assert_eq!(canvas.open().unwrap(), places, "the same as before");
        for round in 0..10 {
            let pixels: Vec<u8> = (0..60).map(|i| i * 4 + round).collect();
            paint(&canvas, &pixels);
            let corners = [0, 4, 10, 14].map(|index| pixels.as_chunks().0[index]);
            assert_eq!(canvas.corners().unwrap(), corners, "round {round}");
            let copy = canvas.copy().expect("a free one");
            assert!(maker.finish_texture(copy));
            let (number, texture) = on_card(viewer.next(Duration::ZERO));
            assert_eq!((number, texture.width, texture.height), (u32::from(round) + 1, 5, 3));
            assert_eq!(texture.read().unwrap(), pixels, "round {round}");
        }
    }

    /// Without any card: what it has to do is said to be done.
    struct Pretender(Maker);

    impl Pretender {
        fn show(&mut self, index: usize) {
            // SAFETY: the event is open.
            unsafe { SetEvent(HANDLE(self.0.copied.0)).unwrap() };
            assert!(self.0.finish_texture(index));
        }

        fn is_free(&self, index: usize) -> bool {
            let turns = self.0.memory.head().turns.load(Ordering::Acquire);
            turns & 1 << index == 0 && !(turns & ANY != 0 && newest(turns) == index)
        }
    }

    #[test]
    fn nobody_draws_into_what_is_looked_at() {
        let name = name("turns");
        let mut maker = Pretender(Maker::new(&name, 2, 2).unwrap());
        let mut viewer = Viewer::open(&name).unwrap();
        assert!(viewer.next(Duration::ZERO).is_none());
        let free = |maker: &Pretender| (0..TEXTURES).filter(|index| maker.is_free(*index)).collect::<Vec<_>>();
        assert_eq!(free(&maker), [0, 1, 2, 3, 4]);
        maker.show(0);
        assert_eq!(free(&maker), [1, 2, 3, 4], "the newest is kept for the viewer");
        maker.show(1);
        assert_eq!(free(&maker), [0, 2, 3, 4], "nobody has seen the first");
        let (number, first) = on_card(viewer.next(Duration::ZERO));
        assert_eq!((number, first.index), (2, 1));
        assert!(viewer.next(Duration::ZERO).is_none(), "seen already");
        maker.show(0);
        let (_, second) = on_card(viewer.next(Duration::ZERO));
        maker.show(2);
        assert_eq!(free(&maker), [3, 4]);
        drop(first);
        assert_eq!(free(&maker), [1, 3, 4]);
        let (_, third) = on_card(viewer.next(Duration::ZERO));
        assert_eq!((second.index, third.index), (0, 2));
        // It stays taken for as long as it is the newest, even if nobody looks any more.
        drop((second, third));
        assert_eq!(free(&maker), [0, 1, 3, 4]);
    }

    #[test]
    fn pictures_come_in_order_whichever_way_they_take() {
        let name = name("order");
        let mut maker = Pretender(Maker::new(&name, 2, 2).unwrap());
        let mut viewer = Viewer::open(&name).unwrap();
        let in_memory = |maker: &mut Pretender, colour: u8| {
            maker.0.place().fill(colour);
            maker.0.finish();
        };
        let is_in_memory = |picture: Option<Picture<'_>>, colour: u8| {
            matches!(picture.unwrap().pixels, Pixels::Memory(pixels) if pixels == [colour; 16])
        };
        in_memory(&mut maker, 1);
        maker.show(0);
        assert_eq!(on_card(viewer.next(Duration::ZERO)).0, 2, "only the newest");
        assert!(viewer.next(Duration::ZERO).is_none());
        maker.show(1);
        in_memory(&mut maker, 4);
        assert!(is_in_memory(viewer.next(Duration::ZERO), 4));
        assert!(viewer.next(Duration::ZERO).is_none());
        // The next viewer starts with what was seen last, wherever it is.
        drop(viewer);
        let mut viewer = Viewer::open(&name).unwrap();
        assert!(is_in_memory(viewer.next(Duration::ZERO), 4));
        maker.show(2);
        let (number, held) = on_card(viewer.next(Duration::ZERO));
        assert_eq!((number, held.index), (5, 2));
        drop(viewer);
        let mut viewer = Viewer::open(&name).unwrap();
        assert!(!maker.0.canvas().is_wanted(), "each viewer says for itself what it wants");
        let (number, again) = on_card(viewer.next(Duration::ZERO));
        assert_eq!((number, again.index), (5, 2));
        maker.show(3);
        drop(held);
        assert!(!maker.is_free(2), "what the last viewer still had is not the new one's");
        drop(again);
        assert!(maker.is_free(2));
    }

    #[test]
    fn a_picture_that_is_looked_at_does_not_keep_the_name() {
        let name = name("name");
        let mut maker = Pretender(Maker::new(&name, 2, 2).unwrap());
        let mut viewer = Viewer::open(&name).unwrap();
        maker.show(0);
        let (_, texture) = on_card(viewer.next(Duration::ZERO));
        drop((maker, viewer));
        assert!(Maker::new(&name, 2, 2).is_ok());
        assert!(texture.read().is_err(), "there never was one");
    }
}
