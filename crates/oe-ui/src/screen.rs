//! Android's screen in the device pane: the newest frame, put on the graphics card just before it
//! is drawn.
//!
//! iced's `image` widget hands an image as large as a frame (720×1280 is 3.6 MB) to a worker
//! thread to upload, and draws nothing for it until the upload is done. With a new frame in an
//! `image` every time Android's picture changed, the pane's black showed for a frame each time.
//! Waiting for the worker before showing a frame costs a frame or more instead: it hears that an
//! upload is done through a wgpu callback that can wait for the window's next frame, and for
//! longer when nothing else is drawing. So this widget uploads the frame itself, with iced's
//! blocking `load_image`, as the window draws: a copy of a few megabytes, after which the frame is
//! on the GPU and draws at once. A frame already there is not uploaded again, and the one it
//! replaces is freed as the window draws. The fallback mirror's PNG screenshots, at most four a
//! second, are decoded here too, as they are drawn.

use iced::advanced::image;
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{Tree, Widget};
use iced::advanced::mouse;
use iced::{Element, Length, Rectangle, Size};

use crate::app::fitted;

pub struct Screen {
    frame: image::Handle,
    width: u32,
    height: u32,
}

/// Android's screen showing `frame`, `width` by `height` pixels, as large as it fits, centred: where
/// [`fitted`] puts it, so a click lands where the picture is.
pub fn screen(frame: image::Handle, width: u32, height: u32) -> Screen {
    Screen { frame, width, height }
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer> for Screen
where
    Renderer: image::Renderer<Handle = image::Handle>,
{
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        // The allocation is not kept: the frame is drawn, and so kept on the GPU, every time the
        // window draws, until a newer one replaces it. A frame that cannot be read is not drawn,
        // as before.
        if renderer.load_image(&self.frame).is_err() {
            return;
        }
        let bounds = layout.bounds();
        // As iced's `image` draws: smoothly scaled, on whole pixels.
        renderer.draw_image(image::Image::new(self.frame.clone()).snap(true), placed(bounds, self.width, self.height), bounds);
    }
}

/// Where a `width` by `height` frame is drawn in `bounds`: as large as it fits, centred.
fn placed(bounds: Rectangle, width: u32, height: u32) -> Rectangle {
    let fit = fitted(bounds.width, bounds.height, width as f32, height as f32);
    Rectangle { x: bounds.x + fit.x, y: bounds.y + fit.y, ..fit }
}

impl<'a, Message, Theme, Renderer> From<Screen> for Element<'a, Message, Theme, Renderer>
where
    Renderer: image::Renderer<Handle = image::Handle> + 'a,
{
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
    fn a_landscape_frame_fills_the_width_of_a_tall_pane() {
        let pane = Rectangle::new(Point::new(0.0, 50.0), Size::new(640.0, 1000.0));
        assert_eq!(placed(pane, 1280, 720), Rectangle::new(Point::new(0.0, 370.0), Size::new(640.0, 360.0)));
    }
}
