//! Key mapping and macros, as the window handles them: the panels beside the screen, the editor that
//! places keys on it, and which key presses are the map's, a macro's, or Android's.

use iced::keyboard::{self, Modifiers};
use iced::Task;
use oe_core::device::EmuPhase;
use oe_core::keymap::{Control, KeyBind, KeyMaps, Point, StickKeys};
use oe_core::macros::{is_hotkey, Macros};
use oe_store::app_library::pretty_label;

use crate::app::{perform, App, Message};
use crate::keys;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Keys,
    Macros,
}

#[derive(Debug, Clone)]
pub enum MapMessage {
    TogglePanel(Panel),
    ClosePanel,
    PollForeground,
    Foreground(Option<String>),
    SetEnabled(bool),
    SetShown(bool),
    /// The editor was clicked where there is no key: a new one goes there, once its key is pressed.
    Place(Point),
    Select(Option<usize>),
    Move(usize, Point),
    Delete(usize),
    AddJoystick(StickKeys),
    Resize(usize, f32),
    Clear,
    Record,
    StopRecording,
    Play(String),
    StopPlaying,
    Playing(Option<String>),
    Rename(String, String),
    Repeat(String, u32),
    BindHotkey(String),
    Unbind(String),
    DeleteMacro(String),
}

#[derive(Default)]
pub struct MappingUi {
    pub panel: Option<Panel>,
    pub maps: KeyMaps,
    /// The app on the screen: the one whose map the editor shows.
    pub foreground: Option<String>,
    pub selected: Option<usize>,
    /// Where a new key is going, until its key is pressed.
    pub pending: Option<Point>,
    pub confirm_clear: bool,
    /// A word about the last thing that could not be done.
    pub note: Option<String>,
    pub macros: Macros,
    pub recording: bool,
    pub playing: Option<String>,
    /// A macro waiting for its key.
    pub binding: Option<String>,
}

impl MappingUi {
    /// This app's controls.
    pub fn controls(&self) -> &[Control] {
        self.maps.controls(self.foreground.as_deref())
    }

    /// The app on the screen as a person would call it.
    pub fn app_name(&self) -> Option<String> {
        self.foreground.as_deref().map(pretty_label)
    }

    /// Whether the map is doing anything now: on, with keys for the app on the screen.
    pub fn active(&self) -> bool {
        self.maps.enabled && !self.controls().is_empty()
    }

    /// Who already has this key, said plainly, or `None` when it is free.
    fn taken(&self, code: &str, except: Option<usize>) -> Option<String> {
        let label = keys::label(code);
        if self.controls().iter().enumerate().any(|(index, control)| Some(index) != except && control.uses(code)) {
            return Some(format!("{label} is already a key on this screen."));
        }
        self.macros.with_hotkey(code).map(|recorded| format!("{label} plays the macro “{}”.", recorded.name))
    }
}

/// Alt shortcuts that stay the app's whatever is mapped: the tabs, Account, Start/Stop, Back, and
/// key mapping on and off.
fn is_app_shortcut(code: &str, modifiers: Modifiers) -> bool {
    modifiers.alt() && matches!(code, "Digit1" | "Digit2" | "Digit3" | "Digit4" | "KeyA" | "KeyS" | "KeyK" | "ArrowLeft")
}

impl App {
    fn controls_mut(&mut self, change: impl FnOnce(&mut Vec<Control>)) {
        let Some(package) = self.mapping.foreground.clone() else { return };
        self.mapping.maps = self.core.keymaps_update(move |maps| {
            let controls = maps.apps.entry(package.clone()).or_default();
            change(controls);
            if controls.is_empty() {
                maps.apps.remove(&package);
            }
        });
    }

    fn close_panel(&mut self) {
        self.mapping.panel = None;
        self.mapping.pending = None;
        self.mapping.selected = None;
        self.mapping.binding = None;
        self.mapping.confirm_clear = false;
        self.mapping.note = None;
    }

    /// A key press, before the app's own handling. `Some` when it was the editor's, a macro's or the
    /// map's; `None` leaves it to the app: its shortcuts, then typing into Android.
    pub(crate) fn mapping_key(&mut self, code: Option<&'static str>, modifiers: Modifiers, repeat: bool) -> Option<Task<Message>> {
        let code = code?;
        if !self.visible() || self.device.phase != EmuPhase::Running {
            return None;
        }
        if modifiers.alt() && code == "KeyK" {
            if repeat {
                return Some(Task::none());
            }
            let on = !self.mapping.maps.enabled;
            self.mapping.maps = self.core.keymaps_update(|maps| maps.enabled = on);
            let note = if on { "Key mapping is on." } else { "Key mapping is off: keys type into Android." }.to_owned();
            self.toast = Some(note.clone());
            return Some(Task::perform(tokio::time::sleep(std::time::Duration::from_secs(4)), move |()| Message::ToastExpired(note.clone())));
        }
        if is_app_shortcut(code, modifiers) {
            return None;
        }
        if code == "Escape" {
            if self.mapping.pending.take().is_some() || self.mapping.binding.take().is_some() || self.mapping.selected.take().is_some() {
                return Some(Task::none());
            }
            if self.mapping.panel.is_some() {
                self.close_panel();
                return Some(Task::none());
            }
            return None;
        }
        // While the editor is open, keys place and change keys, and nothing reaches Android.
        if self.mapping.panel == Some(Panel::Keys) {
            if !repeat {
                self.editor_key(code);
            }
            return Some(Task::none());
        }
        if let Some(id) = self.mapping.binding.clone() {
            if !repeat {
                self.bind_macro_key(&id, code);
            }
            return Some(Task::none());
        }
        if is_hotkey(code) {
            if let Some(id) = self.mapping.macros.with_hotkey(code).map(|recorded| recorded.id.clone()) {
                if !repeat && !self.mapping.recording {
                    if self.mapping.playing.as_deref() == Some(&id) {
                        self.core.macro_stop();
                    } else {
                        self.core.macro_play(&id);
                    }
                }
                return Some(Task::none());
            }
        }
        self.core.key_event(code, true).then(Task::none)
    }

    /// A key in the editor: the new key's, the selected key's new one, or Delete to remove it.
    fn editor_key(&mut self, code: &str) {
        self.mapping.note = None;
        if let Some(at) = self.mapping.pending {
            if let Some(why) = self.mapping.taken(code, None) {
                self.mapping.note = Some(why);
                return;
            }
            let key = KeyBind::new(code, &keys::label(code));
            self.controls_mut(|controls| controls.push(Control::Tap { key, at }));
            self.mapping.pending = None;
            return;
        }
        let Some(index) = self.mapping.selected else { return };
        if matches!(code, "Delete" | "Backspace") {
            let _ = self.on_mapping(MapMessage::Delete(index));
            return;
        }
        if matches!(self.mapping.controls().get(index), Some(Control::Joystick { .. })) {
            self.mapping.note = Some("A joystick keeps its four keys. Delete it and add the other kind to change them.".to_owned());
            return;
        }
        if let Some(why) = self.mapping.taken(code, Some(index)) {
            self.mapping.note = Some(why);
            return;
        }
        let key = KeyBind::new(code, &keys::label(code));
        self.controls_mut(|controls| {
            if let Some(control) = controls.get_mut(index) {
                *control = control.with_key(key);
            }
        });
    }

    fn bind_macro_key(&mut self, id: &str, code: &str) {
        if !is_hotkey(code) {
            self.mapping.note = Some("Macros play from F1 to F12, so letters and numbers stay free for typing.".to_owned());
            return;
        }
        let taken_by_macro = self.mapping.macros.with_hotkey(code).filter(|recorded| recorded.id != id).map(|recorded| recorded.name.clone());
        if let Some(name) = taken_by_macro {
            self.mapping.note = Some(format!("{code} already plays “{name}”."));
            return;
        }
        let key = KeyBind::new(code, code);
        self.mapping.macros = self.core.macro_update(id, |recorded| recorded.hotkey = Some(key));
        self.mapping.binding = None;
        self.mapping.note = None;
    }

    pub(crate) fn on_mapping(&mut self, message: MapMessage) -> Task<Message> {
        match message {
            MapMessage::TogglePanel(panel) => {
                if self.mapping.panel == Some(panel) {
                    self.close_panel();
                    return Task::none();
                }
                self.close_panel();
                self.mapping.panel = Some(panel);
                if panel == Panel::Keys {
                    // Editing a map while a macro or a held key moves fingers on it would be a mess.
                    self.core.macro_stop();
                    self.core.release_keys();
                }
                self.on_mapping(MapMessage::PollForeground)
            }
            MapMessage::ClosePanel => {
                self.close_panel();
                Task::none()
            }
            MapMessage::PollForeground => perform(&self.core, |core| async move { core.refresh_foreground().await }, |app| {
                Message::Mapping(MapMessage::Foreground(app))
            }),
            MapMessage::Foreground(app) => {
                if app != self.mapping.foreground {
                    self.mapping.selected = None;
                    self.mapping.pending = None;
                    self.mapping.confirm_clear = false;
                }
                self.mapping.foreground = app;
                Task::none()
            }
            MapMessage::SetEnabled(on) => {
                self.mapping.maps = self.core.keymaps_update(|maps| maps.enabled = on);
                Task::none()
            }
            MapMessage::SetShown(on) => {
                self.mapping.maps = self.core.keymaps_update(|maps| maps.show_on_screen = on);
                Task::none()
            }
            MapMessage::Place(at) => {
                self.mapping.confirm_clear = false;
                if self.mapping.foreground.is_none() {
                    self.mapping.note = Some("Open the app to map on the device first.".to_owned());
                    return Task::none();
                }
                self.mapping.selected = None;
                self.mapping.pending = Some(at);
                self.mapping.note = None;
                Task::none()
            }
            MapMessage::Select(index) => {
                self.mapping.pending = None;
                self.mapping.selected = index;
                self.mapping.note = None;
                Task::none()
            }
            MapMessage::Move(index, to) => {
                self.controls_mut(|controls| {
                    if let Some(control) = controls.get_mut(index) {
                        *control = control.moved(to);
                    }
                });
                self.mapping.selected = Some(index);
                Task::none()
            }
            MapMessage::Delete(index) => {
                self.controls_mut(|controls| {
                    if index < controls.len() {
                        controls.remove(index);
                    }
                });
                self.mapping.selected = None;
                Task::none()
            }
            MapMessage::AddJoystick(kind) => {
                if self.mapping.foreground.is_none() {
                    self.mapping.note = Some("Open the app to map on the device first.".to_owned());
                    return Task::none();
                }
                let stick = Control::joystick(Point::new(0.22, 0.75), kind);
                if let Some(why) = stick.keys().iter().find_map(|key| self.mapping.taken(&key.code, None)) {
                    self.mapping.note = Some(why);
                    return Task::none();
                }
                self.controls_mut(|controls| controls.push(stick));
                self.mapping.selected = Some(self.mapping.controls().len().saturating_sub(1));
                self.mapping.note = None;
                Task::none()
            }
            MapMessage::Resize(index, factor) => {
                self.controls_mut(|controls| {
                    if let Some(control) = controls.get_mut(index) {
                        *control = control.resized(factor);
                    }
                });
                Task::none()
            }
            MapMessage::Clear => {
                if !self.mapping.confirm_clear {
                    self.mapping.confirm_clear = true;
                    return Task::none();
                }
                self.mapping.confirm_clear = false;
                self.mapping.selected = None;
                self.mapping.pending = None;
                self.controls_mut(Vec::clear);
                Task::none()
            }
            MapMessage::Record => {
                self.mapping.note = None;
                if self.core.macro_record() {
                    self.mapping.recording = true;
                } else {
                    self.mapping.note = Some("Recording needs the device running, with its screen showing here, and no macro playing.".to_owned());
                }
                Task::none()
            }
            MapMessage::StopRecording => {
                self.mapping.recording = false;
                match self.core.macro_stop_recording() {
                    Some(_) => self.mapping.macros = self.core.macros(),
                    None => self.mapping.note = Some("Nothing was recorded: tap or type on the screen while recording.".to_owned()),
                }
                Task::none()
            }
            MapMessage::Play(id) => {
                if !self.core.macro_play(&id) {
                    self.mapping.note = Some("That macro can’t play now: stop recording first, and show the device’s screen once.".to_owned());
                }
                Task::none()
            }
            MapMessage::StopPlaying => {
                self.core.macro_stop();
                Task::none()
            }
            MapMessage::Playing(id) => {
                self.mapping.playing = id;
                Task::none()
            }
            MapMessage::Rename(id, name) => {
                self.mapping.macros = self.core.macro_update(&id, |recorded| recorded.name = name);
                Task::none()
            }
            MapMessage::Repeat(id, times) => {
                self.mapping.macros = self.core.macro_update(&id, |recorded| recorded.repeat = times);
                Task::none()
            }
            MapMessage::BindHotkey(id) => {
                self.mapping.binding = Some(id);
                self.mapping.note = None;
                Task::none()
            }
            MapMessage::Unbind(id) => {
                self.mapping.macros = self.core.macro_update(&id, |recorded| recorded.hotkey = None);
                Task::none()
            }
            MapMessage::DeleteMacro(id) => {
                self.mapping.macros = self.core.macro_delete(&id);
                Task::none()
            }
        }
    }
}

/// A key's stable name from a key event, for the map: `None` for keys that cannot be mapped.
pub fn code_of(physical: &keyboard::key::Physical) -> Option<&'static str> {
    keys::code_name(physical)
}
