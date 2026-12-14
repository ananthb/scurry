//! Linux evdev keycodes and pointer buttons to USB HID usage codes.
//!
//! Both evdev keycodes and USB HID usages are positional (naming physical keys
//! rather than layout-dependent keysyms), so this is a fixed table. Compiled on
//! all platforms so unit tests run on every CI target.

use scurry_proto::{button, modifier, KeyState};

/// Linux evdev keycode for Escape (`KEY_ESC`).
pub const KEY_ESC: u32 = 1;

/// HID usage code (Usage Page `0x07`) for a Linux evdev keycode, or `None` for
/// modifiers and unmapped keys.
pub fn evdev_to_hid(code: u32) -> Option<u8> {
    Some(match code {
        // Row 1: Escape, digits, punctuation, Backspace.
        1 => 0x29,  // KEY_ESC
        2 => 0x1E,  // KEY_1
        3 => 0x1F,  // KEY_2
        4 => 0x20,  // KEY_3
        5 => 0x21,  // KEY_4
        6 => 0x22,  // KEY_5
        7 => 0x23,  // KEY_6
        8 => 0x24,  // KEY_7
        9 => 0x25,  // KEY_8
        10 => 0x26, // KEY_9
        11 => 0x27, // KEY_0
        12 => 0x2D, // KEY_MINUS
        13 => 0x2E, // KEY_EQUAL
        14 => 0x2A, // KEY_BACKSPACE

        // Row 2: Tab, QWERTY..., brackets, Enter.
        15 => 0x2B, // KEY_TAB
        16 => 0x14, // KEY_Q
        17 => 0x1A, // KEY_W
        18 => 0x08, // KEY_E
        19 => 0x15, // KEY_R
        20 => 0x17, // KEY_T
        21 => 0x1C, // KEY_Y
        22 => 0x18, // KEY_U
        23 => 0x0C, // KEY_I
        24 => 0x12, // KEY_O
        25 => 0x13, // KEY_P
        26 => 0x2F, // KEY_LEFTBRACE
        27 => 0x30, // KEY_RIGHTBRACE
        28 => 0x28, // KEY_ENTER

        // Row 3: ASDF..., punctuation, grave, backslash.
        30 => 0x04, // KEY_A
        31 => 0x16, // KEY_S
        32 => 0x07, // KEY_D
        33 => 0x09, // KEY_F
        34 => 0x0A, // KEY_G
        35 => 0x0B, // KEY_H
        36 => 0x0D, // KEY_J
        37 => 0x0E, // KEY_K
        38 => 0x0F, // KEY_L
        39 => 0x33, // KEY_SEMICOLON
        40 => 0x34, // KEY_APOSTROPHE
        41 => 0x35, // KEY_GRAVE
        43 => 0x31, // KEY_BACKSLASH

        // Row 4: ZXCV..., comma, period, slash.
        44 => 0x1D, // KEY_Z
        45 => 0x1B, // KEY_X
        46 => 0x06, // KEY_C
        47 => 0x19, // KEY_V
        48 => 0x05, // KEY_B
        49 => 0x11, // KEY_N
        50 => 0x10, // KEY_M
        51 => 0x36, // KEY_COMMA
        52 => 0x37, // KEY_DOT
        53 => 0x38, // KEY_SLASH

        // Space, Caps Lock, Scroll Lock, PrintScreen, Pause, Application.
        57 => 0x2C,  // KEY_SPACE
        58 => 0x39,  // KEY_CAPSLOCK
        70 => 0x47,  // KEY_SCROLLLOCK
        99 => 0x46,  // KEY_SYSRQ (PrintScreen)
        119 => 0x48, // KEY_PAUSE
        127 => 0x65, // KEY_COMPOSE (Application / Menu)

        // Function keys F1..F12.
        59 => 0x3A, // KEY_F1
        60 => 0x3B, // KEY_F2
        61 => 0x3C, // KEY_F3
        62 => 0x3D, // KEY_F4
        63 => 0x3E, // KEY_F5
        64 => 0x3F, // KEY_F6
        65 => 0x40, // KEY_F7
        66 => 0x41, // KEY_F8
        67 => 0x42, // KEY_F9
        68 => 0x43, // KEY_F10
        87 => 0x44, // KEY_F11
        88 => 0x45, // KEY_F12

        // Extended function keys F13..F24.
        183 => 0x68, // KEY_F13
        184 => 0x69, // KEY_F14
        185 => 0x6A, // KEY_F15
        186 => 0x6B, // KEY_F16
        187 => 0x6C, // KEY_F17
        188 => 0x6D, // KEY_F18
        189 => 0x6E, // KEY_F19
        190 => 0x6F, // KEY_F20
        191 => 0x70, // KEY_F21
        192 => 0x71, // KEY_F22
        193 => 0x72, // KEY_F23
        194 => 0x73, // KEY_F24

        // Navigation and arrow keys.
        102 => 0x4A, // KEY_HOME
        103 => 0x52, // KEY_UP
        104 => 0x4B, // KEY_PAGEUP
        105 => 0x50, // KEY_LEFT
        106 => 0x4F, // KEY_RIGHT
        107 => 0x4D, // KEY_END
        108 => 0x51, // KEY_DOWN
        109 => 0x4E, // KEY_PAGEDOWN
        110 => 0x49, // KEY_INSERT
        111 => 0x4C, // KEY_DELETE

        // Keypad.
        69 => 0x53,  // KEY_NUMLOCK
        98 => 0x54,  // KEY_KPSLASH
        55 => 0x55,  // KEY_KPASTERISK
        74 => 0x56,  // KEY_KPMINUS
        78 => 0x57,  // KEY_KPPLUS
        96 => 0x58,  // KEY_KPENTER
        79 => 0x59,  // KEY_KP1
        80 => 0x5A,  // KEY_KP2
        81 => 0x5B,  // KEY_KP3
        75 => 0x5C,  // KEY_KP4
        76 => 0x5D,  // KEY_KP5
        77 => 0x5E,  // KEY_KP6
        71 => 0x5F,  // KEY_KP7
        72 => 0x60,  // KEY_KP8
        73 => 0x61,  // KEY_KP9
        82 => 0x62,  // KEY_KP0
        83 => 0x63,  // KEY_KPDOT
        117 => 0x67, // KEY_KPEQUAL
        121 => 0x85, // KEY_KPCOMMA

        // ISO extra key (Non-US \ and |).
        86 => 0x64, // KEY_102ND

        // JIS / international keys.
        85 => 0x94,  // KEY_ZENKAKUHANKAKU (LANG5)
        89 => 0x87,  // KEY_RO (International1 / JIS Underscore)
        90 => 0x92,  // KEY_KATAKANA (LANG3)
        91 => 0x93,  // KEY_HIRAGANA (LANG4)
        92 => 0x8A,  // KEY_HENKAN (International4)
        93 => 0x88,  // KEY_KATAKANAHIRAGANA (International2)
        94 => 0x8B,  // KEY_MUHENKAN (International5)
        95 => 0x8C,  // KEY_KPJPCOMMA (International6)
        122 => 0x90, // KEY_HANGEUL / Kana (LANG1)
        123 => 0x91, // KEY_HANJA / Eisu (LANG2)
        124 => 0x89, // KEY_YEN (International3)

        // Modifiers travel in the modifier byte, never as keycodes.
        29 | 42 | 54 | 56 | 97 | 100 | 125 | 126 => return None,

        _ => return None,
    })
}

/// HID modifier bit for a Linux evdev modifier keycode, or `None` for non-modifiers.
pub fn evdev_modifier_bit(code: u32) -> Option<u8> {
    Some(match code {
        29 => modifier::LCTRL,  // KEY_LEFTCTRL
        42 => modifier::LSHIFT, // KEY_LEFTSHIFT
        54 => modifier::RSHIFT, // KEY_RIGHTSHIFT
        56 => modifier::LALT,   // KEY_LEFTALT
        97 => modifier::RCTRL,  // KEY_RIGHTCTRL
        100 => modifier::RALT,  // KEY_RIGHTALT
        125 => modifier::LGUI,  // KEY_LEFTMETA
        126 => modifier::RGUI,  // KEY_RIGHTMETA
        _ => return None,
    })
}

/// `scurry_proto::button::*` bit for a Linux evdev pointer button code.
pub fn evdev_button_bit(code: u32) -> Option<u8> {
    Some(match code {
        0x110 => button::LEFT,    // BTN_LEFT
        0x111 => button::RIGHT,   // BTN_RIGHT
        0x112 => button::MIDDLE,  // BTN_MIDDLE
        0x113 => button::BACK,    // BTN_SIDE
        0x114 => button::FORWARD, // BTN_EXTRA
        _ => return None,
    })
}

/// `scurry_proto::button::*` bit for an X11 mouse button number (`1..=9`).
///
/// Buttons 4–7 are scroll wheel directions in X11 and return `None`.
pub fn x11_button_bit(detail: u32) -> Option<u8> {
    Some(match detail {
        1 => button::LEFT,
        2 => button::MIDDLE,
        3 => button::RIGHT,
        8 => button::BACK,
        9 => button::FORWARD,
        _ => return None,
    })
}

/// Pure state tracker for held keyboard modifiers, 6-KRO HID usages, and mouse
/// buttons. Shared by both X11 and Wayland Linux capture backends.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeyTracker {
    modifiers: u8,
    keys: [u8; 6],
    buttons: u8,
}

impl KeyTracker {
    pub const fn new() -> Self {
        Self {
            modifiers: 0,
            keys: [0u8; 6],
            buttons: 0,
        }
    }

    /// Apply a Linux evdev key press or release.
    ///
    /// Returns `true` when the resulting HID keyboard report changed (suppressing
    /// autorepeat and unknown keys).
    pub fn on_evdev_key(&mut self, code: u32, pressed: bool) -> bool {
        if let Some(bit) = evdev_modifier_bit(code) {
            let prev = self.modifiers;
            if pressed {
                self.modifiers |= bit;
            } else {
                self.modifiers &= !bit;
            }
            return self.modifiers != prev;
        }
        let Some(usage) = evdev_to_hid(code) else {
            return false;
        };
        if pressed {
            if self.keys.contains(&usage) {
                return false;
            }
            if let Some(slot) = self.keys.iter_mut().find(|k| **k == 0) {
                *slot = usage;
                true
            } else {
                // Boot-protocol 6-KRO limit reached; drop rather than evict.
                false
            }
        } else if let Some(slot) = self.keys.iter_mut().find(|k| **k == usage) {
            *slot = 0;
            true
        } else {
            false
        }
    }

    /// Apply a mouse button bitmask update (`scurry_proto::button::*`).
    ///
    /// Returns `true` if the button bitmask changed.
    pub fn on_button(&mut self, bit: u8, pressed: bool) -> bool {
        let prev = self.buttons;
        if pressed {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.buttons != prev
    }

    /// Current HID keyboard state.
    pub fn key_state(&self) -> KeyState {
        KeyState {
            modifiers: self.modifiers,
            keys: self.keys,
        }
    }

    /// Current mouse button bitmask.
    pub fn buttons(&self) -> u8 {
        self.buttons
    }

    /// True when the emergency return-home chord (`Ctrl + Alt + Super + Escape`,
    /// either left or right side for each modifier) is held.
    pub fn is_return_home(&self) -> bool {
        let has_ctrl = self.modifiers & (modifier::LCTRL | modifier::RCTRL) != 0;
        let has_alt = self.modifiers & (modifier::LALT | modifier::RALT) != 0;
        let has_gui = self.modifiers & (modifier::LGUI | modifier::RGUI) != 0;
        let has_esc = self.keys.contains(&0x29);
        has_ctrl && has_alt && has_gui && has_esc
    }

    /// Reset all held modifiers, keys, and mouse buttons.
    pub fn clear(&mut self) {
        self.modifiers = 0;
        self.keys = [0u8; 6];
        self.buttons = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn letters_and_digits_map_to_hid_usages() {
        assert_eq!(evdev_to_hid(30), Some(0x04), "A");
        assert_eq!(evdev_to_hid(44), Some(0x1D), "Z");
        assert_eq!(evdev_to_hid(2), Some(0x1E), "1");
        assert_eq!(evdev_to_hid(11), Some(0x27), "0");
        assert_eq!(evdev_to_hid(1), Some(0x29), "ESC");
        assert_eq!(evdev_to_hid(28), Some(0x28), "ENTER");
        assert_eq!(evdev_to_hid(57), Some(0x2C), "SPACE");
    }

    #[test]
    fn modifiers_are_mapped_separately_and_excluded_from_keycodes() {
        let mods = [
            (29, modifier::LCTRL),
            (42, modifier::LSHIFT),
            (54, modifier::RSHIFT),
            (56, modifier::LALT),
            (97, modifier::RCTRL),
            (100, modifier::RALT),
            (125, modifier::LGUI),
            (126, modifier::RGUI),
        ];
        for (code, bit) in mods {
            assert_eq!(evdev_modifier_bit(code), Some(bit));
            assert_eq!(evdev_to_hid(code), None);
        }
        assert_eq!(evdev_modifier_bit(30), None);
    }

    #[test]
    fn function_nav_keypad_iso_and_jis_keys_map_correctly() {
        assert_eq!(evdev_to_hid(59), Some(0x3A), "F1");
        assert_eq!(evdev_to_hid(88), Some(0x45), "F12");
        assert_eq!(evdev_to_hid(183), Some(0x68), "F13");
        assert_eq!(evdev_to_hid(194), Some(0x73), "F24");

        assert_eq!(evdev_to_hid(102), Some(0x4A), "Home");
        assert_eq!(evdev_to_hid(103), Some(0x52), "Up");
        assert_eq!(evdev_to_hid(105), Some(0x50), "Left");
        assert_eq!(evdev_to_hid(106), Some(0x4F), "Right");
        assert_eq!(evdev_to_hid(108), Some(0x51), "Down");
        assert_eq!(evdev_to_hid(110), Some(0x49), "Insert");
        assert_eq!(evdev_to_hid(111), Some(0x4C), "Delete");

        assert_eq!(evdev_to_hid(69), Some(0x53), "NumLock");
        assert_eq!(evdev_to_hid(96), Some(0x58), "KP Enter");
        assert_eq!(evdev_to_hid(79), Some(0x59), "KP 1");
        assert_eq!(evdev_to_hid(82), Some(0x62), "KP 0");
        assert_eq!(evdev_to_hid(117), Some(0x67), "KP =");
        assert_eq!(evdev_to_hid(121), Some(0x85), "KP ,");

        assert_eq!(evdev_to_hid(86), Some(0x64), "ISO 102ND");
        assert_eq!(evdev_to_hid(89), Some(0x87), "JIS RO");
        assert_eq!(evdev_to_hid(124), Some(0x89), "JIS Yen");
        assert_eq!(evdev_to_hid(122), Some(0x90), "LANG1");
        assert_eq!(evdev_to_hid(123), Some(0x91), "LANG2");
    }

    #[test]
    fn evdev_table_has_no_duplicate_hid_usages() {
        let mut seen = HashMap::new();
        for code in 0..256u32 {
            if let Some(usage) = evdev_to_hid(code) {
                if let Some(prev) = seen.insert(usage, code) {
                    panic!("usage {usage:#04x} claimed by both evdev {prev} and {code}");
                }
            }
        }
    }

    #[test]
    fn pointer_buttons_map_for_evdev_and_x11() {
        assert_eq!(evdev_button_bit(0x110), Some(button::LEFT));
        assert_eq!(evdev_button_bit(0x111), Some(button::RIGHT));
        assert_eq!(evdev_button_bit(0x112), Some(button::MIDDLE));
        assert_eq!(evdev_button_bit(0x113), Some(button::BACK));
        assert_eq!(evdev_button_bit(0x114), Some(button::FORWARD));
        assert_eq!(evdev_button_bit(0x115), None);

        assert_eq!(x11_button_bit(1), Some(button::LEFT));
        assert_eq!(x11_button_bit(2), Some(button::MIDDLE));
        assert_eq!(x11_button_bit(3), Some(button::RIGHT));
        assert_eq!(x11_button_bit(4), None); // scroll up
        assert_eq!(x11_button_bit(5), None); // scroll down
        assert_eq!(x11_button_bit(6), None); // scroll left
        assert_eq!(x11_button_bit(7), None); // scroll right
        assert_eq!(x11_button_bit(8), Some(button::BACK));
        assert_eq!(x11_button_bit(9), Some(button::FORWARD));
    }

    #[test]
    fn key_tracker_handles_modifiers_6kro_autorepeat_and_clear() {
        let mut kt = KeyTracker::new();

        // Modifier press/repeat/release.
        assert!(kt.on_evdev_key(29, true)); // LCtrl down
        assert!(!kt.on_evdev_key(29, true)); // autorepeat suppressed
        assert_eq!(kt.key_state().modifiers, modifier::LCTRL);

        // Up to 6 keys held simultaneously; 7th is dropped.
        let six = [30u32, 31, 32, 33, 34, 35]; // A S D F G H
        for &c in &six {
            assert!(kt.on_evdev_key(c, true));
            assert!(!kt.on_evdev_key(c, true)); // autorepeat
        }
        assert!(!kt.on_evdev_key(36, true)); // 7th key (J) dropped
        assert_eq!(kt.key_state().keys, [0x04, 0x16, 0x07, 0x09, 0x0A, 0x0B]);

        // Releasing one frees its slot.
        assert!(kt.on_evdev_key(31, false)); // S up
        assert!(!kt.on_evdev_key(31, false)); // duplicate release
        assert!(kt.on_evdev_key(36, true)); // J now fits
        assert!(kt.key_state().keys.contains(&0x0D));

        // Buttons.
        assert!(kt.on_button(button::LEFT, true));
        assert!(!kt.on_button(button::LEFT, true));
        assert_eq!(kt.buttons(), button::LEFT);

        kt.clear();
        assert_eq!(kt.key_state(), KeyState::default());
        assert_eq!(kt.buttons(), 0);
    }

    #[test]
    fn key_tracker_detects_return_home_chord() {
        let mut kt = KeyTracker::new();
        assert!(!kt.is_return_home());

        kt.on_evdev_key(29, true); // LCtrl
        kt.on_evdev_key(56, true); // LAlt
        kt.on_evdev_key(125, true); // LSuper
        assert!(!kt.is_return_home());

        kt.on_evdev_key(KEY_ESC, true);
        assert!(kt.is_return_home());

        // Right-side modifiers work identically.
        kt.clear();
        kt.on_evdev_key(97, true); // RCtrl
        kt.on_evdev_key(100, true); // RAlt
        kt.on_evdev_key(126, true); // RSuper
        kt.on_evdev_key(KEY_ESC, true);
        assert!(kt.is_return_home());

        kt.on_evdev_key(KEY_ESC, false);
        assert!(!kt.is_return_home());
    }
}
