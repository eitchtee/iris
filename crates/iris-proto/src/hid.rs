//! USB HID keyboard usages (page 0x07) and native scancode conversion.

use serde::{Deserialize, Serialize};

/// Usage ID on the HID Keyboard/Keypad page: a physical key, whatever the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HidUsage(pub u16);

struct Key {
    usage: HidUsage,
    win: (u16, bool),
    macos: Option<u16>,
}

macro_rules! keys {
    ($($name:ident: $usage:literal, $win:expr, $macos:expr;)*) => {
        impl HidUsage {
            $(pub const $name: Self = Self($usage);)*
        }

        const KEYS: &[Key] = &[
            $(Key { usage: HidUsage::$name, win: $win, macos: $macos },)*
        ];
    };
}

// Name: HID usage, (Windows set 1 scancode, extended), macOS virtual keycode.
//
// NUM_LOCK and PAUSE follow what Windows reports in key messages and hooks.
// `SendInput` reads scancode 0x45 differently, so inject those two by virtual key.
keys! {
    A: 0x04, (0x1E, false), Some(0x00);
    B: 0x05, (0x30, false), Some(0x0B);
    C: 0x06, (0x2E, false), Some(0x08);
    D: 0x07, (0x20, false), Some(0x02);
    E: 0x08, (0x12, false), Some(0x0E);
    F: 0x09, (0x21, false), Some(0x03);
    G: 0x0A, (0x22, false), Some(0x05);
    H: 0x0B, (0x23, false), Some(0x04);
    I: 0x0C, (0x17, false), Some(0x22);
    J: 0x0D, (0x24, false), Some(0x26);
    K: 0x0E, (0x25, false), Some(0x28);
    L: 0x0F, (0x26, false), Some(0x25);
    M: 0x10, (0x32, false), Some(0x2E);
    N: 0x11, (0x31, false), Some(0x2D);
    O: 0x12, (0x18, false), Some(0x1F);
    P: 0x13, (0x19, false), Some(0x23);
    Q: 0x14, (0x10, false), Some(0x0C);
    R: 0x15, (0x13, false), Some(0x0F);
    S: 0x16, (0x1F, false), Some(0x01);
    T: 0x17, (0x14, false), Some(0x11);
    U: 0x18, (0x16, false), Some(0x20);
    V: 0x19, (0x2F, false), Some(0x09);
    W: 0x1A, (0x11, false), Some(0x0D);
    X: 0x1B, (0x2D, false), Some(0x07);
    Y: 0x1C, (0x15, false), Some(0x10);
    Z: 0x1D, (0x2C, false), Some(0x06);
    DIGIT_1: 0x1E, (0x02, false), Some(0x12);
    DIGIT_2: 0x1F, (0x03, false), Some(0x13);
    DIGIT_3: 0x20, (0x04, false), Some(0x14);
    DIGIT_4: 0x21, (0x05, false), Some(0x15);
    DIGIT_5: 0x22, (0x06, false), Some(0x17);
    DIGIT_6: 0x23, (0x07, false), Some(0x16);
    DIGIT_7: 0x24, (0x08, false), Some(0x1A);
    DIGIT_8: 0x25, (0x09, false), Some(0x1C);
    DIGIT_9: 0x26, (0x0A, false), Some(0x19);
    DIGIT_0: 0x27, (0x0B, false), Some(0x1D);
    ENTER: 0x28, (0x1C, false), Some(0x24);
    ESCAPE: 0x29, (0x01, false), Some(0x35);
    BACKSPACE: 0x2A, (0x0E, false), Some(0x33);
    TAB: 0x2B, (0x0F, false), Some(0x30);
    SPACE: 0x2C, (0x39, false), Some(0x31);
    MINUS: 0x2D, (0x0C, false), Some(0x1B);
    EQUAL: 0x2E, (0x0D, false), Some(0x18);
    LEFT_BRACKET: 0x2F, (0x1A, false), Some(0x21);
    RIGHT_BRACKET: 0x30, (0x1B, false), Some(0x1E);
    BACKSLASH: 0x31, (0x2B, false), Some(0x2A);
    SEMICOLON: 0x33, (0x27, false), Some(0x29);
    QUOTE: 0x34, (0x28, false), Some(0x27);
    GRAVE: 0x35, (0x29, false), Some(0x32);
    COMMA: 0x36, (0x33, false), Some(0x2B);
    PERIOD: 0x37, (0x34, false), Some(0x2F);
    SLASH: 0x38, (0x35, false), Some(0x2C);
    CAPS_LOCK: 0x39, (0x3A, false), Some(0x39);
    F1: 0x3A, (0x3B, false), Some(0x7A);
    F2: 0x3B, (0x3C, false), Some(0x78);
    F3: 0x3C, (0x3D, false), Some(0x63);
    F4: 0x3D, (0x3E, false), Some(0x76);
    F5: 0x3E, (0x3F, false), Some(0x60);
    F6: 0x3F, (0x40, false), Some(0x61);
    F7: 0x40, (0x41, false), Some(0x62);
    F8: 0x41, (0x42, false), Some(0x64);
    F9: 0x42, (0x43, false), Some(0x65);
    F10: 0x43, (0x44, false), Some(0x6D);
    F11: 0x44, (0x57, false), Some(0x67);
    F12: 0x45, (0x58, false), Some(0x6F);
    PRINT_SCREEN: 0x46, (0x37, true), None;
    SCROLL_LOCK: 0x47, (0x46, false), None;
    PAUSE: 0x48, (0x45, false), None;
    INSERT: 0x49, (0x52, true), Some(0x72);
    HOME: 0x4A, (0x47, true), Some(0x73);
    PAGE_UP: 0x4B, (0x49, true), Some(0x74);
    DELETE: 0x4C, (0x53, true), Some(0x75);
    END: 0x4D, (0x4F, true), Some(0x77);
    PAGE_DOWN: 0x4E, (0x51, true), Some(0x79);
    ARROW_RIGHT: 0x4F, (0x4D, true), Some(0x7C);
    ARROW_LEFT: 0x50, (0x4B, true), Some(0x7B);
    ARROW_DOWN: 0x51, (0x50, true), Some(0x7D);
    ARROW_UP: 0x52, (0x48, true), Some(0x7E);
    NUM_LOCK: 0x53, (0x45, true), Some(0x47);
    NUMPAD_DIVIDE: 0x54, (0x35, true), Some(0x4B);
    NUMPAD_MULTIPLY: 0x55, (0x37, false), Some(0x43);
    NUMPAD_SUBTRACT: 0x56, (0x4A, false), Some(0x4E);
    NUMPAD_ADD: 0x57, (0x4E, false), Some(0x45);
    NUMPAD_ENTER: 0x58, (0x1C, true), Some(0x4C);
    NUMPAD_1: 0x59, (0x4F, false), Some(0x53);
    NUMPAD_2: 0x5A, (0x50, false), Some(0x54);
    NUMPAD_3: 0x5B, (0x51, false), Some(0x55);
    NUMPAD_4: 0x5C, (0x4B, false), Some(0x56);
    NUMPAD_5: 0x5D, (0x4C, false), Some(0x57);
    NUMPAD_6: 0x5E, (0x4D, false), Some(0x58);
    NUMPAD_7: 0x5F, (0x47, false), Some(0x59);
    NUMPAD_8: 0x60, (0x48, false), Some(0x5B);
    NUMPAD_9: 0x61, (0x49, false), Some(0x5C);
    NUMPAD_0: 0x62, (0x52, false), Some(0x52);
    NUMPAD_DECIMAL: 0x63, (0x53, false), Some(0x41);
    NON_US_BACKSLASH: 0x64, (0x56, false), Some(0x0A);
    MENU: 0x65, (0x5D, true), Some(0x6E);
    NUMPAD_EQUAL: 0x67, (0x59, false), Some(0x51);
    F13: 0x68, (0x64, false), Some(0x69);
    F14: 0x69, (0x65, false), Some(0x6B);
    F15: 0x6A, (0x66, false), Some(0x71);
    F16: 0x6B, (0x67, false), Some(0x6A);
    F17: 0x6C, (0x68, false), Some(0x40);
    F18: 0x6D, (0x69, false), Some(0x4F);
    F19: 0x6E, (0x6A, false), Some(0x50);
    F20: 0x6F, (0x6B, false), Some(0x5A);
    F21: 0x70, (0x6C, false), None;
    F22: 0x71, (0x6D, false), None;
    F23: 0x72, (0x6E, false), None;
    F24: 0x73, (0x76, false), None;
    KP_COMMA: 0x85, (0x7E, false), Some(0x5F);
    INTERNATIONAL_1: 0x87, (0x73, false), Some(0x5E);
    INTERNATIONAL_3: 0x89, (0x7D, false), Some(0x5D);
    LEFT_CTRL: 0xE0, (0x1D, false), Some(0x3B);
    LEFT_SHIFT: 0xE1, (0x2A, false), Some(0x38);
    LEFT_ALT: 0xE2, (0x38, false), Some(0x3A);
    LEFT_META: 0xE3, (0x5B, true), Some(0x37);
    RIGHT_CTRL: 0xE4, (0x1D, true), Some(0x3E);
    RIGHT_SHIFT: 0xE5, (0x36, false), Some(0x3C);
    RIGHT_ALT: 0xE6, (0x38, true), Some(0x3D);
    RIGHT_META: 0xE7, (0x5C, true), Some(0x36);
}

pub fn win_scancode_to_hid(scancode: u16, extended: bool) -> Option<HidUsage> {
    let win = match (scancode, extended) {
        // Low-level keyboard hooks flag right Shift as extended.
        (0x36, true) => (0x36, false),
        // Alt+PrintScreen arrives as SysRq.
        (0x54, false) => (0x37, true),
        other => other,
    };
    KEYS.iter().find(|k| k.win == win).map(|k| k.usage)
}

/// Returns `(scancode, extended)`.
pub fn hid_to_win_scancode(usage: HidUsage) -> Option<(u16, bool)> {
    KEYS.iter().find(|k| k.usage == usage).map(|k| k.win)
}

pub fn macos_keycode_to_hid(keycode: u16) -> Option<HidUsage> {
    KEYS.iter()
        .find(|k| k.macos == Some(keycode))
        .map(|k| k.usage)
}

pub fn hid_to_macos_keycode(usage: HidUsage) -> Option<u16> {
    KEYS.iter().find(|k| k.usage == usage)?.macos
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails if any two rows share a usage, scancode or keycode.
    #[test]
    fn every_key_round_trips() {
        for key in KEYS {
            let (scancode, extended) = hid_to_win_scancode(key.usage).unwrap();
            assert_eq!(win_scancode_to_hid(scancode, extended), Some(key.usage));
            if let Some(keycode) = key.macos {
                assert_eq!(hid_to_macos_keycode(key.usage), Some(keycode));
                assert_eq!(macos_keycode_to_hid(keycode), Some(key.usage));
            }
        }
    }

    #[test]
    fn extended_flag_separates_keys_sharing_a_scancode() {
        for (scancode, plain, extended) in [
            (0x1C, HidUsage::ENTER, HidUsage::NUMPAD_ENTER),
            (0x1D, HidUsage::LEFT_CTRL, HidUsage::RIGHT_CTRL),
            (0x48, HidUsage::NUMPAD_8, HidUsage::ARROW_UP),
            (0x45, HidUsage::PAUSE, HidUsage::NUM_LOCK),
        ] {
            assert_eq!(win_scancode_to_hid(scancode, false), Some(plain));
            assert_eq!(win_scancode_to_hid(scancode, true), Some(extended));
        }
    }

    #[test]
    fn iso_abnt2_and_jis_keys_round_trip() {
        for (usage, scancode, keycode) in [
            (0x64, 0x56, 0x0A), // ISO key next to left Shift
            (0x85, 0x7E, 0x5F), // ABNT2 numpad `.`
            (0x87, 0x73, 0x5E), // ABNT2 `/` `?`, JIS Ro
            (0x89, 0x7D, 0x5D), // JIS Yen
        ] {
            let usage = HidUsage(usage);
            assert_eq!(win_scancode_to_hid(scancode, false), Some(usage));
            assert_eq!(hid_to_win_scancode(usage), Some((scancode, false)));
            assert_eq!(macos_keycode_to_hid(keycode), Some(usage));
            assert_eq!(hid_to_macos_keycode(usage), Some(keycode));
        }
    }

    #[test]
    fn windows_aliases_resolve() {
        assert_eq!(win_scancode_to_hid(0x36, true), Some(HidUsage::RIGHT_SHIFT));
        assert_eq!(
            win_scancode_to_hid(0x54, false),
            Some(HidUsage::PRINT_SCREEN)
        );
    }

    #[test]
    fn unmapped_codes_are_none() {
        assert_eq!(win_scancode_to_hid(0xFF, false), None);
        assert_eq!(macos_keycode_to_hid(0xFF), None);
        assert_eq!(hid_to_win_scancode(HidUsage(0)), None);
        assert_eq!(hid_to_macos_keycode(HidUsage::F24), None);
    }
}
