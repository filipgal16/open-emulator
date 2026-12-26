//! Android's picture on the graphics card.
//!
//! iced could draw it as an image. But it waits then for every new one until the card has it, and the card may be busy
//! with the very game that the picture shows. It also wants the pixels in one piece, and ours are a part of a wider
//! picture. So this hands them over row by row, and the card takes them when it gets to them.
//!
//! Our own machine can leave its pictures on the card. Then there is nothing to hand over: they are drawn from
//! [where they are](shared).

use std::sync::{Arc, Mutex};

use iced::wgpu;
use iced::wgpu::util::DeviceExt as _;
use iced::widget::shader::{Pipeline, Primitive, Viewport};
use iced::Rectangle;
use oe_core::own;
use oe_engine::grpc::{Frame, Pixels};

mod shared;

/// A frame, or a part of it, to be drawn once.
#[derive(Debug)]
pub struct Paint {
    frame: Frame,
    /// What part of the frame is seen: from where, and how much, both as fractions of its size.
    part: [f32; 4],
    opacity: f32,
    /// Where on the window, in its pixels, and with what. Both are known just before it is drawn.
    ready: Mutex<Option<(Rectangle<u32>, wgpu::BindGroup)>>,
}

impl Paint {
    /// Draws `frame` as large as `place`. Of that, only `seen` is on the window.
    pub fn new(frame: Frame, place: Rectangle, seen: Rectangle, opacity: f32) -> Self {
        let from = [(seen.x - place.x) / place.width, (seen.y - place.y) / place.height];
        let part = [from[0], from[1], seen.width / place.width, seen.height / place.height];
        Self { frame, part, opacity, ready: Mutex::default() }
    }
}

impl Primitive for Paint {
    type Pipeline = Card;

    fn prepare(&self, card: &mut Card, device: &wgpu::Device, queue: &wgpu::Queue, bounds: &Rectangle, viewport: &Viewport) {
        // On whole pixels, as iced's images are: a picture as large as its place stays sharp.
        let Some(place) = (*bounds * viewport.scale_factor()).snap() else { return };
        let Some(picture) = card.picture(&self.frame, device, queue) else { return };
        // Where the frame lies in its texture, and what of it is seen.
        let [width, height] = [picture.width, picture.height].map(|size| size as f32);
        let [left, top] = [picture.left as f32 / width, picture.top as f32 / height];
        let [wide, high] = [self.frame.width as f32 / width, self.frame.height as f32 / height];
        let part = [left + self.part[0] * wide, top + self.part[1] * high, self.part[2] * wide, self.part[3] * high];
        // What is beside the frame does not belong to it, not even a trace of it at the edge.
        let (x, y) = (0.5 / width, 0.5 / height);
        let within = [left + x, top + y, left + wide - x, top + high - y];
        let look = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents: &[part, within, [self.opacity, 0.0, 0.0, 0.0]].as_flattened().iter().copied().flat_map(f32::to_ne_bytes).collect::<Vec<_>>(),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let entry = |binding, resource| wgpu::BindGroupEntry { binding, resource };
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &card.pipeline.get_bind_group_layout(0),
            entries: &[
                entry(0, look.as_entire_binding()),
                entry(1, wgpu::BindingResource::TextureView(&picture.view)),
                entry(2, wgpu::BindingResource::Sampler(&card.sampler)),
            ],
        });
        *self.ready.lock().unwrap() = Some((place, group));
    }

    fn draw(&self, card: &Card, pass: &mut wgpu::RenderPass<'_>) -> bool {
        if let Some((place, group)) = &*self.ready.lock().unwrap() {
            pass.set_viewport(place.x as f32, place.y as f32, place.width as f32, place.height as f32, 0.0, 1.0);
            pass.set_pipeline(&card.pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..4, 0..1);
        }
        true
    }
}

const SHADER: &str = "
struct Look { part: vec4<f32>, within: vec4<f32>, opacity: f32 }
@group(0) @binding(0) var<uniform> look: Look;
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var smoothly: sampler;

struct Corner { @builtin(position) place: vec4<f32>, @location(0) at: vec2<f32> }

@vertex fn corner(@builtin(vertex_index) index: u32) -> Corner {
    let at = vec2(f32(index & 1u), f32(index >> 1u));
    return Corner(vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0), look.part.xy + at * look.part.zw);
}

// A screen is not see-through, whatever its pixels say.
@fragment fn pixel(corner: Corner) -> @location(0) vec4<f32> {
    let at = clamp(corner.at, look.within.xy, look.within.zw);
    return vec4(textureSample(picture, smoothly, at).rgb, look.opacity);
}
";

/// What stays on the card from one drawing of the window to the next.
pub struct Card {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    format: wgpu::TextureFormat,
    pictures: Vec<Held>,
    /// The machine's textures that we have opened, by name.
    opened: Vec<(String, wgpu::Texture)>,
    queue: wgpu::Queue,
}

/// A frame that the card has. It is kept, so that no other one gets its place in memory and is taken for it.
struct Held {
    frame: Frame,
    texture: wgpu::Texture,
    /// Where in there the frame begins.
    from: (u32, u32),
    /// Whether the texture is ours, for one frame after the other, and not the machine's.
    is_ours: bool,
    /// The window is being drawn with it.
    in_use: bool,
}

/// A frame to draw, and where in a texture of this size it begins.
struct Shown {
    view: wgpu::TextureView,
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

impl Card {
    /// The frame on the card, where it is put if it is not there yet. `None` if it is too large, or gone.
    fn picture(&mut self, frame: &Frame, device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Shown> {
        let place = |frame: &Frame| match &frame.pixels {
            Pixels::Memory { rgba, stride } => (rgba.as_ptr().addr(), *stride, 0),
            Pixels::Card { texture, x, y } => (Arc::as_ptr(texture).addr(), *x, *y),
        };
        let facts = |frame: &Frame| (place(frame), frame.width, frame.height);
        let there = self.pictures.iter().position(|held| facts(&held.frame) == facts(frame));
        let index = there.or_else(|| {
            if let Pixels::Card { texture, x, y } = &frame.pixels {
                if let Some(texture) = self.open(device, texture) {
                    self.pictures.push(Held { frame: frame.clone(), texture, from: (*x, *y), is_ours: false, in_use: false });
                    return Some(self.pictures.len() - 1);
                }
                // This one is read from there after all, and those to come go through memory again.
                own::leave_the_card();
            }
            let size = wgpu::Extent3d { width: frame.width, height: frame.height, depth_or_array_layers: 1 };
            if size.width.max(size.height) > device.limits().max_texture_dimension_2d {
                return None;
            }
            // The frame from before is not needed any more, but its texture is.
            let free = self.pictures.iter().position(|held| held.is_ours && !held.in_use && held.texture.size() == size);
            let texture = free.map(|index| self.pictures.swap_remove(index).texture).unwrap_or_else(|| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Android's picture"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            });
            let rows = |stride| wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: None };
            match &frame.pixels {
                Pixels::Memory { rgba, stride } => queue.write_texture(texture.as_image_copy(), rgba, rows(*stride), size),
                Pixels::Card { .. } => {
                    let rgba = frame.rows()?.iter().collect::<Vec<_>>().concat();
                    queue.write_texture(texture.as_image_copy(), &rgba, rows(frame.width * 4), size);
                }
            }
            self.pictures.push(Held { frame: frame.clone(), texture, from: (0, 0), is_ours: true, in_use: false });
            Some(self.pictures.len() - 1)
        })?;
        let held = &mut self.pictures[index];
        held.in_use = true;
        let ((left, top), size) = (held.from, held.texture.size());
        let view = held.texture.create_view(&wgpu::TextureViewDescriptor::default());
        Some(Shown { view, left, top, width: size.width, height: size.height })
    }

    /// The machine's texture. There are only a few, which come again and again.
    fn open(&mut self, device: &wgpu::Device, texture: &oe_win::pictures::Texture) -> Option<wgpu::Texture> {
        if let Some((_, opened)) = self.opened.iter().find(|(name, _)| *name == texture.name) {
            return Some(opened.clone());
        }
        let opened = shared::open(device, texture, self.format)?;
        self.opened.push((texture.name.clone(), opened.clone()));
        Some(opened)
    }
}

impl Pipeline for Card {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue, window: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Android's picture"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Android's picture"),
            layout: None,
            vertex: wgpu::VertexState { module: &shader, entry_point: None, compilation_options: Default::default(), buffers: &[] },
            primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: None,
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: window,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        // Colours are mixed as the window mixes them.
        let format = if window.is_srgb() { wgpu::TextureFormat::Rgba8UnormSrgb } else { wgpu::TextureFormat::Rgba8Unorm };
        own::draw_with(shared::card(device).unwrap_or(0));
        Self { pipeline, sampler, format, pictures: Vec::new(), opened: Vec::new(), queue: queue.clone() }
    }

    /// After every drawing of the window: what was not in it is not needed any more.
    fn trim(&mut self) {
        let (mut used, mut unused): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pictures).into_iter().partition(|held| held.in_use);
        used.iter_mut().for_each(|held| held.in_use = false);
        self.pictures = used;
        unused.retain(|held| !held.is_ours);
        if !unused.is_empty() {
            // The card may still be busy drawing the window with them, as it was before. The machine has to wait for that.
            self.queue.on_submitted_work_done(move || drop(unused));
        }
        if self.pictures.iter().all(|held| held.is_ours) {
            self.opened.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{MutexGuard, PoisonError, Weak};
    use std::time::Duration;

    use bytes::Bytes;
    use iced::futures::executor::block_on;
    use iced::Size;
    use oe_win::pictures::{Canvas, Maker, Picture, Pixels as Seen, Texture, Viewer};
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

    use super::*;

    /// A window of 8 by 4 pixels that nobody sees, drawn by Windows' own software in place of a graphics card.
    struct Window {
        device: wgpu::Device,
        queue: wgpu::Queue,
        card: Card,
        texture: wgpu::Texture,
        /// That software crashes now and then if more than one thread uses it.
        _alone: MutexGuard<'static, ()>,
    }

    const SIZE: Size<u32> = Size { width: 8, height: 4 };
    /// Rows are copied from the card in steps of this.
    const ROW: u32 = 256;
    const BLACK: [u8; 3] = [0; 3];

    impl Window {
        /// `None` on a PC that has no such software.
        fn open() -> Option<Self> {
            static ONE: Mutex<()> = Mutex::new(());
            let alone = ONE.lock().unwrap_or_else(PoisonError::into_inner);
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends: wgpu::Backends::DX12, ..Default::default() });
            let software = wgpu::RequestAdapterOptions { force_fallback_adapter: true, ..Default::default() };
            let adapter = block_on(instance.request_adapter(&software)).ok()?;
            let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: SIZE.width, height: SIZE.height, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            Some(Self { card: Card::new(&device, &queue, format), device, queue, texture, _alone: alone })
        }

        /// Draws all of it, as iced does, and returns the colours of its rows.
        fn draw(&mut self, paints: &[(Paint, Rectangle)], scale: f32) -> Vec<Vec<[u8; 3]>> {
            let viewport = Viewport::with_physical_size(SIZE, scale);
            for (paint, bounds) in paints {
                paint.prepare(&mut self.card, &self.device, &self.queue, bounds, &viewport);
            }
            let mut encoder = self.device.create_command_encoder(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.texture.create_view(&Default::default()),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            assert!(paints.iter().all(|(paint, _)| paint.draw(&self.card, &mut pass)));
            drop(pass);
            let pixels = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(ROW * SIZE.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let layout = wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(ROW), rows_per_image: None };
            let to = wgpu::TexelCopyBufferInfo { buffer: &pixels, layout };
            encoder.copy_texture_to_buffer(self.texture.as_image_copy(), to, self.texture.size());
            self.queue.submit([encoder.finish()]);
            self.card.trim();
            pixels.slice(..).map_async(wgpu::MapMode::Read, |result| result.unwrap());
            self.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let bytes = pixels.slice(..).get_mapped_range();
            let row = |row: &[u8]| row[..SIZE.width as usize * 4].chunks(4).map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect();
            bytes.chunks(ROW as usize).map(row).collect()
        }
    }

    fn at(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
        Rectangle { x, y, width, height }
    }

    /// Two columns and three rows out of the middle of a picture with four of each. Its first number is the column,
    /// the second the row. It says of itself that it is see-through.
    fn part() -> Frame {
        let rgba: Vec<u8> = (0..16).flat_map(|i| [i % 4 * 50, i / 4 * 50, 200, 0]).collect();
        let pixels = Pixels::Memory { rgba: Bytes::from(rgba).slice(4..4 + 2 * 16 + 8), stride: 16 };
        Frame { width: 2, height: 3, pixels, seq: 1 }
    }

    /// Android's machine, with a screen of 4 by 4 pixels, and what its library does with the canvas.
    struct Machine {
        maker: Maker,
        canvas: Canvas,
        viewer: Viewer,
        places: [*mut c_void; 2],
    }

    impl Machine {
        /// On the same card as the window. `None` if that cannot share pictures.
        fn start(window: &Window) -> Option<Self> {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let name = format!("oe-ui-test-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
            let maker = Maker::new(&name, 4, 4).unwrap();
            let mut canvas = maker.canvas();
            canvas.offer(shared::card(&window.device)?);
            Some(Self { places: canvas.open().unwrap(), viewer: Viewer::open(&name).unwrap(), maker, canvas })
        }

        /// Shows a picture like the one that [`part`] is cut out of, but with this much blue, and returns that part.
        fn show(&mut self, blue: u8) -> Frame {
            let rgba: Vec<u8> = (0..16).flat_map(|i| [i % 4 * 50, i / 4 * 50, blue, 0]).collect();
            // SAFETY: these are what they are said to be, and there are as many pixels as the texture has.
            unsafe {
                let device = ID3D11Device::from_raw_borrowed(&self.places[0]).unwrap();
                let texture = ID3D11Texture2D::from_raw_borrowed(&self.places[1]).unwrap();
                device.GetImmediateContext().unwrap().UpdateSubresource(texture, 0, None, rgba.as_ptr().cast(), 16, 0);
            }
            let copy = self.canvas.copy().expect("a free texture");
            assert!(self.maker.finish_texture(copy));
            let Some(Picture { pixels: Seen::Card(texture), number, .. }) = self.viewer.next(Duration::ZERO) else { panic!("no picture") };
            let whole = Frame::on_card(texture, number);
            let Pixels::Card { texture, .. } = whole.pixels else { unreachable!() };
            Frame { width: 2, height: 3, pixels: Pixels::Card { texture, x: 1, y: 0 }, seq: number }
        }
    }

    #[test]
    fn a_picture_on_the_card_looks_like_one_from_memory() {
        let Some(mut window) = Window::open() else { return };
        let Some(mut machine) = Machine::start(&window) else { return eprintln!("skipped: this software cannot share pictures") };
        // As large as it is, and three times as wide: what lies beside the part must not shine in.
        for place in [at(3.0, 1.0, 2.0, 3.0), at(1.0, 0.0, 6.0, 4.0)] {
            let from_card = window.draw(&[(Paint::new(machine.show(200), place, place, 1.0), place)], 1.0);
            assert!(window.card.pictures.iter().all(|held| !held.is_ours), "not read from there");
            let from_memory = window.draw(&[(Paint::new(part(), place, place, 1.0), place)], 1.0);
            assert_eq!(from_card, from_memory);
        }
    }

    #[test]
    fn the_machine_gets_its_textures_back_once_the_card_is_done() {
        let Some(mut window) = Window::open() else { return };
        let Some(mut machine) = Machine::start(&window) else { return eprintln!("skipped: this software cannot share pictures") };
        let place = at(0.0, 0.0, 2.0, 3.0);
        let mut last = None::<Weak<Texture>>;
        // More than there are textures, so every one comes again.
        for blue in 0..20 {
            let frame = machine.show(blue * 10);
            let Pixels::Card { texture, .. } = &frame.pixels else { unreachable!() };
            let texture = Arc::downgrade(texture);
            let drawn = window.draw(&[(Paint::new(frame, place, place, 1.0), place)], 1.0);
            assert_eq!(drawn[1][1], [100, 50, blue * 10]);
            assert!(texture.upgrade().is_some(), "it may be drawn once more");
            assert!(last.replace(texture).is_none_or(|last| last.upgrade().is_none()));
        }
        assert!(window.card.opened.len() <= 5);
        window.draw(&[], 1.0);
        assert!(window.card.pictures.is_empty() && window.card.opened.is_empty());
    }

    #[test]
    fn every_pixel_lands_in_its_place() {
        let Some(mut window) = Window::open() else { return };
        let place = at(3.0, 1.0, 2.0, 3.0);
        let drawn = window.draw(&[(Paint::new(part(), place, place, 1.0), place)], 1.0);
        let colour = |x: u8, y: u8| [(x + 1) * 50, y * 50, 200];
        assert_eq!(drawn[0], [BLACK; 8]);
        for (y, row) in (0..).zip(&drawn[1..]) {
            assert_eq!(row[..], [BLACK, BLACK, BLACK, colour(0, y), colour(1, y), BLACK, BLACK, BLACK], "row {y}");
        }
    }

    #[test]
    fn only_what_is_seen_is_drawn_on_whole_pixels() {
        let Some(mut window) = Window::open() else { return };
        // The window has two pixels to each of iced's. The left half of the picture is off the edge.
        let (place, seen) = (at(-1.0, 0.1, 2.0, 1.5), at(0.0, 0.1, 1.0, 1.5));
        let drawn = window.draw(&[(Paint::new(part(), place, seen, 1.0), seen)], 2.0);
        for (y, row) in (0..).zip(&drawn[..3]) {
            assert_eq!(row[1..3], [[100, y * 50, 200], BLACK], "row {y}");
        }
        assert_eq!(drawn[3], [BLACK; 8]);
    }

    #[test]
    fn a_new_picture_fades_in_over_the_old_one() {
        let Some(mut window) = Window::open() else { return };
        let one = |colour: [u8; 4]| Frame::new(1, 1, colour.to_vec().into(), 1);
        let place = at(0.0, 0.0, 8.0, 4.0);
        let paint = |frame, opacity| (Paint::new(frame, place, place, opacity), place);
        let drawn = window.draw(&[paint(one([200, 0, 0, 255]), 1.0), paint(one([0, 100, 0, 255]), 0.5)], 1.0);
        let [red, green, blue] = drawn[2][5];
        assert!((99..=101).contains(&red) && (49..=51).contains(&green) && blue == 0, "{:?}", drawn[2][5]);
    }

    #[test]
    fn the_card_keeps_only_what_is_drawn() {
        let Some(mut window) = Window::open() else { return };
        let place = at(0.0, 0.0, 2.0, 3.0);
        let paint = |frame: &Frame| (Paint::new(frame.clone(), place, place, 1.0), place);
        let (first, second) = (part(), part());
        window.draw(&[paint(&first)], 1.0);
        let texture = window.card.pictures[0].texture.clone();
        window.draw(&[paint(&second)], 1.0);
        assert_eq!(window.card.pictures.len(), 1);
        assert_eq!(window.card.pictures[0].texture, texture, "used again");
        // Both at once need one each.
        window.draw(&[paint(&first), paint(&second)], 1.0);
        assert_eq!(window.card.pictures.len(), 2);
        window.draw(&[], 1.0);
        assert!(window.card.pictures.is_empty());
    }
}
