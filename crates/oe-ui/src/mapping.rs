//! Key mapping and macros, as the window handles them: the panels beside the screen, the editor that
//! places keys on it, and which key presses are the map's, a macro's, or Android's.

use iced::keyboard::{self, Modifiers};
use iced::Task;
use oe_core::device::EmuPhase;
use oe_core::keymap::{Act, Control, KeyBind, KeyMapFile, KeyMaps, Point, StickKeys};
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
    AddAim,
    /// A key for the new spot that cannot be pressed for it.
    UseKey(&'static str),
    Act(usize, Act),
    /// This app's keys into a file, or a file's keys here.
    Save,
    Load,
    Loaded(Result<KeyMapFile, String>),
    Told(Option<String>),
    /// The keys of another app, for this one.
    CopyFrom(String),
    Undo,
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
    /// The keys an app had before all of them were changed at once.
    pub before: Option<(String, Vec<Control>)>,
    /// A word about the last thing that could not be done.
    pub note: Option<String>,
    pub macros: Macros,
    pub recording: bool,
    pub playing: Option<String>,
    /// A macro that the next click on its button deletes.
    pub confirm_macro: Option<String>,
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

    /// The other apps that have keys, by package and name.
    pub fn others(&self) -> impl Iterator<Item = (&str, String)> {
        self.maps.apps.keys().filter(|package| Some(*package) != self.foreground.as_ref()).map(|package| (package.as_str(), pretty_label(package)))
    }

    /// Whether the mouse has a place where it looks around.
    pub fn has_aim(&self) -> bool {
        self.controls().iter().any(|control| matches!(control, Control::Aim { .. }))
    }

    /// Whether a change of all of this app's keys can be taken back.
    pub fn can_undo(&self) -> bool {
        self.before.as_ref().is_some_and(|(package, _)| Some(package) == self.foreground.as_ref())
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
    modifiers.alt() && matches!(code, "Digit1" | "Digit2" | "Digit3" | "Digit4" | "KeyA" | "KeyS" | "KeyP" | "KeyK" | "KeyH" | "KeyR" | "ArrowLeft")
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

    /// Puts `new` in the place of all of this app's keys. [`MapMessage::Undo`] brings them back.
    fn replace_controls(&mut self, new: Vec<Control>) {
        let Some(package) = self.mapping.foreground.clone() else { return };
        self.mapping.before = Some((package, self.mapping.controls().to_vec()));
        self.mapping.selected = None;
        self.mapping.pending = None;
        self.controls_mut(|controls| *controls = new);
    }

    /// Adds a control and picks it, unless one of its keys does something already.
    fn add_control(&mut self, control: Control) {
        if self.mapping.foreground.is_none() {
            self.mapping.note = Some("Open the app to map on the device first.".to_owned());
            return;
        }
        if let Some(why) = control.keys().iter().find_map(|key| self.mapping.taken(&key.code, None)) {
            self.mapping.note = Some(why);
            return;
        }
        self.controls_mut(|controls| controls.push(control));
        self.mapping.pending = None;
        self.mapping.selected = self.mapping.controls().len().checked_sub(1);
        self.mapping.note = None;
    }

    /// A button of the mouse or the gamepad, or a turn of the wheel, which are keys to a map. True
    /// when the editor or the map took it.
    pub(crate) fn mapping_button(&mut self, code: &'static str) -> bool {
        if !self.visible() || self.device.phase != EmuPhase::Running {
            return false;
        }
        if self.mapping.panel == Some(Panel::Keys) {
            let wanted = self.mapping.pending.is_some() || self.mapping.selected.is_some();
            if wanted {
                self.editor_key(code);
            }
            return wanted;
        }
        self.core.key_event(code, true)
    }

    fn close_panel(&mut self) {
        self.mapping.panel = None;
        self.mapping.pending = None;
        self.mapping.selected = None;
        self.mapping.binding = None;
        self.mapping.confirm_clear = false;
        self.mapping.confirm_macro = None;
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
            let note = if on { "Key mapping is on." } else { "Key mapping is off: keys type into Android." };
            return Some(self.say(note, 4));
        }
        if is_app_shortcut(code, modifiers) {
            return None;
        }
        if code == "Escape" && self.core.is_aiming() {
            self.core.stop_aiming();
            return Some(Task::none());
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
            self.add_control(Control::tap(KeyBind::new(code, &keys::label(code)), at));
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
                self.add_control(Control::joystick(Point::new(0.22, 0.75), kind));
                Task::none()
            }
            MapMessage::AddAim => {
                self.add_control(Control::Aim { key: KeyBind::new("Backquote", &keys::label("Backquote")), at: Point::new(0.68, 0.45), speed: 1.0 });
                Task::none()
            }
            MapMessage::UseKey(code) => {
                self.editor_key(code);
                Task::none()
            }
            MapMessage::Act(index, act) => {
                self.controls_mut(|controls| {
                    if let Some(control) = controls.get_mut(index) {
                        *control = control.acting(act);
                    }
                });
                Task::none()
            }
            MapMessage::Save => {
                let Some(app) = self.mapping.foreground.clone() else { return Task::none() };
                let file = KeyMapFile { app, controls: self.mapping.controls().to_vec() };
                let name = format!("{} keys.json", self.mapping.app_name().unwrap_or_default());
                Task::perform(
                    async move {
                        let picked = rfd::AsyncFileDialog::new().set_file_name(&name).add_filter("Key map", &["json"]).save_file().await?;
                        let text = serde_json::to_string_pretty(&file).ok()?;
                        Some(match picked.write(text.as_bytes()).await {
                            Ok(()) => "Saved. The file works on any PC with open-emulator.".to_owned(),
                            Err(error) => format!("Could not save it: {error}"),
                        })
                    },
                    |told| Message::Mapping(MapMessage::Told(told)),
                )
            }
            MapMessage::Load => Task::perform(
                async {
                    let picked = rfd::AsyncFileDialog::new().add_filter("Key map", &["json"]).pick_file().await?;
                    let path = picked.path().to_owned();
                    let small = std::fs::metadata(&path).is_ok_and(|file| file.len() < 1 << 20);
                    let text = if small { std::fs::read_to_string(&path).ok() } else { None };
                    Some(text.and_then(|text| KeyMapFile::read(&text)).ok_or_else(|| "There are no keys in that file that open-emulator can read.".to_owned()))
                },
                |read| Message::Mapping(read.map_or(MapMessage::Told(None), MapMessage::Loaded)),
            ),
            MapMessage::Loaded(Ok(file)) => {
                self.mapping.note = None;
                if Some(&file.app) != self.mapping.foreground.as_ref() && !file.app.is_empty() {
                    self.mapping.note = Some(format!("These keys were made for {}. Drag them to where they belong here.", pretty_label(&file.app)));
                }
                self.replace_controls(file.controls);
                Task::none()
            }
            MapMessage::Loaded(Err(why)) => {
                self.mapping.note = Some(why);
                Task::none()
            }
            MapMessage::Told(told) => {
                self.mapping.note = told;
                Task::none()
            }
            MapMessage::CopyFrom(package) => {
                let controls = self.mapping.maps.controls(Some(&package)).to_vec();
                self.mapping.note = None;
                self.replace_controls(controls);
                Task::none()
            }
            MapMessage::Undo => {
                if self.mapping.can_undo() && let Some((_, controls)) = self.mapping.before.take() {
                    self.mapping.selected = None;
                    self.mapping.note = None;
                    self.controls_mut(|now| *now = controls);
                }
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
                self.replace_controls(Vec::new());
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
            MapMessage::DeleteMacro(id) if self.mapping.confirm_macro.as_ref() != Some(&id) => {
                self.mapping.confirm_macro = Some(id);
                Task::none()
            }
            MapMessage::DeleteMacro(id) => {
                self.mapping.confirm_macro = None;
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
