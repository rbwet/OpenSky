//! Physical key identifiers.
//!
//! Keys travel as USB HID usages (keyboard/keypad page 0x07), the one numbering
//! every platform can map to and from. This module holds the usage constants the
//! client needs and the HID → macOS virtual-keycode table the host needs.

/// USB HID keyboard-page usages.
pub mod usage {
    pub const A: u16 = 0x04;
    pub const Z: u16 = 0x1D;
    pub const DIGIT1: u16 = 0x1E;
    pub const DIGIT0: u16 = 0x27;
    pub const ENTER: u16 = 0x28;
    pub const ESCAPE: u16 = 0x29;
    pub const BACKSPACE: u16 = 0x2A;
    pub const TAB: u16 = 0x2B;
    pub const SPACE: u16 = 0x2C;
    pub const MINUS: u16 = 0x2D;
    pub const EQUAL: u16 = 0x2E;
    pub const BRACKET_LEFT: u16 = 0x2F;
    pub const BRACKET_RIGHT: u16 = 0x30;
    pub const BACKSLASH: u16 = 0x31;
    pub const SEMICOLON: u16 = 0x33;
    pub const QUOTE: u16 = 0x34;
    pub const BACKQUOTE: u16 = 0x35;
    pub const COMMA: u16 = 0x36;
    pub const PERIOD: u16 = 0x37;
    pub const SLASH: u16 = 0x38;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const F1: u16 = 0x3A;
    pub const F12: u16 = 0x45;
    pub const PRINT_SCREEN: u16 = 0x46;
    pub const SCROLL_LOCK: u16 = 0x47;
    pub const PAUSE: u16 = 0x48;
    pub const INSERT: u16 = 0x49;
    pub const HOME: u16 = 0x4A;
    pub const PAGE_UP: u16 = 0x4B;
    pub const DELETE: u16 = 0x4C;
    pub const END: u16 = 0x4D;
    pub const PAGE_DOWN: u16 = 0x4E;
    pub const ARROW_RIGHT: u16 = 0x4F;
    pub const ARROW_LEFT: u16 = 0x50;
    pub const ARROW_DOWN: u16 = 0x51;
    pub const ARROW_UP: u16 = 0x52;
    pub const NUM_LOCK: u16 = 0x53;
    pub const NUMPAD_DIVIDE: u16 = 0x54;
    pub const NUMPAD_MULTIPLY: u16 = 0x55;
    pub const NUMPAD_SUBTRACT: u16 = 0x56;
    pub const NUMPAD_ADD: u16 = 0x57;
    pub const NUMPAD_ENTER: u16 = 0x58;
    pub const NUMPAD1: u16 = 0x59;
    pub const NUMPAD9: u16 = 0x61;
    pub const NUMPAD0: u16 = 0x62;
    pub const NUMPAD_DECIMAL: u16 = 0x63;
    pub const INTL_BACKSLASH: u16 = 0x64;
    pub const CONTEXT_MENU: u16 = 0x65;
    pub const NUMPAD_EQUAL: u16 = 0x67;
    pub const F13: u16 = 0x68;
    pub const F20: u16 = 0x6F;
    pub const MUTE: u16 = 0x7F;
    pub const VOLUME_UP: u16 = 0x80;
    pub const VOLUME_DOWN: u16 = 0x81;
    pub const NUMPAD_COMMA: u16 = 0x85;
    pub const INTL_RO: u16 = 0x87;
    pub const INTL_YEN: u16 = 0x89;
    pub const LANG1: u16 = 0x90;
    pub const LANG2: u16 = 0x91;
    pub const CONTROL_LEFT: u16 = 0xE0;
    pub const SHIFT_LEFT: u16 = 0xE1;
    pub const ALT_LEFT: u16 = 0xE2;
    pub const META_LEFT: u16 = 0xE3;
    pub const CONTROL_RIGHT: u16 = 0xE4;
    pub const SHIFT_RIGHT: u16 = 0xE5;
    pub const ALT_RIGHT: u16 = 0xE6;
    pub const META_RIGHT: u16 = 0xE7;
    /// Not a real HID keyboard usage: Apple's Fn/Globe key, carried in a spare slot.
    pub const FN: u16 = 0xF0;
}

/// Modifier a key contributes while held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Shift,
    Control,
    Alt,
    Meta,
    Fn,
}

pub fn modifier_of(usage: u16) -> Option<Modifier> {
    use usage::*;
    Some(match usage {
        SHIFT_LEFT | SHIFT_RIGHT => Modifier::Shift,
        CONTROL_LEFT | CONTROL_RIGHT => Modifier::Control,
        ALT_LEFT | ALT_RIGHT => Modifier::Alt,
        META_LEFT | META_RIGHT => Modifier::Meta,
        FN => Modifier::Fn,
        _ => return None,
    })
}

// HID letters A..Z -> macOS kVK_ANSI_*
const LETTERS: [u16; 26] = [
    0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, // A-M
    0x2D, 0x1F, 0x23, 0x0C, 0x0F, 0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06, // N-Z
];
// HID 1..9,0 -> macOS kVK_ANSI_1..0
const DIGITS: [u16; 10] = [0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19, 0x1D];
// HID F1..F12
const FKEYS: [u16; 12] = [0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F];
// HID F13..F20
const FKEYS_HI: [u16; 8] = [0x69, 0x6B, 0x71, 0x6A, 0x40, 0x4F, 0x50, 0x5A];
// HID keypad 1..9
const NUMPAD: [u16; 9] = [0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5B, 0x5C];

/// Maps a HID usage to a macOS virtual keycode (`kVK_*` from Carbon's Events.h).
pub fn hid_to_mac_vk(u: u16) -> Option<u16> {
    use usage::*;
    Some(match u {
        A..=Z => LETTERS[(u - A) as usize],
        DIGIT1..=DIGIT0 => DIGITS[(u - DIGIT1) as usize],
        F1..=F12 => FKEYS[(u - F1) as usize],
        F13..=F20 => FKEYS_HI[(u - F13) as usize],
        NUMPAD1..=NUMPAD9 => NUMPAD[(u - NUMPAD1) as usize],
        ENTER => 0x24,
        ESCAPE => 0x35,
        BACKSPACE => 0x33,
        TAB => 0x30,
        SPACE => 0x31,
        MINUS => 0x1B,
        EQUAL => 0x18,
        BRACKET_LEFT => 0x21,
        BRACKET_RIGHT => 0x1E,
        BACKSLASH => 0x2A,
        SEMICOLON => 0x29,
        QUOTE => 0x27,
        BACKQUOTE => 0x32,
        COMMA => 0x2B,
        PERIOD => 0x2F,
        SLASH => 0x2C,
        CAPS_LOCK => 0x39,
        PRINT_SCREEN => 0x69, // F13
        SCROLL_LOCK => 0x6B,  // F14
        PAUSE => 0x71,        // F15
        INSERT => 0x72,       // Help
        HOME => 0x73,
        PAGE_UP => 0x74,
        DELETE => 0x75,
        END => 0x77,
        PAGE_DOWN => 0x79,
        ARROW_RIGHT => 0x7C,
        ARROW_LEFT => 0x7B,
        ARROW_DOWN => 0x7D,
        ARROW_UP => 0x7E,
        NUM_LOCK => 0x47, // Clear
        NUMPAD_DIVIDE => 0x4B,
        NUMPAD_MULTIPLY => 0x43,
        NUMPAD_SUBTRACT => 0x4E,
        NUMPAD_ADD => 0x45,
        NUMPAD_ENTER => 0x4C,
        NUMPAD0 => 0x52,
        NUMPAD_DECIMAL => 0x41,
        NUMPAD_EQUAL => 0x51,
        NUMPAD_COMMA => 0x5F,
        INTL_BACKSLASH => 0x0A, // ISO section key
        CONTEXT_MENU => 0x6E,
        MUTE => 0x4A,
        VOLUME_UP => 0x48,
        VOLUME_DOWN => 0x49,
        INTL_RO => 0x5E,
        INTL_YEN => 0x5D,
        LANG1 => 0x68, // Kana
        LANG2 => 0x66, // Eisu
        CONTROL_LEFT => 0x3B,
        SHIFT_LEFT => 0x38,
        ALT_LEFT => 0x3A,
        META_LEFT => 0x37,
        CONTROL_RIGHT => 0x3E,
        SHIFT_RIGHT => 0x3C,
        ALT_RIGHT => 0x3D,
        META_RIGHT => 0x36,
        FN => 0x3F,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_checks() {
        assert_eq!(hid_to_mac_vk(usage::A), Some(0x00));
        assert_eq!(hid_to_mac_vk(0x16), Some(0x01)); // S
        assert_eq!(hid_to_mac_vk(usage::Z), Some(0x06));
        assert_eq!(hid_to_mac_vk(0x22), Some(0x17)); // digit 5
        assert_eq!(hid_to_mac_vk(0x23), Some(0x16)); // digit 6
        assert_eq!(hid_to_mac_vk(usage::DIGIT0), Some(0x1D));
        assert_eq!(hid_to_mac_vk(usage::F1), Some(0x7A));
        assert_eq!(hid_to_mac_vk(usage::F12), Some(0x6F));
        assert_eq!(hid_to_mac_vk(usage::META_LEFT), Some(0x37));
        assert_eq!(hid_to_mac_vk(usage::ARROW_UP), Some(0x7E));
        assert_eq!(hid_to_mac_vk(0x00), None);
        assert_eq!(hid_to_mac_vk(0xFFFF), None);
    }

    #[test]
    fn mapping_is_injective() {
        // Distinct physical keys must not collapse onto one virtual key, apart
        // from the PC keys that deliberately alias F13-F15.
        let mut seen = std::collections::HashMap::new();
        for u in 0u16..=0xFF {
            if matches!(u, usage::PRINT_SCREEN | usage::SCROLL_LOCK | usage::PAUSE) {
                continue;
            }
            if let Some(vk) = hid_to_mac_vk(u) {
                if let Some(prev) = seen.insert(vk, u) {
                    panic!("usages {prev:#x} and {u:#x} both map to vk {vk:#x}");
                }
            }
        }
        assert!(seen.len() > 100);
    }

    #[test]
    fn modifiers() {
        assert_eq!(modifier_of(usage::SHIFT_RIGHT), Some(Modifier::Shift));
        assert_eq!(modifier_of(usage::META_LEFT), Some(Modifier::Meta));
        assert_eq!(modifier_of(usage::A), None);
    }
}
