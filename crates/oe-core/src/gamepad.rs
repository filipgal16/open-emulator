//! A gamepad on this PC, for Android. A key map with its buttons in it plays the screen with it.
//! Otherwise Android gets a gamepad of its own that does what the real one does, which many games
//! know what to do with.
//!
//! Android's own `hid` command makes that gamepad: it hands the description of a USB device and what
//! it reports to the kernel, which cannot tell it from one that is plugged in.

use oe_win::gamepad::{PadState, BUTTONS};

/// How far a trigger has to be pulled to count as pressed, and how far let go to count as not.
const PULLED: u8 = 90;
const LET_GO: u8 = 60;
/// A stick nearer to its middle than this is at rest: none ever stands quite still.
const REST: f32 = 4000.0;

/// The buttons that are pressed now, by the names key maps have for them. `before` are those that
/// were, which the triggers need: one has to be let go further than it was pulled.
pub fn pressed(pad: &PadState, before: &[&'static str]) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = BUTTONS.iter().filter(|(bit, _)| pad.buttons & bit != 0).map(|(_, name)| *name).collect();
    for (name, pulled) in [("PadLT", pad.triggers.0), ("PadRT", pad.triggers.1)] {
        if pulled >= PULLED || (pulled > LET_GO && before.contains(&name)) {
            names.push(name);
        }
    }
    names
}

/// A stick from -1 to 1, right and down.
pub fn stick((x, y): (i16, i16)) -> (f32, f32) {
    (f32::from(x) / 32768.0, -f32::from(y) / 32768.0)
}

/// What the real one's buttons are called where a key shows on the screen.
pub fn label(code: &str) -> Option<&'static str> {
    Some(match code {
        "PadA" => "Pad A",
        "PadB" => "Pad B",
        "PadX" => "Pad X",
        "PadY" => "Pad Y",
        "PadLB" => "LB",
        "PadRB" => "RB",
        "PadLT" => "LT",
        "PadRT" => "RT",
        "PadBack" => "View",
        "PadStart" => "Menu",
        "PadL3" => "L3",
        "PadR3" => "R3",
        "PadUp" => "Pad ↑",
        "PadDown" => "Pad ↓",
        "PadLeft" => "Pad ←",
        "PadRight" => "Pad →",
        _ => return None,
    })
}

/// The pad as Android is to see it: with its sticks at rest quite still.
pub fn steady(pad: PadState) -> PadState {
    let still = |(x, y): (i16, i16)| if f32::from(x).hypot(f32::from(y)) < REST { (0, 0) } else { (x, y) };
    PadState { left: still(pad.left), right: still(pad.right), ..pad }
}

/// What the gamepad says about itself, as the USB rules for such devices have it: four 16-bit axes
/// for the sticks, two 8-bit ones for the triggers, sixteen buttons, and the cross.
const DESCRIPTION: &[u8] = &[
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, // a gamepad
    0x09, 0x30, 0x09, 0x31, 0x09, 0x33, 0x09, 0x34, // X, Y, Rx, Ry
    0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00, 0x75, 0x10, 0x95, 0x04, 0x81, 0x02, // from 0 to 65535
    0x09, 0x32, 0x09, 0x35, // Z, Rz
    0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, // from 0 to 255
    0x05, 0x09, 0x19, 0x01, 0x29, 0x10, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x10, 0x81, 0x02, // buttons 1 to 16
    0x05, 0x01, 0x09, 0x39, 0x15, 0x01, 0x25, 0x08, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, // the cross, 1 to 8 clockwise from up
    0x75, 0x04, 0x95, 0x01, 0x81, 0x03, // and four bits left over
    0xc0,
];

/// The line that plugs it in. It says it is the Xbox gamepad every Android has a layout for.
pub fn plug_in() -> String {
    format!(r#"{{"id":1,"command":"register","name":"open-emulator gamepad","vid":1118,"pid":654,"bus":"usb","descriptor":{DESCRIPTION:?}}}"#)
}

/// The line that says what is pressed now.
pub fn report(pad: &PadState) -> String {
    let mut bytes = Vec::with_capacity(13);
    let across = |value: i16| (i32::from(value) + 32768) as u16;
    let down = |value: i16| (32767 - i32::from(value)) as u16;
    for axis in [across(pad.left.0), down(pad.left.1), across(pad.right.0), down(pad.right.1)] {
        bytes.extend(axis.to_le_bytes());
    }
    bytes.extend([pad.triggers.0, pad.triggers.1]);
    // Where the kernel expects each of them among a gamepad's buttons, the first being 0. C and Z,
    // and the triggers as buttons, are ones this gamepad has not.
    let place = |name: &str| match name {
        "PadA" => Some(0),
        "PadB" => Some(1),
        "PadX" => Some(3),
        "PadY" => Some(4),
        "PadLB" => Some(6),
        "PadRB" => Some(7),
        "PadBack" => Some(10),
        "PadStart" => Some(11),
        "PadL3" => Some(13),
        "PadR3" => Some(14),
        _ => None,
    };
    let buttons = BUTTONS.iter().filter(|(bit, _)| pad.buttons & bit != 0).filter_map(|(_, name)| place(name)).fold(0u16, |all, bit| all | 1 << bit);
    bytes.extend(buttons.to_le_bytes());
    let is = |name: &str| BUTTONS.iter().any(|(bit, of)| *of == name && pad.buttons & bit != 0);
    bytes.push(match (is("PadUp"), is("PadRight"), is("PadDown"), is("PadLeft")) {
        (true, false, false, false) => 1,
        (true, true, false, false) => 2,
        (false, true, false, false) => 3,
        (false, true, true, false) => 4,
        (false, false, true, false) => 5,
        (false, false, true, true) => 6,
        (false, false, false, true) => 7,
        (true, false, false, true) => 8,
        _ => 0,
    });
    format!(r#"{{"id":1,"command":"report","report":{bytes:?}}}"#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gamepad_reports_as_the_description_says_it_does() {
        let rest = report(&PadState::default());
        assert_eq!(rest, r#"{"id":1,"command":"report","report":[0, 128, 255, 127, 0, 128, 255, 127, 0, 0, 0, 0, 0]}"#);
        let pushed = PadState { buttons: 0x8000 | 0x0001 | 0x0008, triggers: (0, 255), left: (i16::MIN, i16::MAX), right: (i16::MAX, i16::MIN) };
        assert_eq!(report(&pushed), r#"{"id":1,"command":"report","report":[0, 0, 0, 0, 255, 255, 255, 255, 0, 255, 16, 0, 2]}"#);
        serde_json::from_str::<serde_json::Value>(&plug_in()).unwrap();
        serde_json::from_str::<serde_json::Value>(&rest).unwrap();
    }

    #[test]
    fn a_trigger_does_not_flicker_between_pulled_and_let_go() {
        let at = |pulled| PadState { triggers: (0, pulled), ..PadState::default() };
        assert!(pressed(&at(80), &[]).is_empty());
        assert_eq!(pressed(&at(95), &[]), ["PadRT"]);
        assert_eq!(pressed(&at(80), &["PadRT"]), ["PadRT"]);
        assert!(pressed(&at(50), &["PadRT"]).is_empty());
        assert_eq!(pressed(&PadState { buttons: 0x1010, ..PadState::default() }, &[]), ["PadA", "PadStart"]);
    }

    #[test]
    fn a_stick_that_trembles_is_at_rest() {
        let pad = PadState { left: (900, -1200), right: (20000, 100), ..PadState::default() };
        assert_eq!((steady(pad).left, steady(pad).right), ((0, 0), (20000, 100)));
        assert_eq!(stick((i16::MIN, i16::MIN)), (-1.0, 1.0));
    }
}
