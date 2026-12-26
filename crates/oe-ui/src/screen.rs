//! Android's screen in the device pane: the newest frame, put on the graphics card just before it
//! is drawn, by [`Paint`].
//!
//! iced's `image` widget is not used for it. That hands an image as large as a frame (720×1280 is
//! 3.6 MB) to a worker thread to upload, and draws nothing for it until the upload is done. With a
//! new frame in an `image` every time Android's picture changed, the pane's black showed for a frame
//! each time. Only two things are still images: the fallback mirror's PNG screenshots, at most four a
//! second, and everything on a PC without a graphics card, where iced draws the window by itself. They
//! are loaded as the window draws, while it waits.
//!
//! When Android takes the pane's shape, the picture from before stands at its own shape until
//! Android has drawn the new one, and the new one fades in over it rather than replacing it at
//! once: a frame of another size is that, and fades in over [`FADE`].

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use iced::advanced::image::{self, Renderer as _};
use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse;
use iced::advanced::renderer;
use iced::advanced::widget::tree::{self, Tree};
use iced::advanced::widget::Widget;
use iced::advanced::{Clipboard, Shell};
use iced::time::Instant;
use iced::{window, Element, Event, Length, Rectangle, Renderer, Size};
use iced_renderer::fallback;
use iced_renderer::wgpu::primitive::Renderer as _;
use oe_engine::grpc::Frame;

use crate::app::fitted;
use crate::paint::Paint;

/// A picture of Android's screen.
#[derive(Debug, Clone)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// `None` for a screenshot.
    frame: Option<Frame>,
    /// The same for iced to draw, once that has been asked for.
    image: Arc<OnceLock<image::Handle>>,
}

impl Picture {
    pub fn of(frame: Frame) -> Self {
        Self { width: frame.width, height: frame.height, frame: Some(frame), image: Arc::default() }
    }

    pub fn screenshot(png: Vec<u8>, width: u32, height: u32) -> Self {
        Self { width, height, frame: None, image: Arc::new(image::Handle::from_bytes(png).into()) }
    }

    fn image(&self) -> &image::Handle {
        self.image.get_or_init(|| {
            let rows = self.frame.as_ref().and_then(Frame::rows);
            let rgba = rows.map(|rows| rows.iter().collect::<Vec<_>>().concat());
            let black = || vec![0; self.width as usize * self.height as usize * 4];
            image::Handle::from_rgba(self.width, self.height, rgba.unwrap_or_else(black))
        })
    }

    /// Draws it in the middle of `pane`, as large as it fits. False if it cannot be read.
    fn draw(&self, renderer: &mut Renderer, pane: Rectangle, opacity: f32) -> bool {
        let place = placed(pane, self.width, self.height);
        if let (fallback::Renderer::Primary(card), Some(frame)) = (&mut *renderer, &self.frame) {
            if let Some(seen) = place.intersection(&pane) {
                card.draw_primitive(seen, Paint::new(frame.clone(), place, seen, opacity));
            }
            return true;
        }
        let there = renderer.load_image(self.image()).is_ok();
        if there {
            // As iced's `image` draws: smoothly scaled, on whole pixels.
            renderer.draw_image(image::Image::new(self.image().clone()).snap(true).opacity(opacity), place, pane);
        }
        there
    }
}

pub struct Screen {
    picture: Picture,
}

/// How long a picture of a new shape takes to fade in over the last one.
const FADE: Duration = Duration::from_millis(200);

/// How far a fade begun `elapsed` ago is: 0 to 1, easing in and out.
fn faded(elapsed: Duration) -> f32 {
    let t = (elapsed.as_secs_f32() / FADE.as_secs_f32()).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// A picture being faded out, at its own size, and when the one replacing it came.
struct Fade {
    from: Picture,
    start: Instant,
}

#[derive(Default)]
struct State {
    /// The picture drawn last.
    drawn: Option<Picture>,
    fading: Option<Fade>,
}

/// Android's screen showing `picture`, as large as it fits, centred: where [`fitted`] puts it, so a
/// click lands where the picture is.
pub fn screen(picture: Picture) -> Screen {
    Screen { picture }
}

impl<Message, Theme> Widget<Message, Theme, Renderer> for Screen {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    /// Notes each picture as it is drawn; one of another size starts a fade from the last, which
    /// asks for frames until it is done.
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let Event::Window(window::Event::RedrawRequested(now)) = event else { return };
        let state = tree.state.downcast_mut::<State>();
        if let Some(from) = state.drawn.take()
            && (from.width, from.height) != (self.picture.width, self.picture.height)
        {
            state.fading = Some(Fade { from, start: *now });
        }
        state.drawn = Some(self.picture.clone());
        match &state.fading {
            Some(fade) if now.saturating_duration_since(fade.start) < FADE => shell.request_redraw(),
            _ => state.fading = None,
        }
    }

    fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let pane = layout.bounds();
        // The picture being replaced stays under the new one, each at its own shape, until the new
        // one has faded in.
        let mut opacity = 1.0;
        if let Some(fade) = &tree.state.downcast_ref::<State>().fading
            && fade.from.draw(renderer, pane, 1.0)
        {
            opacity = faded(Instant::now().saturating_duration_since(fade.start));
        }
        self.picture.draw(renderer, pane, opacity);
    }
}

/// Where a `width` by `height` frame is drawn in `bounds`: as large as it fits, centred.
fn placed(bounds: Rectangle, width: u32, height: u32) -> Rectangle {
    let fit = fitted(bounds.width, bounds.height, width as f32, height as f32);
    Rectangle { x: bounds.x + fit.x, y: bounds.y + fit.y, ..fit }
}

impl<Message, Theme> From<Screen> for Element<'_, Message, Theme, Renderer> {
    fn from(screen: Screen) -> Self {
        Element::new(screen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::Point;

    #[test]
    fn a_portrait_frame_is_drawn_centred_in_the_pane_where_the_pane_is() {
        let pane = Rectangle::new(Point::new(10.0, 120.0), Size::new(1000.0, 640.0));
        assert_eq!(placed(pane, 720, 1280), Rectangle::new(Point::new(330.0, 120.0), Size::new(360.0, 640.0)));
    }

    #[test]
    fn a_frame_a_hair_off_the_panes_shape_covers_it_with_no_line_of_black() {
        // Measured: a 1300x834 pane at 125 % gets Android at 1280x820, the nearest even display.
        let pane = Rectangle::new(Point::new(0.0, 56.0), Size::new(1040.0, 667.2));
        let drawn = placed(pane, 1280, 820);
        assert!(drawn.x <= pane.x && drawn.y <= pane.y, "{drawn:?}");
        assert!(drawn.x + drawn.width >= pane.x + pane.width && drawn.y + drawn.height >= pane.y + pane.height, "{drawn:?}");
        assert!(drawn.height - pane.height < 2.0, "only the rounding is lost off the edge: {drawn:?}");
    }

    #[test]
    fn a_new_shape_fades_in_smoothly_and_is_whole_at_the_end() {
        assert_eq!(faded(Duration::ZERO), 0.0);
        assert_eq!(faded(FADE), 1.0);
        assert_eq!(faded(FADE * 3), 1.0);
        let steps: Vec<f32> = (0..=10).map(|i| faded(FADE * i / 10)).collect();
        assert!(steps.windows(2).all(|pair| pair[0] < pair[1]), "{steps:?}");
        assert!((faded(FADE / 2) - 0.5).abs() < 1e-6, "half way at half time");
    }

    #[test]
    fn a_landscape_frame_fills_the_width_of_a_tall_pane() {
        let pane = Rectangle::new(Point::new(0.0, 50.0), Size::new(640.0, 1000.0));
        assert_eq!(placed(pane, 1280, 720), Rectangle::new(Point::new(0.0, 370.0), Size::new(640.0, 360.0)));
    }
}
