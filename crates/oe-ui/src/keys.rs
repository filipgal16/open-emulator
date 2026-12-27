//! Keys by where they sit on the keyboard, under the stable names key maps and macros are saved with
//! (`KeyW`, `ArrowUp`, `F5`), and the short labels their badges show.
//!
//! iced's key codes have no name of their own to save, so this is the list, and a key not on it
//! cannot be mapped.

use iced::keyboard::key::{Code, Physical};

macro_rules! names {
    ($($code:ident),* $(,)?) => {
        /// The saved name of a physical key, or `None` for one this app does not map.
        pub fn code_name(physical: &Physical) -> Option<&'static str> {
            match physical {
                $(Physical::Code(Code::$code) => Some(stringify!($code)),)*
                _ => None,
            }
        }
    };
}

names!(
    KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX,
    KeyY, KeyZ, Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
    Space, Enter, Tab, Backspace, Escape, Delete, Insert, Home, End, PageUp, PageDown, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, ShiftLeft,
    ShiftRight, ControlLeft, ControlRight, AltLeft, AltRight, CapsLock, Backquote, Backslash, BracketLeft, BracketRight, Comma, Equal, Minus,
    Period, Quote, Semicolon, Slash, Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9, NumpadAdd,
    NumpadSubtract, NumpadMultiply, NumpadDivide, NumpadDecimal, NumpadEnter,
);

/// What a key's badge says: `W`, `1`, `Space`, `↑`, `F5`.
pub fn label(code: &str) -> String {
    if let Some(letter) = code.strip_prefix("Key") {
        return letter.to_owned();
    }
    if let Some(digit) = code.strip_prefix("Digit") {
        return digit.to_owned();
    }
    if let Some(rest) = code.strip_prefix("Numpad") {
        let rest = match rest {
            "Add" => "+",
            "Subtract" => "-",
            "Multiply" => "*",
            "Divide" => "/",
            "Decimal" => ".",
            other => other,
        };
        return format!("Num {rest}");
    }
    if let Some(button) = oe_core::gamepad::label(code) {
        return button.to_owned();
    }
    match code {
        "MouseLeft" => "LMB",
        "MouseRight" => "RMB",
        "MouseMiddle" => "MMB",
        "MouseBack" => "Mouse 4",
        "MouseForward" => "Mouse 5",
        "WheelUp" => "Wheel ↑",
        "WheelDown" => "Wheel ↓",
        "ArrowUp" => "↑",
        "ArrowDown" => "↓",
        "ArrowLeft" => "←",
        "ArrowRight" => "→",
        "ShiftLeft" | "ShiftRight" => "Shift",
        "ControlLeft" | "ControlRight" => "Ctrl",
        "AltLeft" | "AltRight" => "Alt",
        "CapsLock" => "Caps",
        "Backspace" => "Bksp",
        "PageUp" => "PgUp",
        "PageDown" => "PgDn",
        "Escape" => "Esc",
        "Backquote" => "`",
        "Backslash" => "\\",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Comma" => ",",
        "Equal" => "=",
        "Minus" => "-",
        "Period" => ".",
        "Quote" => "'",
        "Semicolon" => ";",
        "Slash" => "/",
        other => other,
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_stable_names_and_short_labels() {
        assert_eq!(code_name(&Physical::Code(Code::KeyW)), Some("KeyW"));
        assert_eq!(code_name(&Physical::Code(Code::ArrowUp)), Some("ArrowUp"));
        assert_eq!(code_name(&Physical::Code(Code::F12)), Some("F12"));
        assert_eq!(code_name(&Physical::Code(Code::NumLock)), None, "not on the list: not mappable");
        assert_eq!(label("KeyW"), "W");
        assert_eq!(label("Digit7"), "7");
        assert_eq!(label("ArrowLeft"), "←");
        assert_eq!(label("ControlLeft"), "Ctrl");
        assert_eq!(label("NumpadAdd"), "Num +");
        assert_eq!(label("F5"), "F5");
        assert_eq!(label("Space"), "Space");
        assert_eq!(label("MouseRight"), "RMB");
        assert_eq!(label("PadA"), "Pad A");
    }
}
