//! Key translation through USB HID usages: macOS virtual keycodes <-> HID <-> Windows scan codes.
//! Windows scan codes for extended (E0-prefixed) keys are written as 0xE0xx.

#![allow(dead_code)] // each OS backend uses only half of the tables

const NONE: u16 = 0xFFFF;

/// (HID usage, macOS keycode, Windows scan code)
#[rustfmt::skip]
const TABLE: &[(u16, u16, u16)] = &[
    (0x04, 0x00, 0x1E), (0x05, 0x0B, 0x30), (0x06, 0x08, 0x2E), (0x07, 0x02, 0x20), // a b c d
    (0x08, 0x0E, 0x12), (0x09, 0x03, 0x21), (0x0A, 0x05, 0x22), (0x0B, 0x04, 0x23), // e f g h
    (0x0C, 0x22, 0x17), (0x0D, 0x26, 0x24), (0x0E, 0x28, 0x25), (0x0F, 0x25, 0x26), // i j k l
    (0x10, 0x2E, 0x32), (0x11, 0x2D, 0x31), (0x12, 0x1F, 0x18), (0x13, 0x23, 0x19), // m n o p
    (0x14, 0x0C, 0x10), (0x15, 0x0F, 0x13), (0x16, 0x01, 0x1F), (0x17, 0x11, 0x14), // q r s t
    (0x18, 0x20, 0x16), (0x19, 0x09, 0x2F), (0x1A, 0x0D, 0x11), (0x1B, 0x07, 0x2D), // u v w x
    (0x1C, 0x10, 0x15), (0x1D, 0x06, 0x2C),                                         // y z
    (0x1E, 0x12, 0x02), (0x1F, 0x13, 0x03), (0x20, 0x14, 0x04), (0x21, 0x15, 0x05), // 1 2 3 4
    (0x22, 0x17, 0x06), (0x23, 0x16, 0x07), (0x24, 0x1A, 0x08), (0x25, 0x1C, 0x09), // 5 6 7 8
    (0x26, 0x19, 0x0A), (0x27, 0x1D, 0x0B),                                         // 9 0
    (0x28, 0x24, 0x1C), (0x29, 0x35, 0x01), (0x2A, 0x33, 0x0E), (0x2B, 0x30, 0x0F), // enter esc backspace tab
    (0x2C, 0x31, 0x39), (0x2D, 0x1B, 0x0C), (0x2E, 0x18, 0x0D), (0x2F, 0x21, 0x1A), // space - = [
    (0x30, 0x1E, 0x1B), (0x31, 0x2A, 0x2B), (0x33, 0x29, 0x27), (0x34, 0x27, 0x28), // ] \ ; '
    (0x35, 0x32, 0x29), (0x36, 0x2B, 0x33), (0x37, 0x2F, 0x34), (0x38, 0x2C, 0x35), // ` , . /
    (0x39, 0x39, 0x3A),                                                             // caps lock
    (0x3A, 0x7A, 0x3B), (0x3B, 0x78, 0x3C), (0x3C, 0x63, 0x3D), (0x3D, 0x76, 0x3E), // F1-F4
    (0x3E, 0x60, 0x3F), (0x3F, 0x61, 0x40), (0x40, 0x62, 0x41), (0x41, 0x64, 0x42), // F5-F8
    (0x42, 0x65, 0x43), (0x43, 0x6D, 0x44), (0x44, 0x67, 0x57), (0x45, 0x6F, 0x58), // F9-F12
    (0x46, NONE, 0xE037), (0x47, NONE, 0x46),                                       // print screen, scroll lock
    (0x49, 0x72, 0xE052), (0x4A, 0x73, 0xE047), (0x4B, 0x74, 0xE049),               // insert/help home pgup
    (0x4C, 0x75, 0xE053), (0x4D, 0x77, 0xE04F), (0x4E, 0x79, 0xE051),               // delete end pgdn
    (0x4F, 0x7C, 0xE04D), (0x50, 0x7B, 0xE04B), (0x51, 0x7D, 0xE050), (0x52, 0x7E, 0xE048), // arrows
    (0x53, 0x47, 0xE045), (0x54, 0x4B, 0xE035), (0x55, 0x43, 0x37), (0x56, 0x4E, 0x4A), // numlock/clear kp/ kp* kp-
    (0x57, 0x45, 0x4E), (0x58, 0x4C, 0xE01C),                                       // kp+ kp-enter
    (0x59, 0x53, 0x4F), (0x5A, 0x54, 0x50), (0x5B, 0x55, 0x51), (0x5C, 0x56, 0x4B), // kp1-4
    (0x5D, 0x57, 0x4C), (0x5E, 0x58, 0x4D), (0x5F, 0x59, 0x47), (0x60, 0x5B, 0x48), // kp5-8
    (0x61, 0x5C, 0x49), (0x62, 0x52, 0x52), (0x63, 0x41, 0x53), (0x67, 0x51, 0x59), // kp9 kp0 kp. kp=
    (0x64, 0x0A, 0x56), (0x65, 0x6E, 0xE05D),                                       // ISO extra key, menu
    (0x68, 0x69, 0x64), (0x69, 0x6B, 0x65), (0x6A, 0x71, 0x66), (0x6B, 0x6A, 0x67), // F13-F16
    (0x6C, 0x40, 0x68), (0x6D, 0x4F, 0x69), (0x6E, 0x50, 0x6A), (0x6F, 0x5A, 0x6B), // F17-F20
    (0x7F, 0x4A, 0xE020), (0x80, 0x48, 0xE030), (0x81, 0x49, 0xE02E),               // mute vol+ vol-
    (0x85, 0x5F, 0x7E), (0x87, 0x5E, 0x73), (0x89, 0x5D, 0x7D),                     // JIS kp, ro yen
    (0x90, 0x68, NONE), (0x91, 0x66, NONE),                                         // kana eisu
    (0xE0, 0x3B, 0x1D), (0xE1, 0x38, 0x2A), (0xE2, 0x3A, 0x38), (0xE3, 0x37, 0xE05B), // left ctrl shift alt/option gui/cmd
    (0xE4, 0x3E, 0xE01D), (0xE5, 0x3C, 0x36), (0xE6, 0x3D, 0xE038), (0xE7, 0x36, 0xE05C), // right ctrl shift alt gui
];

pub const HID_C: u16 = 0x06;
pub const HID_ESCAPE: u16 = 0x29;
pub const HID_CAPS_LOCK: u16 = 0x39;
pub const HID_SCROLL_LOCK: u16 = 0x47;
pub const HID_PAUSE: u16 = 0x48;

pub fn hid_from_mac(code: u16) -> Option<u16> {
    TABLE.iter().find(|e| e.1 == code).map(|e| e.0)
}

pub fn mac_from_hid(hid: u16) -> Option<u16> {
    TABLE.iter().find(|e| e.0 == hid && e.1 != NONE).map(|e| e.1)
}

pub fn hid_from_win(scan: u16) -> Option<u16> {
    let find = |sc: u16| TABLE.iter().find(|e| e.2 == sc).map(|e| e.0);
    // Some keys (e.g. right shift) are reported with the extended flag even though they aren't.
    find(scan).or_else(|| find(scan & 0xFF))
}

pub fn win_from_hid(hid: u16) -> Option<u16> {
    TABLE.iter().find(|e| e.0 == hid && e.2 != NONE).map(|e| e.2)
}

pub fn is_ctrl(hid: u16) -> bool {
    hid == 0xE0 || hid == 0xE4
}
pub fn is_shift(hid: u16) -> bool {
    hid == 0xE1 || hid == 0xE5
}
pub fn is_alt(hid: u16) -> bool {
    hid == 0xE2 || hid == 0xE6
}
pub fn is_meta(hid: u16) -> bool {
    hid == 0xE3 || hid == 0xE7
}
pub fn is_modifier(hid: u16) -> bool {
    (0xE0..=0xE7).contains(&hid)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Modifiers {
    pub const NONE: Self = Self { ctrl: false, alt: false, shift: false, meta: false };

    pub fn from_hids<'a>(hids: impl IntoIterator<Item = &'a u16>) -> Self {
        let mut m = Self::NONE;
        for &h in hids {
            m.ctrl |= is_ctrl(h);
            m.alt |= is_alt(h);
            m.shift |= is_shift(h);
            m.meta |= is_meta(h);
        }
        m
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            ctrl: self.ctrl || other.ctrl,
            alt: self.alt || other.alt,
            shift: self.shift || other.shift,
            meta: self.meta || other.meta,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub mods: Modifiers,
    pub hid: u16,
}

impl Hotkey {
    /// Parse a hotkey string like `"ScrollLock"`, `"Ctrl+Alt+K"`, or `""`/`"off"`/`"none"` to disable.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("off") {
            return None;
        }
        let mut mods = Modifiers::NONE;
        let mut hid = None;
        for part in s.split('+') {
            let token = part.trim().to_ascii_lowercase();
            if token.is_empty() {
                return None;
            }
            match token.as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" | "option" | "opt" => mods.alt = true,
                "shift" => mods.shift = true,
                "cmd" | "command" | "win" | "super" | "meta" | "gui" => mods.meta = true,
                _ => {
                    if hid.is_some() {
                        return None;
                    }
                    hid = Some(hid_from_name(&token)?);
                }
            }
        }
        Some(Self { mods, hid: hid? })
    }

    pub fn matches(self, hid: u16, mods: Modifiers) -> bool {
        self.hid == hid && self.mods == mods
    }
}

fn hid_from_name(name: &str) -> Option<u16> {
    if name.len() == 1 {
        let b = name.as_bytes()[0];
        if b.is_ascii_lowercase() {
            return Some(0x04 + (b - b'a') as u16);
        }
        if (b'1'..=b'9').contains(&b) {
            return Some(0x1E + (b - b'1') as u16);
        }
    }
    if let Some(rest) = name.strip_prefix('f')
        && let Ok(n) = rest.parse::<u16>()
    {
        if (1..=12).contains(&n) {
            return Some(0x3A + n - 1);
        }
        if (13..=20).contains(&n) {
            return Some(0x68 + n - 13);
        }
    }
    Some(match name {
        "0" => 0x27,
        "enter" | "return" => 0x28,
        "esc" | "escape" => 0x29,
        "backspace" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "-" | "minus" => 0x2D,
        "=" | "equal" => 0x2E,
        "[" => 0x2F,
        "]" => 0x30,
        "\\" => 0x31,
        ";" => 0x33,
        "'" => 0x34,
        "`" | "grave" | "backtick" => 0x35,
        "," => 0x36,
        "." => 0x37,
        "/" => 0x38,
        "capslock" | "caps_lock" | "caps" => 0x39,
        "printscreen" | "print_screen" | "prtsc" => 0x46,
        "scrolllock" | "scroll_lock" | "scrlk" => HID_SCROLL_LOCK,
        "pause" | "break" => HID_PAUSE,
        "insert" | "ins" => 0x49,
        "home" => 0x4A,
        "pageup" | "pgup" => 0x4B,
        "delete" | "del" => 0x4C,
        "end" => 0x4D,
        "pagedown" | "pgdn" => 0x4E,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        _ => return None,
    })
}

/// Swap Ctrl <-> Cmd/Win so Mac-style shortcuts (Cmd+C) do the native thing on Windows and vice versa.
pub fn swap_ctrl_gui(hid: u16) -> u16 {
    match hid {
        0xE0 => 0xE3,
        0xE3 => 0xE0,
        0xE4 => 0xE7,
        0xE7 => 0xE4,
        h => h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_unambiguous() {
        for (i, a) in TABLE.iter().enumerate() {
            for b in &TABLE[i + 1..] {
                assert_ne!(a.0, b.0, "dup hid {:#x}", a.0);
                if a.1 != NONE {
                    assert_ne!(a.1, b.1, "dup mac {:#x}", a.1);
                }
                if a.2 != NONE {
                    assert_ne!(a.2, b.2, "dup win {:#x}", a.2);
                }
            }
        }
    }

    #[test]
    fn mac_to_windows() {
        // Cmd+C on a Mac keyboard becomes Ctrl+C on Windows.
        let cmd = hid_from_mac(0x37).unwrap();
        assert_eq!(win_from_hid(swap_ctrl_gui(cmd)), Some(0x1D));
        assert_eq!(win_from_hid(hid_from_mac(0x08).unwrap()), Some(0x2E)); // c
        assert_eq!(win_from_hid(hid_from_mac(0x7B).unwrap()), Some(0xE04B)); // left arrow
    }

    #[test]
    fn windows_to_mac() {
        assert_eq!(mac_from_hid(hid_from_win(0x1E).unwrap()), Some(0x00)); // a
        assert_eq!(hid_from_win(0xE036), Some(0xE5)); // right shift reported as extended
        assert_eq!(mac_from_hid(hid_from_win(0xE05B).unwrap()), Some(0x37)); // win -> cmd
    }

    #[test]
    fn modifier_range() {
        for hid in 0xE0..=0xE7 {
            assert!(is_modifier(hid), "expected modifier {hid:#x}");
        }
        for hid in [0x04, 0x29, 0x39, 0xDF, 0xE8] {
            assert!(!is_modifier(hid), "unexpected modifier {hid:#x}");
        }
    }

    #[test]
    fn hotkey_parsing() {
        assert_eq!(
            Hotkey::parse("ScrollLock"),
            Some(Hotkey { mods: Modifiers::NONE, hid: HID_SCROLL_LOCK })
        );
        assert_eq!(
            Hotkey::parse(" scroll_lock "),
            Some(Hotkey { mods: Modifiers::NONE, hid: HID_SCROLL_LOCK })
        );
        assert_eq!(
            Hotkey::parse("Ctrl+Alt+K"),
            Some(Hotkey {
                mods: Modifiers { ctrl: true, alt: true, shift: false, meta: false },
                hid: 0x0E,
            })
        );
        assert_eq!(Hotkey::parse("F13"), Some(Hotkey { mods: Modifiers::NONE, hid: 0x68 }));
        assert_eq!(Hotkey::parse(""), None);
        assert_eq!(Hotkey::parse("off"), None);
        assert_eq!(Hotkey::parse("NONE"), None);
        assert_eq!(Hotkey::parse("Ctrl"), None);
        assert_eq!(Hotkey::parse("A+B"), None);
        assert_eq!(Hotkey::parse("Ctrl++K"), None);
    }
}
