//! Key mapping and macros on the Device tab: the keys drawn over Android's screen, the editor that
//! places them, and the two panels beside the screen.

use iced::advanced::text::Alignment as TextAlign;
use iced::alignment::Vertical;
use iced::mouse;
use iced::widget::canvas::{self, Frame, Path, Stroke, Text};
use iced::widget::{button, column, container, row, scrollable, space, text, text_input, toggler, Column};
use iced::{Alignment, Color, Element, Length, Pixels, Rectangle, Renderer, Theme};
use oe_core::keymap::{Control, Point, StickKeys};
use oe_core::macros::Macro;

use super::{action, chip, icon_action, quiet};
use crate::app::{fitted, App, Message};
use crate::icons::{icon, Icon};
use crate::mapping::{MapMessage, Panel};
use crate::theme::{self, Kind, Tokens};

/// A key badge's radius on the screen.
const BADGE: f32 = 17.0;
/// The radius of the dot under each of a stick's four letters.
const KEY_DOT: f32 = 10.0;
/// How far the mouse must move before a press is a drag: the screen's own threshold.
const DRAG: f32 = 12.0;

fn map(message: MapMessage) -> Message {
    Message::Mapping(message)
}

/// The keys of the app on the screen, drawn over it; with the editor open, also the place to put,
/// pick and move them.
pub struct KeyOverlay<'a> {
    pub controls: &'a [Control],
    /// The display's size in pixels: the frame being drawn.
    pub frame: (u32, u32),
    pub editing: bool,
    pub selected: Option<usize>,
    pub pending: Option<Point>,
    pub tokens: Tokens,
}

#[derive(Default)]
pub struct Drag {
    /// Where the button went down, and the key it went down on, if any.
    press: Option<(iced::Point, Option<usize>)>,
    at: Option<iced::Point>,
}

impl KeyOverlay<'_> {
    /// Where Android's screen is drawn inside these bounds.
    fn screen(&self, bounds: Rectangle) -> Rectangle {
        fitted(bounds.width, bounds.height, self.frame.0 as f32, self.frame.1 as f32)
    }

    fn on_screen(at: Point, screen: Rectangle) -> iced::Point {
        iced::Point::new(screen.x + at.x * screen.width, screen.y + at.y * screen.height)
    }

    fn place(at: iced::Point, screen: Rectangle) -> Point {
        Point::new((at.x - screen.x) / screen.width.max(1.0), (at.y - screen.y) / screen.height.max(1.0))
    }

    fn stick_radius(radius: f32, screen: Rectangle) -> f32 {
        radius * screen.width.min(screen.height)
    }

    /// The key nearest the point, if the point is on it.
    fn hit(&self, at: iced::Point, screen: Rectangle) -> Option<usize> {
        self.controls
            .iter()
            .enumerate()
            .filter_map(|(index, control)| {
                let distance = Self::on_screen(control.anchor(), screen).distance(at);
                let reach = match control {
                    Control::Tap { .. } => BADGE + 4.0,
                    Control::Joystick { radius, .. } => Self::stick_radius(*radius, screen).max(BADGE),
                };
                (distance <= reach).then_some((index, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index)
    }
}

fn label(frame: &mut Frame, at: iced::Point, content: &str, color: Color, size: f32) {
    frame.fill_text(Text {
        content: content.to_owned(),
        position: at,
        color,
        size: Pixels(size),
        font: theme::SEMIBOLD,
        align_x: TextAlign::Center,
        align_y: Vertical::Center,
        ..Text::default()
    });
}

fn badge(frame: &mut Frame, center: iced::Point, content: &str, fill: Color, ring: Color, ink: Color, strong: bool) {
    let length = content.chars().count() as f32;
    let radius = (BADGE + (length - 2.0).max(0.0) * 3.5).min(30.0);
    let circle = Path::circle(center, radius);
    frame.fill(&circle, fill);
    frame.stroke(&circle, Stroke::default().with_color(ring).with_width(if strong { 3.0 } else { 1.5 }));
    label(frame, center, content, ink, if length > 3.0 { 11.0 } else { 13.0 });
}

impl canvas::Program<Message> for KeyOverlay<'_> {
    type State = Drag;

    fn update(&self, state: &mut Drag, event: &canvas::Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        // Outside the editor the keys are only drawn: every click goes through to Android.
        if !self.editing {
            return None;
        }
        let screen = self.screen(bounds);
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let at = cursor.position_in(bounds)?;
                if !screen.contains(at) {
                    // Beside the screen, in the editor: nothing, and nothing for Android either.
                    return Some(canvas::Action::capture());
                }
                state.press = Some((at, self.hit(at, screen)));
                state.at = Some(at);
                Some(canvas::Action::request_redraw().and_capture())
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.press.is_some() => {
                if let Some(at) = cursor.position_in(bounds) {
                    state.at = Some(at);
                }
                Some(canvas::Action::request_redraw().and_capture())
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let (from, hit) = state.press.take()?;
                let to = state.at.take().unwrap_or(from);
                let dragged = from.distance(to) >= DRAG;
                let message = match hit {
                    Some(index) if dragged => MapMessage::Move(index, Self::place(to, screen)),
                    Some(index) => MapMessage::Select(Some(index)),
                    // A drag that started on no key moves nothing.
                    None if dragged => return Some(canvas::Action::request_redraw().and_capture()),
                    None => MapMessage::Place(Self::place(from, screen)),
                };
                Some(canvas::Action::publish(map(message)).and_capture())
            }
            _ => None,
        }
    }

    fn draw(&self, state: &Drag, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<canvas::Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let screen = self.screen(bounds);
        let accent = self.tokens.accent;
        // Lighter while playing, so they sit over the game without hiding it; firmer while editing.
        // Blending is linear, so a dark fill needs a high alpha to stay dark over a white screen
        // and keep its white letter readable there.
        let (fill, edge, ink) = if self.editing {
            (Color::from_rgba(0.0, 0.0, 0.0, 0.88), Color::from_rgba(1.0, 1.0, 1.0, 0.95), Color::WHITE)
        } else {
            (Color::from_rgba(0.0, 0.0, 0.0, 0.82), Color::from_rgba(1.0, 1.0, 1.0, 0.6), Color::from_rgba(1.0, 1.0, 1.0, 0.95))
        };
        let dragging = match (state.press, state.at) {
            (Some((from, Some(index))), Some(at)) if from.distance(at) >= DRAG => Some((index, at)),
            _ => None,
        };
        for (index, control) in self.controls.iter().enumerate() {
            let center = match dragging {
                Some((dragged, at)) if dragged == index => at,
                _ => Self::on_screen(control.anchor(), screen),
            };
            let chosen = self.selected == Some(index);
            let ring = if chosen { accent } else { edge };
            match control {
                Control::Tap { key, .. } => badge(&mut frame, center, &key.label, fill, ring, ink, chosen),
                Control::Joystick { up, left, down, right, radius, .. } => {
                    let reach = Self::stick_radius(*radius, screen);
                    let circle = Path::circle(center, reach);
                    frame.fill(&circle, Color { a: fill.a * 0.45, ..fill });
                    frame.stroke(&circle, Stroke::default().with_color(ring).with_width(if chosen { 3.0 } else { 1.5 }));
                    frame.fill(&Path::circle(center, 4.0), ring);
                    let inset = (reach - BADGE * 0.9).max(BADGE * 0.9);
                    for (key, dx, dy) in [(up, 0.0, -1.0), (left, -1.0, 0.0), (down, 0.0, 1.0), (right, 1.0, 0.0)] {
                        // Each letter on a dot of its own, so it reads over a light screen too.
                        let at = iced::Point::new(center.x + dx * inset, center.y + dy * inset);
                        frame.fill(&Path::circle(at, KEY_DOT), fill);
                        label(&mut frame, at, &key.label, ink, 12.0);
                    }
                }
            }
        }
        if let Some(at) = self.pending {
            badge(&mut frame, Self::on_screen(at, screen), "?", fill, accent, accent, true);
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(&self, state: &Drag, bounds: Rectangle, cursor: mouse::Cursor) -> mouse::Interaction {
        if !self.editing {
            // Anything but None would hide the cursor from the screen below and stall its drags.
            return mouse::Interaction::None;
        }
        if state.press.is_some_and(|(_, hit)| hit.is_some()) {
            return mouse::Interaction::Grabbing;
        }
        let screen = self.screen(bounds);
        match cursor.position_in(bounds) {
            Some(at) if self.hit(at, screen).is_some() => mouse::Interaction::Grab,
            Some(at) if screen.contains(at) => mouse::Interaction::Crosshair,
            Some(_) => mouse::Interaction::Idle,
            None => mouse::Interaction::None,
        }
    }
}

fn keycap<'a>(t: Tokens, label: String) -> Element<'a, Message> {
    container(text(label).size(theme::TEXT_XS).font(theme::SEMIBOLD)).padding([1, 6]).style(theme::keycap(t)).into()
}

fn icon_button<'a>(t: Tokens, name: Icon, message: Message) -> Element<'a, Message> {
    button(icon(name, 14.0, t.text_dim)).padding(5).style(theme::button_style(t, Kind::Ghost)).on_press(message).into()
}

fn header<'a>(t: Tokens, title: &'a str) -> Element<'a, Message> {
    row![text(title).size(theme::TEXT_XL).font(theme::SEMIBOLD).color(t.text), space().width(Length::Fill), icon_button(t, Icon::X, map(MapMessage::ClosePanel))]
        .align_y(Alignment::Center)
        .into()
}

/// The panel beside the screen.
pub fn panel(app: &App, panel: Panel) -> Element<'_, Message> {
    let body = match panel {
        Panel::Keys => keys_panel(app),
        Panel::Macros => macros_panel(app),
    };
    container(scrollable(body.padding([16, 16]))).width(300).height(Length::Fill).style(theme::panel(app.tokens)).into()
}

fn keys_panel(app: &App) -> Column<'_, Message> {
    let t = app.tokens;
    let m = &app.mapping;
    let mut page = column![header(t, "Key mapping")].spacing(14);
    page = page.push(quiet(
        t,
        match m.app_name() {
            Some(name) => format!("Keys for {name}. Every app keeps its own."),
            None => "Looking for the app on the screen…".to_owned(),
        },
    ));
    page = page.push(toggler(m.maps.enabled).label("Use key mapping (Alt+K)").size(18).text_size(theme::TEXT_SM).on_toggle(|on| map(MapMessage::SetEnabled(on))));
    page = page.push(toggler(m.maps.show_on_screen).label("Show keys on the screen").size(18).text_size(theme::TEXT_SM).on_toggle(|on| map(MapMessage::SetShown(on))));
    let hint = if m.pending.is_some() {
        "Now press the key for that spot. Esc cancels."
    } else if m.selected.is_some() {
        "Press another key to change it, or Delete to remove it. Drag it to move it."
    } else {
        "Click the screen where a button is, then press the key for it. Drag a key to move it."
    };
    page = page.push(text(hint).size(theme::TEXT_SM).color(t.text_dim));
    if let Some(note) = &m.note {
        page = page.push(text(note.clone()).size(theme::TEXT_SM).color(t.warn));
    }
    page = page.push(
        row![
            action(t, "+ WASD stick", Kind::Secondary, Some(map(MapMessage::AddJoystick(StickKeys::Wasd)))),
            action(t, "+ Arrow stick", Kind::Secondary, Some(map(MapMessage::AddJoystick(StickKeys::Arrows)))),
        ]
        .spacing(8),
    );
    let controls = m.controls();
    if controls.is_empty() {
        page = page.push(quiet(t, "No keys for this app yet.".to_owned()));
    }
    for (index, control) in controls.iter().enumerate() {
        let (keys, kind) = match control {
            Control::Tap { key, .. } => (key.label.clone(), "Tap"),
            Control::Joystick { up, left, down, right, .. } => (format!("{} {} {} {}", up.label, left.label, down.label, right.label), "Joystick"),
        };
        let pick = button(row![keycap(t, keys), text(kind).size(theme::TEXT_SM).color(t.text_dim)].spacing(8).align_y(Alignment::Center))
            .padding([4, 6])
            .style(theme::button_style(t, Kind::Nav(m.selected == Some(index))))
            .on_press(map(MapMessage::Select(Some(index))));
        let mut line = row![pick, space().width(Length::Fill)].spacing(2).align_y(Alignment::Center);
        if let Control::Joystick { .. } = control {
            line = line.push(icon_button(t, Icon::Minus, map(MapMessage::Resize(index, 0.85)))).push(icon_button(t, Icon::Plus, map(MapMessage::Resize(index, 1.15))));
        }
        page = page.push(line.push(icon_button(t, Icon::Trash, map(MapMessage::Delete(index)))));
    }
    page.push(
        row![
            action(
                t,
                if m.confirm_clear { "Click again to clear" } else { "Clear" },
                if m.confirm_clear { Kind::Danger } else { Kind::Ghost },
                (!controls.is_empty()).then_some(map(MapMessage::Clear))
            ),
            space().width(Length::Fill),
            action(t, "Done", Kind::Primary, Some(map(MapMessage::ClosePanel))),
        ]
        .align_y(Alignment::Center),
    )
}

fn macros_panel(app: &App) -> Column<'_, Message> {
    let t = app.tokens;
    let m = &app.mapping;
    let mut page = column![header(t, "Macros")].spacing(14);
    page = page.push(quiet(t, "Record what you do on the screen, then play it back: once, five times, or until you stop it.".to_owned()));
    page = page.push(if m.recording {
        icon_action(t, Icon::Stop, "Stop recording", Kind::Primary, Some(map(MapMessage::StopRecording)))
    } else {
        icon_action(t, Icon::Record, "Record", Kind::Primary, m.playing.is_none().then_some(map(MapMessage::Record)))
    });
    if m.recording {
        page = page.push(text("Recording: taps, drags, typing, mapped keys and the buttons on the right all go in.").size(theme::TEXT_SM).color(t.danger));
    }
    if let Some(note) = &m.note {
        page = page.push(text(note.clone()).size(theme::TEXT_SM).color(t.warn));
    }
    if m.macros.macros.is_empty() && !m.recording {
        page = page.push(quiet(t, "No macros yet.".to_owned()));
    }
    for recorded in &m.macros.macros {
        page = page.push(macro_card(app, recorded));
    }
    page
}

fn macro_card<'a>(app: &'a App, recorded: &'a Macro) -> Element<'a, Message> {
    let t = app.tokens;
    let m = &app.mapping;
    let id = recorded.id.clone();
    let playing = m.playing.as_deref() == Some(recorded.id.as_str());
    let rename = id.clone();
    let name = text_input("Name", &recorded.name)
        .on_input(move |name| map(MapMessage::Rename(rename.clone(), name)))
        .size(theme::TEXT_SM)
        .padding(6)
        .style(theme::input_style(t));
    let facts = format!("{} steps · {:.1} s", recorded.steps.len(), recorded.length_ms as f64 / 1000.0);
    let play = if playing {
        icon_action(t, Icon::Stop, "Stop", Kind::Secondary, Some(map(MapMessage::StopPlaying)))
    } else {
        icon_action(t, Icon::Play, "Play", Kind::Secondary, (!m.recording).then(|| map(MapMessage::Play(id.clone()))))
    };
    let mut repeats = row![].spacing(4).align_y(Alignment::Center);
    for (label, times) in [("1×", 1), ("5×", 5), ("Until stopped", 0)] {
        repeats = repeats.push(chip(t, None, label, recorded.repeat == times, Some(map(MapMessage::Repeat(id.clone(), times)))));
    }
    let key: Element<'a, Message> = match (&recorded.hotkey, m.binding.as_deref() == Some(recorded.id.as_str())) {
        (_, true) => text("Press F1 to F12…").size(theme::TEXT_SM).color(t.accent).into(),
        (Some(key), false) => row![keycap(t, key.label.clone()), icon_button(t, Icon::X, map(MapMessage::Unbind(id.clone())))].spacing(4).align_y(Alignment::Center).into(),
        (None, false) => action(t, "Set key", Kind::Ghost, Some(map(MapMessage::BindHotkey(id.clone())))),
    };
    container(
        column![
            name,
            text(facts).size(theme::TEXT_XS).color(t.faint),
            play,
            repeats,
            row![text("Key").size(theme::TEXT_XS).color(t.faint), key, space().width(Length::Fill), icon_button(t, Icon::Trash, map(MapMessage::DeleteMacro(id.clone())))]
                .spacing(8)
                .align_y(Alignment::Center),
        ]
        .spacing(8),
    )
    .padding(10)
    .style(theme::panel(t))
    .into()
}
