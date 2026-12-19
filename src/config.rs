use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::geom::{Placement, Rect};
use crate::proto::Side;

/// Where the other computer's screen sits, as arranged in the settings window. It's kept in the
/// coordinates of the computer it was arranged on (`owner`); the other one mirrors it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Layout {
    pub side: Side,
    pub offset: f64,
    pub length: f64,
    /// Id of the computer whose screen coordinates these are.
    pub owner: String,
    /// That computer's screens (logical units) when it was arranged.
    pub owner_screens: Vec<Rect>,
}

impl Layout {
    pub fn placement(&self) -> Placement {
        Placement { side: self.side, offset: self.offset, length: self.length }
    }

    /// Resolve the arrangement in this computer's logical coordinates, clamping it back onto
    /// the owner's main display if a display mode change (e.g. fullscreen game resolution) left
    /// the saved span completely outside every current monitor.
    pub fn placement_here(&self, id: &str, mine: &[Rect], peer: &[Rect]) -> Option<Placement> {
        let local = self.owner == id;
        let owner = if local {
            mine
        } else if peer.is_empty() {
            &self.owner_screens
        } else {
            peer
        };
        let mut p = self.placement();
        let touches = |r: &Rect| {
            let (start, length) = crate::geom::along_extent(r, p.side);
            p.offset < start + length && p.offset + p.length > start
        };
        if !owner.iter().any(touches) {
            let main = owner.iter().find(|r| r.contains(0.0, 0.0)).or_else(|| owner.first())?;
            let (start, length) = crate::geom::along_extent(main, p.side);
            let end_aligned = start + length - p.length;
            p.offset = if p.offset < start { start.min(end_aligned) } else { start.max(end_aligned) };
        }
        if local {
            Some(p)
        } else {
            Some(p.mirrored(&crate::geom::union(owner)?, &crate::geom::union(mine)?))
        }
    }
}

/// Where files AirDropped to this Mac go.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AirDrop {
    /// To the computer you were working on: they move to the other computer's Downloads folder
    /// when that's the one you used last. Only to a PC: between two Macs they stay put.
    #[default]
    Auto,
    /// Always to the other computer.
    Always,
    /// They stay on this Mac.
    Never,
}

pub const DEFAULT_PORT: u16 = 24842;
const CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// Friendly name shown on the other computer.
    pub name: String,
    /// Random id, unique per computer.
    pub id: String,
    /// Fingerprint of the computer `id` was made on (Mac only). A config copied to another Mac
    /// (Migration Assistant, a restored backup) gets a new id there, or the two would ignore
    /// each other as "itself".
    pub machine: String,
    /// Pairing code; both computers must have the same one.
    pub code: String,
    /// Where the other computer's screen is, relative to this one.
    pub peer_side: Option<Side>,
    /// Fixed address of the other computer ("192.168.1.20" or "host:port") if auto-discovery fails.
    pub peer_addr: Option<String>,
    pub port: u16,
    /// Swap Ctrl and Cmd/Win between Mac and Windows so Cmd+C copies on the PC (and Ctrl+C on the Mac).
    pub swap_ctrl_cmd: bool,
    /// Multiplier for pointer movement arriving from the other computer.
    pub mouse_speed: f64,
    /// Multiplier for scrolling arriving from the other computer.
    pub scroll_speed: f64,
    /// Share copied text between the computers.
    pub clipboard: bool,
    /// Show the icon in the menu bar (Mac) / notification area (Windows).
    pub show_tray: bool,
    /// The keyboard follows the last click: after clicking with one computer's own mouse,
    /// the other computer's keyboard types there too (unless this one has its own keyboard).
    pub keyboard_follows_click: bool,
    /// This computer's own keyboard has been used, so clicking here never borrows the other
    /// computer's keyboard: each keyboard types on its own computer until the pointer crosses.
    pub has_keyboard: bool,
    /// Automatically set `has_keyboard = true` on the first local key press. Set `false` alongside
    /// `has_keyboard = false` on a keyboardless computer (e.g. Mac + trackpad only) so synthetic or
    /// occasional key events never disable borrowing the other computer's keyboard.
    pub auto_detect_keyboard: bool,
    /// Hotkey to toggle sending only this computer's keyboard to the other computer
    /// (e.g. "ScrollLock", "Ctrl+Alt+K", or "" to disable).
    pub keyboard_hotkey: String,
    /// Maximum total size (MB) of clipboard files sent via triple-tap Ctrl+C / Cmd+C (0 disables).
    pub clipboard_file_max_mb: u64,
    /// Open Finder / Explorer to highlight files received from the other computer.
    pub reveal_received_files: bool,
    /// Where files AirDropped to this Mac go (Mac only).
    pub airdrop: AirDrop,
    /// Arrangement from the settings window; `None` = auto / `peer_side`.
    pub layout: Option<Layout>,
    /// When `layout` last changed (unix ms), so both computers keep the newest.
    pub layout_time: u64,
    /// Business license key from the download page at bullfighterstudio.com.
    pub license: String,
    /// When a subscription key was last refreshed (unix seconds).
    pub license_checked: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            name: hostname(),
            id: new_id(),
            // Filled in when the service starts (`claim_machine`).
            machine: String::new(),
            code: String::new(),
            peer_side: None,
            peer_addr: None,
            port: DEFAULT_PORT,
            swap_ctrl_cmd: true,
            mouse_speed: 1.0,
            scroll_speed: 1.0,
            clipboard: true,
            show_tray: false,
            keyboard_follows_click: true,
            has_keyboard: false,
            auto_detect_keyboard: true,
            keyboard_hotkey: "ScrollLock".into(),
            clipboard_file_max_mb: 200,
            reveal_received_files: true,
            airdrop: AirDrop::Auto,
            layout: None,
            layout_time: 0,
            license: String::new(),
            license_checked: 0,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        directories::ProjectDirs::from("", "", "magicinput")
            .map(|d| d.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("config.toml")
    }

    /// Like `load`, but `None` if the file is missing or unreadable (never writes).
    pub fn read() -> Option<Config> {
        toml::from_str(&std::fs::read_to_string(Self::path()).ok()?).ok()
    }

    pub fn load() -> Config {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).unwrap_or_else(|e| {
                eprintln!("Ignoring invalid {}: {e}", path.display());
                Config::default()
            }),
            Err(_) => {
                let c = Config::default();
                c.save();
                c
            }
        }
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&path, toml::to_string_pretty(self).unwrap()) {
            eprintln!("Could not save {}: {e}", path.display());
        }
    }

    /// Give this computer its own id if the config was made on another computer (see `machine`).
    /// Returns whether it changed; the caller saves.
    pub fn claim_machine(&mut self) -> bool {
        let Some(here) = machine_fingerprint() else { return false };
        self.adopt_machine(here)
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn adopt_machine(&mut self, here: String) -> bool {
        if self.machine == here {
            return false;
        }
        // First start of a version that records it: keep the id (the other computer knows it).
        if self.machine.is_empty() {
            self.machine = here;
            return true;
        }
        let old = std::mem::replace(&mut self.id, new_id());
        self.machine = here;
        // An arrangement made here keeps pointing at this computer.
        if let Some(l) = self.layout.as_mut().filter(|l| l.owner == old) {
            l.owner = self.id.clone();
        }
        true
    }

    /// 32-byte pre-shared key for the encrypted channel.
    pub fn psk(&self) -> [u8; 32] {
        Sha256::digest(format!("magicinput/v1/psk/{}", normalize_code(&self.code))).into()
    }

    /// Short public tag so computers only try to talk to others paired with the same code.
    pub fn group(&self) -> String {
        let h = Sha256::digest(format!("magicinput/v1/group/{}", normalize_code(&self.code)));
        h[..4].iter().map(|b| format!("{b:02x}")).collect()
    }
}

pub fn new_code() -> String {
    let s = random_string(8, CODE_ALPHABET);
    format!("{}-{}", &s[..4], &s[4..])
}

/// Uppercase, drop separators and map look-alike characters so codes are easy to type.
pub fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect()
}

fn new_id() -> String {
    random_string(12, b"abcdefghijklmnopqrstuvwxyz0123456789")
}

/// A short fingerprint of this Mac's hardware UUID (hashed, so the config never holds the UUID).
#[cfg(target_os = "macos")]
fn machine_fingerprint() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/ioreg").args(["-rd1", "-c", "IOPlatformExpertDevice"]).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let uuid = text.lines().find(|l| l.contains("\"IOPlatformUUID\""))?.split('"').nth(3)?.to_string();
    let h = Sha256::digest(format!("magicinput/v1/machine/{uuid}"));
    Some(h[..8].iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(not(target_os = "macos"))]
fn machine_fingerprint() -> Option<String> {
    None
}

fn random_string(len: usize, alphabet: &[u8]) -> String {
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).expect("no system randomness");
    buf.iter()
        .map(|b| alphabet[*b as usize % alphabet.len()] as char)
        .collect()
}

fn hostname() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        return name;
    }
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().trim_end_matches(".local").to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "computer".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_survives_save_and_load() {
        let c = Config {
            layout: Some(Layout {
                side: Side::Right,
                offset: -40.5,
                length: 1067.0,
                owner: "abc".into(),
                owner_screens: vec![Rect { x: 0.0, y: 0.0, w: 1512.0, h: 982.0 }],
            }),
            layout_time: 42,
            ..Default::default()
        };
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.layout, c.layout);
        assert_eq!(back.layout_time, 42);
    }

    #[test]
    fn a_config_copied_to_another_computer_gets_a_new_id() {
        let mut c = Config { id: "abc".into(), machine: "mac-a".into(), ..Default::default() };
        c.layout = Some(Layout { side: Side::Right, offset: 0.0, length: 1.0, owner: "abc".into(), owner_screens: vec![] });
        assert!(!c.adopt_machine("mac-a".into()), "same computer: nothing changes");
        assert_eq!(c.id, "abc");

        assert!(c.adopt_machine("mac-b".into()));
        assert_ne!(c.id, "abc");
        assert_eq!(c.machine, "mac-b");
        assert_eq!(c.layout.as_ref().unwrap().owner, c.id, "its own arrangement follows the new id");

        // An arrangement the other computer made keeps its owner.
        let mut c = Config { id: "abc".into(), machine: "mac-a".into(), ..Default::default() };
        c.layout = Some(Layout { side: Side::Left, offset: 0.0, length: 1.0, owner: "peer".into(), owner_screens: vec![] });
        assert!(c.adopt_machine("mac-b".into()));
        assert_eq!(c.layout.unwrap().owner, "peer");

        // Upgrading from a version that didn't record the computer keeps the id.
        let mut c = Config { id: "abc".into(), machine: String::new(), ..Default::default() };
        assert!(c.adopt_machine("mac-a".into()));
        assert_eq!((c.id.as_str(), c.machine.as_str()), ("abc", "mac-a"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_mac_has_a_steady_fingerprint() {
        let f = machine_fingerprint().expect("hardware UUID");
        assert_eq!(f.len(), 16);
        assert_eq!(machine_fingerprint().as_deref(), Some(f.as_str()));
    }

    #[test]
    fn codes_normalize_the_same() {
        let a = Config { code: "k7qp-3mzd".into(), ..Default::default() };
        let b = Config { code: "K7QP 3MZD".into(), ..Default::default() };
        assert_eq!(a.psk(), b.psk());
        assert_eq!(a.group(), b.group());
        assert_eq!(new_code().len(), 9);
    }

    #[test]
    fn keyboard_hotkey_defaults_and_roundtrips() {
        let missing: Config = toml::from_str("").unwrap();
        assert_eq!(missing.keyboard_hotkey, "ScrollLock");

        for hk in ["Ctrl+Alt+K", ""] {
            let c = Config { keyboard_hotkey: hk.into(), ..Default::default() };
            let text = toml::to_string_pretty(&c).unwrap();
            let back: Config = toml::from_str(&text).unwrap();
            assert_eq!(back.keyboard_hotkey, hk);
        }
    }

    #[test]
    fn clipboard_file_settings_default_and_roundtrip() {
        let missing: Config = toml::from_str("").unwrap();
        assert_eq!(missing.clipboard_file_max_mb, 200);
        assert!(missing.reveal_received_files);

        for (max_mb, reveal) in [(0, false), (50, true)] {
            let c = Config { clipboard_file_max_mb: max_mb, reveal_received_files: reveal, ..Default::default() };
            let text = toml::to_string_pretty(&c).unwrap();
            let back: Config = toml::from_str(&text).unwrap();
            assert_eq!(back.clipboard_file_max_mb, max_mb);
            assert_eq!(back.reveal_received_files, reveal);
        }
    }

    #[test]
    fn placement_here_clamps_when_fullscreen_resolution_shrinks() {
        let layout = Layout {
            side: Side::Left,
            offset: 1100.0,
            length: 300.0,
            owner: "win".into(),
            owner_screens: vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }],
        };
        let shrunk = [Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 }];
        let p = layout.placement_here("win", &shrunk, &[]).unwrap();
        assert_eq!(p.side, Side::Left);
        assert!(p.offset < 1080.0 && p.offset + p.length > 0.0, "expected overlap with 0..1080, got {p:?}");
        assert_eq!(p.offset, 780.0);
    }

    #[test]
    fn auto_detect_keyboard_defaults_true_and_roundtrips() {
        let missing: Config = toml::from_str("").unwrap();
        assert!(!missing.has_keyboard);
        assert!(missing.auto_detect_keyboard);

        let c = Config { has_keyboard: false, auto_detect_keyboard: false, ..Default::default() };
        let text = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert!(!back.has_keyboard);
        assert!(!back.auto_detect_keyboard);
    }
}
