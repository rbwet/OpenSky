//! Maps winit physical keys to the USB HID usages the protocol carries.

use opensky_protocol::keymap::usage as u;
use winit::keyboard::KeyCode;

/// HID usage for a physical key, or `None` for keys the protocol does not carry.
pub fn hid_usage(code: KeyCode) -> Option<u16> {
    use KeyCode::*;
    Some(match code {
        KeyA => u::A,
        KeyB => u::A + 1,
        KeyC => u::A + 2,
        KeyD => u::A + 3,
        KeyE => u::A + 4,
        KeyF => u::A + 5,
        KeyG => u::A + 6,
        KeyH => u::A + 7,
        KeyI => u::A + 8,
        KeyJ => u::A + 9,
        KeyK => u::A + 10,
        KeyL => u::A + 11,
        KeyM => u::A + 12,
        KeyN => u::A + 13,
        KeyO => u::A + 14,
        KeyP => u::A + 15,
        KeyQ => u::A + 16,
        KeyR => u::A + 17,
        KeyS => u::A + 18,
        KeyT => u::A + 19,
        KeyU => u::A + 20,
        KeyV => u::A + 21,
        KeyW => u::A + 22,
        KeyX => u::A + 23,
        KeyY => u::A + 24,
        KeyZ => u::Z,
        Digit1 => u::DIGIT1,
        Digit2 => u::DIGIT1 + 1,
        Digit3 => u::DIGIT1 + 2,
        Digit4 => u::DIGIT1 + 3,
        Digit5 => u::DIGIT1 + 4,
        Digit6 => u::DIGIT1 + 5,
        Digit7 => u::DIGIT1 + 6,
        Digit8 => u::DIGIT1 + 7,
        Digit9 => u::DIGIT1 + 8,
        Digit0 => u::DIGIT0,
        Enter => u::ENTER,
        Escape => u::ESCAPE,
        Backspace => u::BACKSPACE,
        Tab => u::TAB,
        Space => u::SPACE,
        Minus => u::MINUS,
        Equal => u::EQUAL,
        BracketLeft => u::BRACKET_LEFT,
        BracketRight => u::BRACKET_RIGHT,
        Backslash => u::BACKSLASH,
        Semicolon => u::SEMICOLON,
        Quote => u::QUOTE,
        Backquote => u::BACKQUOTE,
        Comma => u::COMMA,
        Period => u::PERIOD,
        Slash => u::SLASH,
        CapsLock => u::CAPS_LOCK,
        F1 => u::F1,
        F2 => u::F1 + 1,
        F3 => u::F1 + 2,
        F4 => u::F1 + 3,
        F5 => u::F1 + 4,
        F6 => u::F1 + 5,
        F7 => u::F1 + 6,
        F8 => u::F1 + 7,
        F9 => u::F1 + 8,
        F10 => u::F1 + 9,
        F11 => u::F1 + 10,
        F12 => u::F12,
        F13 => u::F13,
        F14 => u::F13 + 1,
        F15 => u::F13 + 2,
        F16 => u::F13 + 3,
        F17 => u::F13 + 4,
        F18 => u::F13 + 5,
        F19 => u::F13 + 6,
        F20 => u::F20,
        PrintScreen => u::PRINT_SCREEN,
        ScrollLock => u::SCROLL_LOCK,
        Pause => u::PAUSE,
        Insert => u::INSERT,
        Home => u::HOME,
        PageUp => u::PAGE_UP,
        Delete => u::DELETE,
        End => u::END,
        PageDown => u::PAGE_DOWN,
        ArrowRight => u::ARROW_RIGHT,
        ArrowLeft => u::ARROW_LEFT,
        ArrowDown => u::ARROW_DOWN,
        ArrowUp => u::ARROW_UP,
        NumLock => u::NUM_LOCK,
        NumpadDivide => u::NUMPAD_DIVIDE,
        NumpadMultiply => u::NUMPAD_MULTIPLY,
        NumpadSubtract => u::NUMPAD_SUBTRACT,
        NumpadAdd => u::NUMPAD_ADD,
        NumpadEnter => u::NUMPAD_ENTER,
        Numpad1 => u::NUMPAD1,
        Numpad2 => u::NUMPAD1 + 1,
        Numpad3 => u::NUMPAD1 + 2,
        Numpad4 => u::NUMPAD1 + 3,
        Numpad5 => u::NUMPAD1 + 4,
        Numpad6 => u::NUMPAD1 + 5,
        Numpad7 => u::NUMPAD1 + 6,
        Numpad8 => u::NUMPAD1 + 7,
        Numpad9 => u::NUMPAD9,
        Numpad0 => u::NUMPAD0,
        NumpadDecimal => u::NUMPAD_DECIMAL,
        NumpadEqual => u::NUMPAD_EQUAL,
        NumpadComma => u::NUMPAD_COMMA,
        IntlBackslash => u::INTL_BACKSLASH,
        ContextMenu => u::CONTEXT_MENU,
        AudioVolumeMute => u::MUTE,
        AudioVolumeUp => u::VOLUME_UP,
        AudioVolumeDown => u::VOLUME_DOWN,
        IntlRo => u::INTL_RO,
        IntlYen => u::INTL_YEN,
        Lang1 => u::LANG1,
        Lang2 => u::LANG2,
        ControlLeft => u::CONTROL_LEFT,
        ShiftLeft => u::SHIFT_LEFT,
        AltLeft => u::ALT_LEFT,
        SuperLeft => u::META_LEFT,
        ControlRight => u::CONTROL_RIGHT,
        ShiftRight => u::SHIFT_RIGHT,
        AltRight => u::ALT_RIGHT,
        SuperRight => u::META_RIGHT,
        Fn => u::FN,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensky_protocol::keymap::hid_to_mac_vk;

    const ALL: &[KeyCode] = &[
        KeyCode::KeyA, KeyCode::KeyB, KeyCode::KeyC, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyF, KeyCode::KeyG,
        KeyCode::KeyH, KeyCode::KeyI, KeyCode::KeyJ, KeyCode::KeyK, KeyCode::KeyL, KeyCode::KeyM, KeyCode::KeyN,
        KeyCode::KeyO, KeyCode::KeyP, KeyCode::KeyQ, KeyCode::KeyR, KeyCode::KeyS, KeyCode::KeyT, KeyCode::KeyU,
        KeyCode::KeyV, KeyCode::KeyW, KeyCode::KeyX, KeyCode::KeyY, KeyCode::KeyZ, KeyCode::Digit0, KeyCode::Digit1,
        KeyCode::Digit2, KeyCode::Digit3, KeyCode::Digit4, KeyCode::Digit5, KeyCode::Digit6, KeyCode::Digit7,
        KeyCode::Digit8, KeyCode::Digit9, KeyCode::Enter, KeyCode::Escape, KeyCode::Backspace, KeyCode::Tab,
        KeyCode::Space, KeyCode::Minus, KeyCode::Equal, KeyCode::BracketLeft, KeyCode::BracketRight,
        KeyCode::Backslash, KeyCode::Semicolon, KeyCode::Quote, KeyCode::Backquote, KeyCode::Comma, KeyCode::Period,
        KeyCode::Slash, KeyCode::CapsLock, KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F4, KeyCode::F5,
        KeyCode::F6, KeyCode::F7, KeyCode::F8, KeyCode::F9, KeyCode::F10, KeyCode::F11, KeyCode::F12, KeyCode::F13,
        KeyCode::F14, KeyCode::F15, KeyCode::F16, KeyCode::F17, KeyCode::F18, KeyCode::F19, KeyCode::F20,
        KeyCode::Insert, KeyCode::Home, KeyCode::PageUp, KeyCode::Delete, KeyCode::End, KeyCode::PageDown,
        KeyCode::ArrowRight, KeyCode::ArrowLeft, KeyCode::ArrowDown, KeyCode::ArrowUp, KeyCode::NumLock,
        KeyCode::NumpadDivide, KeyCode::NumpadMultiply, KeyCode::NumpadSubtract, KeyCode::NumpadAdd,
        KeyCode::NumpadEnter, KeyCode::Numpad0, KeyCode::Numpad1, KeyCode::Numpad2, KeyCode::Numpad3,
        KeyCode::Numpad4, KeyCode::Numpad5, KeyCode::Numpad6, KeyCode::Numpad7, KeyCode::Numpad8, KeyCode::Numpad9,
        KeyCode::NumpadDecimal, KeyCode::NumpadEqual, KeyCode::NumpadComma, KeyCode::IntlBackslash,
        KeyCode::ContextMenu, KeyCode::AudioVolumeMute, KeyCode::AudioVolumeUp, KeyCode::AudioVolumeDown,
        KeyCode::IntlRo, KeyCode::IntlYen, KeyCode::Lang1, KeyCode::Lang2, KeyCode::ControlLeft, KeyCode::ShiftLeft,
        KeyCode::AltLeft, KeyCode::SuperLeft, KeyCode::ControlRight, KeyCode::ShiftRight, KeyCode::AltRight,
        KeyCode::SuperRight, KeyCode::Fn,
    ];

    #[test]
    fn every_mapped_key_has_a_distinct_usage_and_a_mac_keycode() {
        let mut seen = std::collections::HashMap::new();
        for &code in ALL {
            let usage = hid_usage(code).unwrap_or_else(|| panic!("{code:?} is unmapped"));
            if let Some(prev) = seen.insert(usage, code) {
                panic!("{prev:?} and {code:?} both map to usage {usage:#x}");
            }
            assert!(hid_to_mac_vk(usage).is_some(), "{code:?} (usage {usage:#x}) has no macOS keycode on the host");
        }
        assert_eq!(seen.len(), ALL.len());
    }

    #[test]
    fn spot_checks_against_the_hid_table() {
        assert_eq!(hid_usage(KeyCode::KeyA), Some(0x04));
        assert_eq!(hid_usage(KeyCode::KeyM), Some(0x10));
        assert_eq!(hid_usage(KeyCode::KeyZ), Some(0x1D));
        assert_eq!(hid_usage(KeyCode::Digit1), Some(0x1E));
        assert_eq!(hid_usage(KeyCode::Digit9), Some(0x26));
        assert_eq!(hid_usage(KeyCode::Digit0), Some(0x27));
        assert_eq!(hid_usage(KeyCode::F12), Some(0x45));
        assert_eq!(hid_usage(KeyCode::Numpad9), Some(0x61));
        assert_eq!(hid_usage(KeyCode::SuperLeft), Some(0xE3));
        assert_eq!(hid_usage(KeyCode::BrowserBack), None);
    }

    /// The full path for a few keys: winit key → HID usage → macOS virtual keycode.
    #[test]
    fn end_to_end_keycodes() {
        let vk = |c| hid_to_mac_vk(hid_usage(c).unwrap()).unwrap();
        assert_eq!(vk(KeyCode::KeyA), 0x00);
        assert_eq!(vk(KeyCode::KeyC), 0x08);
        assert_eq!(vk(KeyCode::KeyV), 0x09);
        assert_eq!(vk(KeyCode::Space), 0x31);
        assert_eq!(vk(KeyCode::Enter), 0x24);
        assert_eq!(vk(KeyCode::SuperLeft), 0x37);
        assert_eq!(vk(KeyCode::ArrowLeft), 0x7B);
        assert_eq!(vk(KeyCode::Escape), 0x35);
    }
}
