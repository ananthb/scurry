//! macOS virtual keycodes to HID usage codes.
//!
//! Both are *positional* -- they name a physical key, not the character it
//! produces -- so this is a fixed table rather than anything layout-dependent.
//! That is also the reason scurry cannot faithfully forward arbitrary text: we
//! send the key that was pressed, and the target decides what it means under
//! its own keymap. A Dvorak host driving a QWERTY target types QWERTY.

/// HID usage code for a macOS virtual keycode, or `None` for keys we do not
/// forward.
pub fn hid_usage(vk: i64) -> Option<u8> {
    Some(match vk {
        // Letters, in macOS's ANSI ordering rather than alphabetical.
        0x00 => 0x04, // A
        0x0B => 0x05, // B
        0x08 => 0x06, // C
        0x02 => 0x07, // D
        0x0E => 0x08, // E
        0x03 => 0x09, // F
        0x05 => 0x0A, // G
        0x04 => 0x0B, // H
        0x22 => 0x0C, // I
        0x26 => 0x0D, // J
        0x28 => 0x0E, // K
        0x25 => 0x0F, // L
        0x2E => 0x10, // M
        0x2D => 0x11, // N
        0x1F => 0x12, // O
        0x23 => 0x13, // P
        0x0C => 0x14, // Q
        0x0F => 0x15, // R
        0x01 => 0x16, // S
        0x11 => 0x17, // T
        0x20 => 0x18, // U
        0x09 => 0x19, // V
        0x0D => 0x1A, // W
        0x07 => 0x1B, // X
        0x10 => 0x1C, // Y
        0x06 => 0x1D, // Z

        // Digits. HID puts 1..9 at 0x1E..0x26 and zero after them, not before.
        0x12 => 0x1E, // 1
        0x13 => 0x1F, // 2
        0x14 => 0x20, // 3
        0x15 => 0x21, // 4
        0x17 => 0x22, // 5
        0x16 => 0x23, // 6
        0x1A => 0x24, // 7
        0x1C => 0x25, // 8
        0x19 => 0x26, // 9
        0x1D => 0x27, // 0

        0x24 => 0x28, // Return
        0x35 => 0x29, // Escape
        0x33 => 0x2A, // Delete (Backspace)
        0x30 => 0x2B, // Tab
        0x31 => 0x2C, // Space
        0x1B => 0x2D, // Minus
        0x18 => 0x2E, // Equal
        0x21 => 0x2F, // Left bracket
        0x1E => 0x30, // Right bracket
        0x2A => 0x31, // Backslash
        0x29 => 0x33, // Semicolon
        0x27 => 0x34, // Quote
        0x32 => 0x35, // Grave
        0x2B => 0x36, // Comma
        0x2F => 0x37, // Period
        0x2C => 0x38, // Slash
        0x39 => 0x39, // Caps Lock

        0x7A => 0x3A, // F1
        0x78 => 0x3B, // F2
        0x63 => 0x3C, // F3
        0x76 => 0x3D, // F4
        0x60 => 0x3E, // F5
        0x61 => 0x3F, // F6
        0x62 => 0x40, // F7
        0x64 => 0x41, // F8
        0x65 => 0x42, // F9
        0x6D => 0x43, // F10
        0x67 => 0x44, // F11
        0x6F => 0x45, // F12

        0x72 => 0x49, // Insert / Help
        0x73 => 0x4A, // Home
        0x74 => 0x4B, // Page Up
        0x75 => 0x4C, // Forward Delete
        0x77 => 0x4D, // End
        0x79 => 0x4E, // Page Down
        0x7C => 0x4F, // Right arrow
        0x7B => 0x50, // Left arrow
        0x7D => 0x51, // Down arrow
        0x7E => 0x52, // Up arrow

        // Keypad.
        0x47 => 0x53, // Clear / Num Lock
        0x4B => 0x54, // Keypad divide
        0x43 => 0x55, // Keypad multiply
        0x4E => 0x56, // Keypad minus
        0x45 => 0x57, // Keypad plus
        0x4C => 0x58, // Keypad enter
        0x53 => 0x59, // Keypad 1
        0x54 => 0x5A,
        0x55 => 0x5B,
        0x56 => 0x5C,
        0x57 => 0x5D,
        0x58 => 0x5E,
        0x59 => 0x5F,
        0x5B => 0x60,
        0x5C => 0x61, // Keypad 9
        0x52 => 0x62, // Keypad 0
        0x41 => 0x63, // Keypad period
        0x51 => 0x67, // Keypad =
        0x5F => 0x85, // Keypad ,

        // ISO extra key (section / non-US backslash).
        0x0A => 0x64, // Keyboard Non-US \ and |

        // Extended function keys.
        0x69 => 0x68, // F13
        0x6B => 0x69, // F14
        0x71 => 0x6A, // F15
        0x6A => 0x6B, // F16
        0x40 => 0x6C, // F17
        0x4F => 0x6D, // F18
        0x50 => 0x6E, // F19
        0x5A => 0x6F, // F20

        // JIS keyboard keys.
        0x5D => 0x89, // JIS Yen (International3)
        0x5E => 0x87, // JIS Underscore (International1)
        0x66 => 0x91, // JIS Eisu (LANG2)
        0x68 => 0x90, // JIS Kana (LANG1)

        // Modifiers are not sent as keycodes; they travel in the modifier byte.
        // Listing them here so they are visibly excluded rather than silently
        // falling through as unknown.
        0x37 | 0x36 | 0x38 | 0x3C | 0x3A | 0x3D | 0x3B | 0x3E => return None,

        _ => return None,
    })
}

/// macOS `CGEventGetFlags` modifier bits: device-independent masks in the
/// upper word and device-dependent left/right masks (`NX_DEVICE*KEYMASK`) in
/// the lower word.
pub mod cg_flag {
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const ALTERNATE: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;

    pub const LCTRL: u64 = 0x0001;
    pub const LSHIFT: u64 = 0x0002;
    pub const RSHIFT: u64 = 0x0004;
    pub const LCMD: u64 = 0x0008;
    pub const RCMD: u64 = 0x0010;
    pub const LALT: u64 = 0x0020;
    pub const RALT: u64 = 0x0040;
    pub const RCTRL: u64 = 0x2000;
}

/// Translate raw macOS `CGEventGetFlags` bits into the HID modifier byte.
///
/// Uses the device-dependent `NX_DEVICE*KEYMASK` bits to distinguish left and
/// right modifiers, falling back to the left variant when only the
/// device-independent flag is present (such as in synthetic events).
pub fn modifiers_from(raw_flags: u64) -> u8 {
    use scurry_proto::modifier;

    let mut m = 0u8;

    let mut shift = 0u8;
    if raw_flags & cg_flag::LSHIFT != 0 {
        shift |= modifier::LSHIFT;
    }
    if raw_flags & cg_flag::RSHIFT != 0 {
        shift |= modifier::RSHIFT;
    }
    m |= if shift != 0 {
        shift
    } else if raw_flags & cg_flag::SHIFT != 0 {
        modifier::LSHIFT
    } else {
        0
    };

    let mut ctrl = 0u8;
    if raw_flags & cg_flag::LCTRL != 0 {
        ctrl |= modifier::LCTRL;
    }
    if raw_flags & cg_flag::RCTRL != 0 {
        ctrl |= modifier::RCTRL;
    }
    m |= if ctrl != 0 {
        ctrl
    } else if raw_flags & cg_flag::CONTROL != 0 {
        modifier::LCTRL
    } else {
        0
    };

    let mut alt = 0u8;
    if raw_flags & cg_flag::LALT != 0 {
        alt |= modifier::LALT;
    }
    if raw_flags & cg_flag::RALT != 0 {
        alt |= modifier::RALT;
    }
    m |= if alt != 0 {
        alt
    } else if raw_flags & cg_flag::ALTERNATE != 0 {
        modifier::LALT
    } else {
        0
    };

    let mut gui = 0u8;
    if raw_flags & cg_flag::LCMD != 0 {
        gui |= modifier::LGUI;
    }
    if raw_flags & cg_flag::RCMD != 0 {
        gui |= modifier::RGUI;
    }
    m |= if gui != 0 {
        gui
    } else if raw_flags & cg_flag::COMMAND != 0 {
        modifier::LGUI
    } else {
        0
    };

    m
}

/// macOS virtual keycode for Escape.
pub const VK_ESCAPE: i64 = 0x35;

/// True when the key event matches the emergency return-home chord:
/// `Ctrl + Option + Cmd + Escape` (either left or right side for each).
pub fn is_escape_home_hotkey(vk: i64, raw_flags: u64) -> bool {
    use scurry_proto::modifier;

    if vk != VK_ESCAPE {
        return false;
    }
    let m = modifiers_from(raw_flags);
    let has_ctrl = m & (modifier::LCTRL | modifier::RCTRL) != 0;
    let has_alt = m & (modifier::LALT | modifier::RALT) != 0;
    let has_gui = m & (modifier::LGUI | modifier::RGUI) != 0;
    has_ctrl && has_alt && has_gui
}

#[cfg(test)]
mod tests {
    use super::*;
    use scurry_proto::modifier;

    #[test]
    fn letters_and_digits_map_to_the_right_usages() {
        assert_eq!(hid_usage(0x00), Some(0x04), "A");
        assert_eq!(hid_usage(0x06), Some(0x1D), "Z");
        // HID orders digits 1..9 then 0, which is the easy one to get wrong.
        assert_eq!(hid_usage(0x12), Some(0x1E), "1");
        assert_eq!(hid_usage(0x1D), Some(0x27), "0");
    }

    #[test]
    fn modifiers_are_excluded() {
        // They belong in the modifier byte. Emitting them as keycodes would
        // send both, and some hosts treat that as a stuck key.
        for vk in [0x37, 0x36, 0x38, 0x3C, 0x3A, 0x3D, 0x3B, 0x3E] {
            assert_eq!(hid_usage(vk), None, "vk {vk:#04x} must not be a keycode");
        }
    }

    #[test]
    fn the_table_has_no_duplicate_usages() {
        // A duplicate would mean two physical keys producing the same code,
        // which is invisible until someone presses the wrong one.
        let mut seen = std::collections::HashMap::new();
        for vk in 0..0x80i64 {
            if let Some(u) = hid_usage(vk) {
                if let Some(prev) = seen.insert(u, vk) {
                    panic!("usage {u:#04x} claimed by both {prev:#04x} and {vk:#04x}");
                }
            }
        }
    }

    #[test]
    fn unknown_keys_are_dropped_not_guessed() {
        assert_eq!(hid_usage(0x7F), None);
        assert_eq!(hid_usage(999), None);
    }

    #[test]
    fn extended_iso_function_keypad_and_jis_keys_map_correctly() {
        // ISO section key
        assert_eq!(hid_usage(0x0A), Some(0x64));

        // F13..F20
        assert_eq!(hid_usage(0x69), Some(0x68), "F13");
        assert_eq!(hid_usage(0x6B), Some(0x69), "F14");
        assert_eq!(hid_usage(0x71), Some(0x6A), "F15");
        assert_eq!(hid_usage(0x6A), Some(0x6B), "F16");
        assert_eq!(hid_usage(0x40), Some(0x6C), "F17");
        assert_eq!(hid_usage(0x4F), Some(0x6D), "F18");
        assert_eq!(hid_usage(0x50), Some(0x6E), "F19");
        assert_eq!(hid_usage(0x5A), Some(0x6F), "F20");

        // Keypad = and ,
        assert_eq!(hid_usage(0x51), Some(0x67), "Keypad =");
        assert_eq!(hid_usage(0x5F), Some(0x85), "Keypad ,");

        // JIS keys
        assert_eq!(hid_usage(0x5D), Some(0x89), "JIS Yen");
        assert_eq!(hid_usage(0x5E), Some(0x87), "JIS Underscore");
        assert_eq!(hid_usage(0x66), Some(0x91), "JIS Eisu");
        assert_eq!(hid_usage(0x68), Some(0x90), "JIS Kana");
    }

    #[test]
    fn modifiers_distinguish_left_and_right() {
        assert_eq!(modifiers_from(0), 0);

        // Left modifiers with device-independent + left device-dependent bits
        assert_eq!(
            modifiers_from(cg_flag::SHIFT | cg_flag::LSHIFT),
            modifier::LSHIFT
        );
        assert_eq!(
            modifiers_from(cg_flag::CONTROL | cg_flag::LCTRL),
            modifier::LCTRL
        );
        assert_eq!(
            modifiers_from(cg_flag::ALTERNATE | cg_flag::LALT),
            modifier::LALT
        );
        assert_eq!(
            modifiers_from(cg_flag::COMMAND | cg_flag::LCMD),
            modifier::LGUI
        );

        // Right modifiers with device-independent + right device-dependent bits
        assert_eq!(
            modifiers_from(cg_flag::SHIFT | cg_flag::RSHIFT),
            modifier::RSHIFT
        );
        assert_eq!(
            modifiers_from(cg_flag::CONTROL | cg_flag::RCTRL),
            modifier::RCTRL
        );
        assert_eq!(
            modifiers_from(cg_flag::ALTERNATE | cg_flag::RALT),
            modifier::RALT
        );
        assert_eq!(
            modifiers_from(cg_flag::COMMAND | cg_flag::RCMD),
            modifier::RGUI
        );
    }

    #[test]
    fn modifiers_support_both_sides_held_together() {
        let both_shifts = cg_flag::SHIFT | cg_flag::LSHIFT | cg_flag::RSHIFT;
        assert_eq!(
            modifiers_from(both_shifts),
            modifier::LSHIFT | modifier::RSHIFT
        );

        let mixed = cg_flag::CONTROL
            | cg_flag::RCTRL
            | cg_flag::COMMAND
            | cg_flag::LCMD
            | cg_flag::ALTERNATE
            | cg_flag::LALT
            | cg_flag::RALT;
        assert_eq!(
            modifiers_from(mixed),
            modifier::RCTRL | modifier::LGUI | modifier::LALT | modifier::RALT
        );
    }

    #[test]
    fn modifiers_fall_back_to_left_when_only_device_independent_set() {
        assert_eq!(modifiers_from(cg_flag::SHIFT), modifier::LSHIFT);
        assert_eq!(modifiers_from(cg_flag::CONTROL), modifier::LCTRL);
        assert_eq!(modifiers_from(cg_flag::ALTERNATE), modifier::LALT);
        assert_eq!(modifiers_from(cg_flag::COMMAND), modifier::LGUI);
        assert_eq!(
            modifiers_from(
                cg_flag::SHIFT | cg_flag::CONTROL | cg_flag::ALTERNATE | cg_flag::COMMAND
            ),
            modifier::LSHIFT | modifier::LCTRL | modifier::LALT | modifier::LGUI
        );
    }

    #[test]
    fn escape_home_hotkey_requires_ctrl_alt_cmd_and_escape() {
        let left_chord = cg_flag::CONTROL
            | cg_flag::LCTRL
            | cg_flag::ALTERNATE
            | cg_flag::LALT
            | cg_flag::COMMAND
            | cg_flag::LCMD;
        assert!(is_escape_home_hotkey(VK_ESCAPE, left_chord));

        let right_chord = cg_flag::CONTROL
            | cg_flag::RCTRL
            | cg_flag::ALTERNATE
            | cg_flag::RALT
            | cg_flag::COMMAND
            | cg_flag::RCMD;
        assert!(is_escape_home_hotkey(VK_ESCAPE, right_chord));

        // Missing one modifier must not trigger
        assert!(!is_escape_home_hotkey(
            VK_ESCAPE,
            cg_flag::CONTROL | cg_flag::ALTERNATE
        ));
        // Wrong keycode must not trigger
        assert!(!is_escape_home_hotkey(0x00, left_chord));
    }
}
