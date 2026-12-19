//! The switching state machine, shared by every platform.
//!
//! Each computer is symmetric: it can be the *controller* (its own keyboard/mouse are being
//! forwarded) or the *target* (it is being driven by the other computer).

use std::collections::{HashSet, VecDeque};
use std::sync::{Condvar, Mutex, RwLock};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use log::{info, warn};

use crate::config::Config;
use crate::geom::{self, Rect};
use crate::keymap;
use crate::license;
use crate::platform;
use crate::proto::{Button, Msg, Os, Side};

const LOCAL: u8 = 0;
/// Our input is going to the other computer.
const REMOTE: u8 = 1;
/// The other computer's input is driving us.
const CONTROLLED: u8 = 2;

const MAX_CLIPBOARD: usize = 60_000;
/// Movement arriving later than this (beyond the usual network delay) is replayed as a glide.
const LATE_MS: f64 = 12.0;
/// Movement (points) of this computer's own mouse, within half a second, that takes control
/// back while the other computer is driving it (and brings this computer's keyboard back).
const TAKE_OVER_MOTION: f64 = 24.0;
/// In auto mode (no side configured) you have to push this far past the edge, so brushing
/// against it doesn't switch computers.
const AUTO_PUSH: f64 = 120.0;
/// Raw mouse delta (counts) required when pushing against a clipped edge with a known side.
#[cfg_attr(not(windows), allow(dead_code))]
const RAW_CLIPPED_PUSH: f64 = 12.0;
/// Maximum interval between consecutive `Ctrl+C` / `Cmd+C` taps to trigger file transfer.
const COPY_TAP_GAP: Duration = Duration::from_millis(500);
/// Minimum cooldown after triggering a clipboard file send before another can start.
const COPY_TRIGGER_COOLDOWN: Duration = Duration::from_millis(1500);

struct CopyTaps {
    count: u8,
    last_at: Instant,
    seq_before: Option<u64>,
    last_triggered: Instant,
}

impl CopyTaps {
    fn new(long_ago: Instant) -> Self {
        Self { count: 0, last_at: long_ago, seq_before: None, last_triggered: long_ago }
    }

    fn reset(&mut self) {
        self.count = 0;
        self.seq_before = None;
    }

    fn on_copy(&mut self, now: Instant, current_seq: impl FnOnce() -> Option<u64>) -> Option<Option<u64>> {
        if now.saturating_duration_since(self.last_triggered) < COPY_TRIGGER_COOLDOWN {
            self.reset();
            return None;
        }
        if self.count == 0 || now.saturating_duration_since(self.last_at) > COPY_TAP_GAP {
            self.count = 1;
            self.last_at = now;
            self.seq_before = current_seq();
            return None;
        }
        self.count += 1;
        self.last_at = now;
        if self.count >= 3 {
            let seq_before = self.seq_before.take();
            self.count = 0;
            self.last_triggered = now;
            return Some(seq_before);
        }
        None
    }
}

fn is_copy_mods(mods: keymap::Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        mods.meta && !mods.ctrl && !mods.alt && !mods.shift
    } else {
        mods.ctrl && !mods.meta && !mods.alt && !mods.shift
    }
}

struct Release {
    keys: Vec<u16>,
    buttons: Vec<Button>,
    pos: (f64, f64),
}

impl Release {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    fn run(self) {
        for hid in self.keys {
            platform::inject_key(hid, false);
        }
        for b in self.buttons {
            platform::inject_button(b, false, self.pos.0, self.pos.1);
        }
    }

    fn run_deferred(self) {
        if !self.is_empty() {
            platform::defer_release(self.keys, self.buttons, self.pos);
        }
    }
}

struct EnterEffect {
    home: Option<(f64, f64)>,
    release: Release,
    warp: Option<(f64, f64)>,
}

impl EnterEffect {
    fn run(self) {
        if let Some(p) = self.home {
            platform::grab_end(p.0, p.1, false);
        }
        self.release.run();
        if let Some(p) = self.warp {
            platform::warp(p.0, p.1);
        }
    }
}

fn take_injected(st: &mut State) -> Release {
    let (mods, keys): (Vec<u16>, Vec<u16>) =
        std::mem::take(&mut st.injected_keys).into_iter().partition(|&h| keymap::is_modifier(h));
    Release {
        keys: keys.into_iter().chain(mods).collect(),
        buttons: std::mem::take(&mut st.injected_buttons).into_iter().collect(),
        pos: st.cur,
    }
}

/// Input captured from this computer's own keyboard and mouse.
#[derive(Debug, Clone, Copy)]
pub enum LocalEvent {
    /// Position after the move, plus the raw delta.
    Move { x: f64, y: f64, dx: f64, dy: f64 },
    Button { button: Button, down: bool },
    Wheel { dx: f64, dy: f64 },
    Key { hid: u16, down: bool, mods: keymap::Modifiers },
}

pub struct Peer {
    pub name: String,
    pub os: Os,
    pub side_hint: Option<Side>,
    /// Its screens, in logical units.
    pub screens: Vec<Rect>,
    pub layout: Option<crate::config::Layout>,
    pub layout_time: u64,
}

struct State {
    peer: Option<Peer>,
    /// Where the other computer sits, from the arrangement (in this computer's units).
    placement: Option<geom::Placement>,
    /// `layout_time` last applied, and the last one that came from the other computer.
    layout_seen: u64,
    layout_synced: u64,
    /// Configured (or inferred) side of the other computer; `None` = auto (left or right).
    side: Option<Side>,
    /// The edge the current crossing went through, on this computer.
    active_side: Side,
    /// How far past the edge the user has pushed so far (auto mode).
    push: f64,
    /// Own-mouse movement while being controlled (see `TAKE_OVER_MOTION`).
    local_motion: f64,
    local_motion_at: Instant,
    local_buttons: HashSet<Button>,
    /// Keys currently held locally (controller side), so auto-repeats after crossing are ignored.
    local_keys: HashSet<u16>,
    /// Keys we are forwarding (controller side), to spot the escape hotkey.
    forwarded_keys: HashSet<u16>,
    /// The other computer was clicked last: our keyboard types there (see `claim_keyboard`).
    keys_to_peer: bool,
    /// Hotkey that toggles forwarding only the keyboard (`None` = disabled).
    keyboard_hotkey: Option<keymap::Hotkey>,
    /// Keyboard was pinned to the other computer via the hotkey (don't pull it back on mouse input).
    keyboard_pinned: bool,
    /// Hotkey trigger key is currently held down (suppresses auto-repeat).
    hotkey_down: bool,
    /// KeyUps to swallow locally after a hotkey or escape took control back.
    swallow_ups: HashSet<u16>,
    /// Whether `HID_C` is currently held locally (suppresses auto-repeat from counting as taps).
    copy_key_down: bool,
    /// Tracks consecutive `Ctrl+C` / `Cmd+C` taps for triggering clipboard file transfer.
    copy_taps: CopyTaps,
    /// Keys and buttons we injected (target side), released when control leaves.
    injected_keys: HashSet<u16>,
    injected_buttons: HashSet<Button>,
    cur: (f64, f64),
    last_switch: Instant,
    /// Last time the low-level mouse hook saw outward motion right at a crossing edge.
    ll_edge_at: Instant,
    /// Last time passive Raw Input accumulated push against a clipped crossing edge.
    raw_push_at: Instant,
    displays: Vec<Rect>,
    displays_at: Instant,
    last_clipboard: Option<String>,
}

/// Input from the other computer waiting to be replayed in order.
struct Replay {
    items: VecDeque<Msg>,
    /// The replay thread is applying an item right now.
    busy: bool,
}

/// Tracks the usual delay of movement messages, to tell when some arrive late.
struct Delay {
    min_cur: i64,
    min_prev: i64,
    window_start: Instant,
}

pub struct Core {
    cfg: RwLock<Config>,
    mode: AtomicU8,
    out: Sender<Msg>,
    file_trigger: Mutex<Option<Sender<Option<u64>>>>,
    st: Mutex<State>,
    start: Instant,
    delay: Mutex<Delay>,
    replay: Mutex<Replay>,
    replay_cv: Condvar,
}

impl Core {
    pub fn new(cfg: Config, out: Sender<Msg>) -> Core {
        let long_ago = Instant::now() - Duration::from_secs(60);
        let layout_seen = cfg.layout_time;
        let keyboard_hotkey = keymap::Hotkey::parse(&cfg.keyboard_hotkey);
        Core {
            cfg: RwLock::new(cfg),
            mode: AtomicU8::new(LOCAL),
            out,
            file_trigger: Mutex::new(None),
            start: Instant::now(),
            delay: Mutex::new(Delay { min_cur: i64::MAX, min_prev: i64::MAX, window_start: Instant::now() }),
            replay: Mutex::new(Replay { items: VecDeque::new(), busy: false }),
            replay_cv: Condvar::new(),
            st: Mutex::new(State {
                peer: None,
                placement: None,
                layout_seen,
                layout_synced: 0,
                side: None,
                active_side: Side::Right,
                push: 0.0,
                local_motion: 0.0,
                local_motion_at: long_ago,
                local_buttons: HashSet::new(),
                local_keys: HashSet::new(),
                forwarded_keys: HashSet::new(),
                keys_to_peer: false,
                keyboard_hotkey,
                keyboard_pinned: false,
                hotkey_down: false,
                swallow_ups: HashSet::new(),
                copy_key_down: false,
                copy_taps: CopyTaps::new(long_ago),
                injected_keys: HashSet::new(),
                injected_buttons: HashSet::new(),
                cur: (0.0, 0.0),
                last_switch: long_ago,
                ll_edge_at: long_ago,
                raw_push_at: long_ago,
                displays: Vec::new(),
                displays_at: long_ago,
                last_clipboard: None,
            }),
        }
    }

    pub fn is_remote(&self) -> bool {
        self.mode.load(Ordering::SeqCst) == REMOTE
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_local(&self) -> bool {
        self.mode.load(Ordering::SeqCst) == LOCAL
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // used by the AirDrop relay
    /// Whether the person is working on the other computer right now (`Some(true)`: this
    /// keyboard or mouse goes there), on this one (`Some(false)`: the other computer's input
    /// drives this one), or it isn't clear (`None`: each computer uses its own).
    pub fn using_peer(&self) -> Option<bool> {
        let st = self.st.lock().unwrap();
        match self.mode.load(Ordering::SeqCst) {
            REMOTE => Some(true),
            CONTROLLED => Some(false),
            _ if st.keys_to_peer => Some(true),
            _ => None,
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // used by the AirDrop relay
    /// The kind of computer on the other end, while connected.
    pub fn peer_os(&self) -> Option<Os> {
        self.st.lock().unwrap().peer.as_ref().map(|p| p.os)
    }

    pub fn set_file_trigger(&self, tx: Sender<Option<u64>>) {
        *self.file_trigger.lock().unwrap() = Some(tx);
    }

    pub fn clipboard_file_max_mb(&self) -> u64 {
        self.cfg.read().unwrap().clipboard_file_max_mb
    }

    pub fn clear_last_clipboard(&self) {
        self.st.lock().unwrap().last_clipboard = None;
    }

    fn trigger_file_send(&self, seq_before: Option<u64>) {
        if let Some(tx) = self.file_trigger.lock().unwrap().as_ref() {
            let _ = tx.send(seq_before);
        }
    }

    fn observe_copy_tap(
        &self,
        st: &mut State,
        hid: u16,
        down: bool,
        newly_pressed: bool,
        mods: keymap::Modifiers,
    ) -> Option<Option<u64>> {
        if !down {
            return None;
        }
        if st.peer.is_none() || self.cfg.read().unwrap().clipboard_file_max_mb == 0 {
            st.copy_taps.reset();
            return None;
        }
        if hid == keymap::HID_C {
            if !newly_pressed {
                return None;
            }
            if is_copy_mods(mods) {
                return st.copy_taps.on_copy(Instant::now(), platform::clipboard_seq);
            }
            st.copy_taps.reset();
            return None;
        }
        if !keymap::is_modifier(hid) {
            st.copy_taps.reset();
        }
        None
    }

    fn prepare_remote_key(&self, st: &mut State, hid: u16, down: bool) -> Option<(u16, Option<Option<u64>>)> {
        let hid = key_here(hid, self.cfg.read().unwrap().swap_ctrl_cmd, st.peer.as_ref().map(|p| p.os));
        let newly_pressed = if down {
            st.injected_keys.insert(hid)
        } else if !st.injected_keys.remove(&hid) {
            return None; // never pressed here (pressed before control arrived)
        } else {
            false
        };
        let mods = keymap::Modifiers::from_hids(&st.injected_keys);
        let trigger = self.observe_copy_tap(st, hid, down, newly_pressed, mods);
        Some((hid, trigger))
    }

    fn send(&self, m: Msg) {
        let _ = self.out.send(m);
    }

    /// Called from the platform's input hook. Returns true if the event must be swallowed.
    pub fn on_local_input(&self, ev: LocalEvent) -> bool {
        let mut st = self.st.lock().unwrap();
        if matches!(ev, LocalEvent::Key { down: true, .. }) {
            let needs_note = {
                let c = self.cfg.read().unwrap();
                c.auto_detect_keyboard && !c.has_keyboard
            };
            if needs_note {
                self.note_own_keyboard();
            }
        }
        match self.mode.load(Ordering::SeqCst) {
            REMOTE => {
                match ev {
                    // Movement travels in logical units (points), so each screen's scaling is respected.
                    LocalEvent::Move { dx, dy, .. } => {
                        let s = platform::pointer_scale();
                        let t = self.start.elapsed().as_micros() as u64;
                        self.send(Msg::Move { dx: dx / s, dy: dy / s, t })
                    }
                    LocalEvent::Button { button, down } => self.send(Msg::Button { button, down }),
                    LocalEvent::Wheel { dx, dy } => self.send(Msg::Wheel { dx, dy }),
                    LocalEvent::Key { hid, down, .. } => {
                        let send = if down {
                            if st.local_keys.contains(&hid) {
                                // Still held from before crossing over (auto-repeat): don't forward or claim it.
                                return true;
                            }
                            let newly_pressed = st.forwarded_keys.insert(hid);
                            !(keymap::is_modifier(hid) && !newly_pressed)
                        } else if st.local_keys.remove(&hid) || !st.forwarded_keys.remove(&hid) {
                            // Pressed before crossing over: let it come up here.
                            return false;
                        } else {
                            true
                        };
                        // Emergency hotkey: Ctrl+Alt+Esc (Control+Option+Esc on a Mac) brings the cursor home.
                        let k = &st.forwarded_keys;
                        if down
                            && hid == keymap::HID_ESCAPE
                            && k.iter().any(|h| keymap::is_ctrl(*h))
                            && k.iter().any(|h| keymap::is_alt(*h))
                        {
                            let p = self.escape_from_remote_locked(&mut st);
                            drop(st);
                            platform::grab_end(p.0, p.1, true);
                            return true;
                        }
                        if send {
                            self.send(Msg::Key { hid, down });
                        }
                    }
                }
                true
            }
            LOCAL => {
                match ev {
                    LocalEvent::Button { button, down } => {
                        if down {
                            st.local_buttons.insert(button);
                            self.claim_keyboard(&mut st);
                        } else {
                            st.local_buttons.remove(&button);
                        }
                    }
                    LocalEvent::Key { hid, down, mods } => {
                        if !down {
                            if hid == keymap::HID_C {
                                st.copy_key_down = false;
                            }
                            if st.keyboard_hotkey.is_some_and(|hk| hk.hid == hid) {
                                st.hotkey_down = false;
                            }
                            if st.swallow_ups.remove(&hid) {
                                return true;
                            }
                        } else {
                            if st.hotkey_down && st.keyboard_hotkey.is_some_and(|hk| hk.hid == hid) {
                                return true;
                            }
                            st.swallow_ups.remove(&hid);
                            let effective_mods = if st.keys_to_peer {
                                mods.union(keymap::Modifiers::from_hids(&st.forwarded_keys))
                            } else {
                                mods
                            };
                            if st.peer.is_some()
                                && st.keyboard_hotkey.is_some_and(|hk| hk.matches(hid, effective_mods))
                            {
                                st.hotkey_down = true;
                                st.swallow_ups.insert(hid);
                                st.copy_taps.reset();
                                if st.keys_to_peer {
                                    self.keyboard_home(&mut st);
                                } else {
                                    let release = take_injected(&mut st);
                                    st.keys_to_peer = true;
                                    st.keyboard_pinned = true;
                                    st.local_motion = 0.0;
                                    reconcile_local_keys(&mut st);
                                    let name = st.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                                    info!("Keyboard → {name} (hotkey)");
                                    drop(st);
                                    release.run_deferred();
                                    self.share_clipboard();
                                }
                                return true;
                            }
                        }
                        if st.keys_to_peer {
                            let send = if down {
                                if st.local_keys.contains(&hid) {
                                    return true;
                                }
                                let newly_pressed = st.forwarded_keys.insert(hid);
                                !(keymap::is_modifier(hid) && !newly_pressed)
                            } else if st.local_keys.remove(&hid) || !st.forwarded_keys.remove(&hid) {
                                // Pressed before the keyboard moved over: let it come up here.
                                return false;
                            } else {
                                true
                            };
                            // The escape hotkey also brings the keyboard home.
                            let k = &st.forwarded_keys;
                            if down
                                && hid == keymap::HID_ESCAPE
                                && k.iter().any(|h| keymap::is_ctrl(*h))
                                && k.iter().any(|h| keymap::is_alt(*h))
                            {
                                self.keyboard_home(&mut st);
                                return true;
                            }
                            if send {
                                self.send(Msg::Key { hid, down });
                            }
                            return true;
                        }
                        if down {
                            st.local_keys.insert(hid);
                        } else {
                            st.local_keys.remove(&hid);
                        }
                        let newly_pressed = if hid == keymap::HID_C {
                            if down { !std::mem::replace(&mut st.copy_key_down, true) } else { false }
                        } else {
                            down
                        };
                        if let Some(seq_before) = self.observe_copy_tap(&mut st, hid, down, newly_pressed, mods) {
                            drop(st);
                            self.trigger_file_send(seq_before);
                        }
                    }
                    LocalEvent::Move { x, y, dx, dy } => {
                        // Using this computer's own mouse again brings its keyboard back too.
                        if st.keys_to_peer && !st.keyboard_pinned && deliberate_motion(&mut st, dx, dy) {
                            self.keyboard_home(&mut st);
                        }
                        if !st.local_buttons.is_empty() && !platform::any_mouse_button_down() {
                            st.local_buttons.clear();
                        }
                        if st.peer.is_none()
                            || !st.local_buttons.is_empty()
                            || st.last_switch.elapsed() < Duration::from_millis(300)
                        {
                            st.push = 0.0;
                            return false;
                        }
                        let ds = self.displays(&mut st);
                        let clip = platform::cursor_clip();
                        let placement = st.placement;
                        let candidates = match (placement, st.side) {
                            (Some(p), _) => vec![p.side],
                            (None, Some(s)) => vec![s],
                            (None, None) => vec![Side::Left, Side::Right],
                        };
                        let outward = |side: Side| match side {
                            Side::Left => -dx,
                            Side::Right => dx,
                            Side::Top => -dy,
                            Side::Bottom => dy,
                        };
                        // On Windows the hook may report positions already clamped to the screen, so a
                        // push against the edge can show up as a move of zero. Sliding along the edge
                        // (dy != 0) is not a push.
                        let clamped_push = cfg!(windows) && dx == 0.0 && dy == 0.0;
                        // With an arrangement, only the stretch of edge that touches the other
                        // computer's screen leads there.
                        let touches = |s: Side| placement.is_none_or(|p| p.contains(geom::along(x, y, s)));
                        let at_candidate = |s: Side| geom::at_edge_with_clip(&ds, clip, x, y, s) && touches(s);
                        let hit = candidates.iter().copied().find(|&s| {
                            (outward(s) > 0.0 || clamped_push) && at_candidate(s)
                        });
                        let Some(side) = hit else {
                            // Keep raw push accumulated between WM_INPUT packets when a clamped
                            // edge move carries tiny parallel jitter (e.g. dx == 0, dy == 1).
                            if !(cfg!(windows) && candidates.iter().copied().any(|s| outward(s) >= 0.0 && at_candidate(s))) {
                                st.push = 0.0;
                            }
                            return false;
                        };
                        if outward(side) > 0.0 {
                            st.ll_edge_at = Instant::now();
                        }
                        st.push += if clamped_push { 8.0 } else { outward(side) };
                        if placement.is_none() && st.side.is_none() && st.push < AUTO_PUSH {
                            return false;
                        }
                        let (ratio, release) = self.enter_remote_locked(&mut st, &ds, x, y, side);
                        drop(st);
                        release.run_deferred();
                        platform::grab_begin();
                        self.send(Msg::Enter { ratio, side });
                        self.share_clipboard();
                        return true;
                    }
                    _ => {}
                }
                false
            }
            _ => {
                if let LocalEvent::Key { hid, down, .. } = ev {
                    if down {
                        st.local_keys.insert(hid);
                    } else {
                        st.local_keys.remove(&hid);
                    }
                }
                // Being controlled, and someone uses this computer's own mouse or keyboard: they
                // want it back. Hand control home (the other computer's pointer returns to its
                // edge), so from here they can also cross over with this mouse. Small jitters
                // of the mouse don't count.
                let allow_key_takeover = {
                    let c = self.cfg.read().unwrap();
                    c.has_keyboard || c.auto_detect_keyboard
                };
                let take_over = match ev {
                    LocalEvent::Move { x, y, dx, dy } => {
                        st.cur = (x, y);
                        deliberate_motion(&mut st, dx, dy)
                    }
                    LocalEvent::Button { down: true, .. } => true,
                    LocalEvent::Key { down: true, .. } => allow_key_takeover,
                    _ => false,
                };
                if take_over {
                    let ds = self.displays(&mut st);
                    let ratio = geom::ratio_on_side(&ds, st.cur.0, st.cur.1, st.active_side);
                    let release = take_injected(&mut st);
                    self.mode.store(LOCAL, Ordering::SeqCst);
                    st.last_switch = Instant::now();
                    st.local_motion = 0.0;
                    self.send(Msg::Leave { ratio });
                    // Clicking or typing here (or trackpad movement on a keyboardless computer)
                    // also brings the other computer's keyboard here.
                    let keyboardless = !self.cfg.read().unwrap().has_keyboard;
                    if keyboardless || matches!(ev, LocalEvent::Button { .. } | LocalEvent::Key { .. }) {
                        self.claim_keyboard(&mut st);
                    }
                    let trigger = match ev {
                        LocalEvent::Move { .. } => "mouse move",
                        LocalEvent::Button { .. } => "mouse click",
                        LocalEvent::Key { .. } => "key",
                        LocalEvent::Wheel { .. } => "wheel",
                    };
                    let name = st.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                    info!("Using this computer's own {trigger}: taking control back from {name}");
                    drop(st);
                    release.run_deferred();
                    self.share_clipboard();
                }
                // Either way the event goes through as usual.
                false
            }
        }
    }

    /// A message from the other computer.
    ///
    /// Wi-Fi sometimes holds packets back and then delivers a burst (on Macs, AWDL takes the radio
    /// away for ~85 ms twice a second). Applied at once, a burst makes the pointer jump; instead,
    /// late movement (and anything queued behind it, so clicks land in the right place) is
    /// replayed by `replay_loop` at double speed. On-time input is applied immediately.
    pub fn on_remote(&self, msg: Msg) {
        if matches!(
            msg,
            Msg::Move { .. }
                | Msg::Button { .. }
                | Msg::Wheel { .. }
                | Msg::Key { .. }
                | Msg::Enter { .. }
                | Msg::Leave { .. }
                | Msg::Focus
        ) {
            let late = match &msg {
                Msg::Move { t, .. } => self.lateness_ms(*t) > LATE_MS,
                _ => false,
            };
            let mut q = self.replay.lock().unwrap();
            if late || q.busy || !q.items.is_empty() {
                q.items.push_back(msg);
                self.replay_cv.notify_one();
                return;
            }
        }
        self.apply(msg);
    }

    /// How late (ms) a movement sent at `t` (sender clock) is, compared to the usual delay.
    fn lateness_ms(&self, t: u64) -> f64 {
        let d = self.start.elapsed().as_micros() as i64 - t as i64;
        let mut dl = self.delay.lock().unwrap();
        // Keep the minimum over the last 3-6 s, so the baseline follows slow changes.
        if dl.window_start.elapsed() > Duration::from_secs(3) {
            dl.min_prev = dl.min_cur;
            dl.min_cur = i64::MAX;
            dl.window_start = Instant::now();
        }
        dl.min_cur = dl.min_cur.min(d);
        let base = dl.min_cur.min(dl.min_prev);
        (d - base) as f64 / 1000.0
    }

    /// Replays late input in order: movement at double its original pace, everything else at once.
    pub fn replay_loop(&self) {
        loop {
            let msg = {
                let mut q = self.replay.lock().unwrap();
                q.busy = false;
                while q.items.is_empty() {
                    q = self.replay_cv.wait(q).unwrap();
                }
                q.busy = true;
                q.items.pop_front().unwrap()
            };
            let sent_at = match &msg {
                Msg::Move { t, .. } => Some(*t),
                _ => None,
            };
            self.apply(msg);
            if let Some(t) = sent_at {
                let next = match self.replay.lock().unwrap().items.front() {
                    Some(Msg::Move { t: t2, .. }) => Some(*t2),
                    _ => None,
                };
                if let Some(t2) = next {
                    let gap = Duration::from_micros(t2.saturating_sub(t) / 2).min(Duration::from_millis(8));
                    std::thread::sleep(gap);
                }
            }
        }
    }

    fn apply(&self, msg: Msg) {
        let asleep = matches!(msg, Msg::Enter { .. }) && platform::displays_asleep();
        let mut st = self.st.lock().unwrap();
        let mode = self.mode.load(Ordering::SeqCst);
        match msg {
            Msg::Enter { ratio, side: their_side } => {
                let effect = self.handle_enter(&mut st, mode, ratio, their_side, asleep);
                drop(st);
                effect.run();
            }
            Msg::Leave { ratio } => match mode {
                REMOTE => {
                    let p = self.come_home_state(&mut st, Some(ratio));
                    drop(st);
                    platform::grab_end(p.0, p.1, false);
                    info!("Back on this computer");
                }
                CONTROLLED => {
                    // The controller used its escape hotkey.
                    let release = take_injected(&mut st);
                    self.mode.store(LOCAL, Ordering::SeqCst);
                    drop(st);
                    release.run();
                }
                _ => {}
            },
            Msg::Move { dx, dy, .. } if mode == CONTROLLED => {
                let side = st.active_side;
                let k = self.cfg.read().unwrap().mouse_speed * platform::pointer_scale();
                let (dx, dy) = (dx * k, dy * k);
                let ds = self.displays(&mut st);
                let cur = st.cur;
                let p = (cur.0 + dx, cur.1 + dy);
                // Leave only where the screens touch in the arrangement (always allow leaving if no
                // display geometry is available, so the cursor cannot get trapped).
                let touches = ds.is_empty()
                    || st.placement.is_none_or(|pl| pl.side != side || pl.contains(geom::along(cur.0, cur.1, side)));
                let step = match geom::step(&ds, cur, p, side) {
                    None if !touches => Some(geom::clamp_near(&ds, cur, p)),
                    s => s,
                };
                // Don't hand back mid-drag; the drag would be cut in half.
                match step {
                    None if st.injected_buttons.is_empty() => {
                        let ratio = geom::ratio_on_side(&ds, cur.0, cur.1, side);
                        let release = take_injected(&mut st);
                        self.mode.store(LOCAL, Ordering::SeqCst);
                        st.last_switch = Instant::now();
                        st.local_buttons.clear();
                        self.send(Msg::Leave { ratio });
                        let name = st.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                        info!("→ back to {name}");
                        drop(st);
                        release.run();
                        self.share_clipboard();
                    }
                    next => {
                        let next = next.unwrap_or(cur);
                        st.cur = next;
                        drop(st);
                        platform::inject_move(next.0, next.1, dx, dy);
                    }
                }
            }
            Msg::Button { button, down } if mode == CONTROLLED => {
                if down {
                    st.injected_buttons.insert(button);
                } else {
                    st.injected_buttons.remove(&button);
                }
                let cur = st.cur;
                drop(st);
                platform::inject_button(button, down, cur.0, cur.1);
            }
            Msg::Wheel { dx, dy } if mode == CONTROLLED => {
                drop(st);
                let s = self.cfg.read().unwrap().scroll_speed;
                platform::inject_wheel(dx * s, dy * s);
            }
            Msg::Key { hid, down } if mode == CONTROLLED || mode == LOCAL => {
                let prepared = self.prepare_remote_key(&mut st, hid, down);
                drop(st);
                if let Some((hid, trigger)) = prepared {
                    platform::inject_key(hid, down);
                    if let Some(seq_before) = trigger {
                        self.trigger_file_send(seq_before);
                    }
                }
            }
            // MagicInput 0.4 announced its trial status; there's no trial anymore.
            Msg::Access { .. } => {}
            // The other computer was clicked: our keyboard types there now.
            Msg::Focus if mode == LOCAL && !st.keyboard_pinned => {
                let release = take_injected(&mut st);
                let was_to_peer = st.keys_to_peer;
                st.local_motion = 0.0;
                st.keys_to_peer = self.cfg.read().unwrap().keyboard_follows_click;
                if st.keys_to_peer {
                    reconcile_local_keys(&mut st);
                    if !was_to_peer {
                        let name = st.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                        info!("Keyboard → {name} (it was clicked last)");
                    }
                }
                drop(st);
                release.run();
            }
            Msg::Layout { layout, time } => {
                if time > self.cfg.read().unwrap().layout_time {
                    st.layout_synced = time;
                    save_layout(layout, time);
                }
            }
            Msg::Clipboard { text } => {
                if self.cfg.read().unwrap().clipboard {
                    st.last_clipboard = Some(text.clone());
                    drop(st);
                    std::thread::spawn(move || {
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            let _ = cb.set_text(text);
                        }
                    });
                }
            }
            _ => {}
        }
    }

    pub fn on_connect(&self, peer: Peer) {
        // New peer clock: start the delay baseline over.
        *self.delay.lock().unwrap() = Delay { min_cur: i64::MAX, min_prev: i64::MAX, window_start: Instant::now() };
        let mut st = self.st.lock().unwrap();
        st.side = self.cfg.read().unwrap().peer_side.or(peer.side_hint.map(Side::opposite));
        // Both computers keep the most recent arrangement.
        let (mine, my_time) = {
            let c = self.cfg.read().unwrap();
            (c.layout.clone(), c.layout_time)
        };
        if peer.layout_time > my_time {
            st.layout_synced = peer.layout_time;
            save_layout(peer.layout.clone(), peer.layout_time);
        } else if my_time > peer.layout_time {
            self.send(Msg::Layout { layout: mine, time: my_time });
        }
        info!("Connected to {} ({:?})", peer.name, peer.os);
        match st.side {
            Some(s) => info!(
                "Push the pointer off the {} edge of this screen to reach {}",
                format!("{s:?}").to_lowercase(),
                peer.name
            ),
            None => info!(
                "Push firmly past the left or right edge of the screen to reach {}",
                peer.name
            ),
        }
        st.peer = Some(peer);
        self.update_placement(&mut st);
    }

    /// Apply settings changed while running (from the settings window).
    pub fn reload(&self, cfg: Config) {
        let side = cfg.peer_side;
        let (layout, time) = (cfg.layout.clone(), cfg.layout_time);
        let hotkey = keymap::Hotkey::parse(&cfg.keyboard_hotkey);
        let follows = cfg.keyboard_follows_click;
        *self.cfg.write().unwrap() = cfg;
        let mut st = self.st.lock().unwrap();
        let hotkey_changed = st.keyboard_hotkey != hotkey;
        st.keyboard_hotkey = hotkey;
        if hotkey_changed {
            st.hotkey_down = false;
            if st.keyboard_pinned {
                self.keyboard_home(&mut st);
            }
        }
        if !follows {
            if st.keys_to_peer && !st.keyboard_pinned {
                self.keyboard_home(&mut st);
            }
        }
        if st.peer.is_some() {
            let hint = st.peer.as_ref().and_then(|p| p.side_hint);
            st.side = side.or(hint.map(Side::opposite));
        }
        // Arranged here: tell the other computer (unless it came from there).
        if time != st.layout_seen {
            st.layout_seen = time;
            if time != st.layout_synced && st.peer.is_some() {
                self.send(Msg::Layout { layout, time });
            }
        }
        self.update_placement(&mut st);
    }

    /// Called from the passive Windows Raw Input listener when a physical mouse moves.
    /// Catches outward pushes against a game's `ClipCursor` edge even when `WH_MOUSE_LL`
    /// coordinates stay clamped with small parallel jitter.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn on_raw_edge_push(&self, x: f64, y: f64, dx: f64, dy: f64) -> bool {
        let Some((ratio, side, release)) =
            self.handle_raw_edge_push(x, y, dx, dy, platform::cursor_clip(), Instant::now())
        else {
            return false;
        };
        release.run_deferred();
        platform::grab_begin();
        self.send(Msg::Enter { ratio, side });
        self.share_clipboard();
        true
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn handle_raw_edge_push(
        &self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        clip: Option<Rect>,
        now: Instant,
    ) -> Option<(f64, Side, Release)> {
        if self.mode.load(Ordering::SeqCst) != LOCAL {
            return None;
        }
        let mut st = self.st.lock().unwrap();
        if self.mode.load(Ordering::SeqCst) != LOCAL {
            return None;
        }
        if !st.local_buttons.is_empty() && !platform::any_mouse_button_down() {
            st.local_buttons.clear();
        }
        if st.peer.is_none()
            || !st.local_buttons.is_empty()
            || now.saturating_duration_since(st.last_switch) < Duration::from_millis(300)
        {
            st.push = 0.0;
            return None;
        }
        // Normal desktop WH_MOUSE_LL already saw unclamped outward motion; avoid double-counting.
        if now.saturating_duration_since(st.ll_edge_at) < Duration::from_millis(50) {
            return None;
        }
        let ds = self.displays(&mut st);
        let placement = st.placement;
        let candidates = match (placement, st.side) {
            (Some(p), _) => vec![p.side],
            (None, Some(s)) => vec![s],
            (None, None) => vec![Side::Left, Side::Right],
        };
        let touches = |s: Side| placement.is_none_or(|p| p.contains(geom::along(x, y, s)));
        let Some(side) = candidates
            .into_iter()
            .find(|&s| geom::at_edge_with_clip(&ds, clip, x, y, s) && touches(s))
        else {
            st.push = 0.0;
            return None;
        };
        if now.saturating_duration_since(st.raw_push_at) > Duration::from_millis(250) {
            st.push = 0.0;
        }
        let (out, along) = match side {
            Side::Left => (-dx, dy.abs()),
            Side::Right => (dx, dy.abs()),
            Side::Top => (-dy, dx.abs()),
            Side::Bottom => (dy, dx.abs()),
        };
        if out <= 0.0 || out < along {
            if out < 0.0 || along > out * 2.0 {
                st.push = 0.0;
            }
            return None;
        }
        st.raw_push_at = now;
        st.push += out;
        let threshold = if placement.is_none() && st.side.is_none() { AUTO_PUSH } else { RAW_CLIPPED_PUSH };
        if st.push < threshold {
            return None;
        }
        let (ratio, release) = self.enter_remote_locked(&mut st, &ds, x, y, side);
        Some((ratio, side, release))
    }

    fn enter_remote_locked(&self, st: &mut State, ds: &[Rect], x: f64, y: f64, side: Side) -> (f64, Release) {
        let ratio = match st.placement {
            Some(p) => ((geom::along(x, y, side) - p.offset) / p.length).clamp(0.0, 1.0),
            None => geom::ratio_on_side(ds, x, y, side),
        };
        if st.keys_to_peer && !st.forwarded_keys.is_empty() {
            self.keyboard_home(st);
        }
        reconcile_local_keys(st);
        self.mode.store(REMOTE, Ordering::SeqCst);
        st.push = 0.0;
        st.local_buttons.clear();
        st.keys_to_peer = false;
        st.keyboard_pinned = false;
        st.hotkey_down = false;
        st.swallow_ups.clear();
        st.copy_key_down = false;
        st.copy_taps.reset();
        let release = take_injected(st);
        st.active_side = side;
        st.last_switch = Instant::now();
        st.forwarded_keys.clear();
        let name = st.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default();
        info!("→ controlling {name} (via the {} edge)", format!("{side:?}").to_lowercase());
        (ratio, release)
    }

    /// Where the other computer sits, in this computer's (native) coordinates.
    fn update_placement(&self, st: &mut State) {
        let cfg = self.cfg.read().unwrap();
        st.placement = cfg.layout.as_ref().and_then(|l| {
            let peer = st.peer.as_ref().map(|p| p.screens.as_slice()).unwrap_or_default();
            let p = l.placement_here(&cfg.id, &platform::logical_displays(), peer)?;
            Some(p.scaled(platform::pointer_scale()))
        });
        if let Some(p) = st.placement {
            st.side = Some(p.side);
        }
    }

    /// Snapshot for the settings window.
    pub fn status(&self) -> crate::status::Status {
        let license = license::verify(&self.cfg.read().unwrap().license).map(|l| l.plan);
        let st = self.st.lock().unwrap();
        let mode = self.mode.load(Ordering::SeqCst);
        crate::status::Status {
            peer: st.peer.as_ref().map(|p| p.name.clone()),
            peer_os: st.peer.as_ref().map(|p| format!("{:?}", p.os)),
            side: st.side.map(|s| format!("{s:?}").to_lowercase()),
            controlling: mode == REMOTE,
            controlled: mode == CONTROLLED,
            keyboard_to_peer: st.keys_to_peer,
            license,
            screens: platform::logical_displays(),
            peer_screens: st.peer.as_ref().map(|p| p.screens.clone()).unwrap_or_default(),
            ..Default::default()
        }
    }

    pub fn on_disconnect(&self) {
        self.replay.lock().unwrap().items.clear();
        let mut st = self.st.lock().unwrap();
        st.keys_to_peer = false;
        st.keyboard_pinned = false;
        st.hotkey_down = false;
        st.swallow_ups.clear();
        st.copy_key_down = false;
        st.copy_taps.reset();
        st.forwarded_keys.clear();
        let (home, release) = match self.mode.load(Ordering::SeqCst) {
            REMOTE => (Some(self.come_home_state(&mut st, None)), None),
            CONTROLLED => {
                let release = take_injected(&mut st);
                self.mode.store(LOCAL, Ordering::SeqCst);
                (None, Some(release))
            }
            // Keys the other computer was typing here.
            _ => (None, Some(take_injected(&mut st))),
        };
        let peer_name = st.peer.take().map(|p| p.name);
        drop(st);
        if let Some(p) = home {
            platform::grab_end(p.0, p.1, true);
        }
        if let Some(r) = release {
            r.run();
        }
        if let Some(name) = peer_name {
            warn!("Disconnected from {name}");
        }
    }

    fn come_home_pos(&self, st: &mut State, ratio: Option<f64>) -> (f64, f64) {
        let ds = self.displays(st);
        match ratio {
            Some(ratio) => match st.placement {
                Some(pl) if pl.side == st.active_side => {
                    geom::entry_point_at(&ds, pl.side, pl.offset + ratio * pl.length, 2.0)
                }
                _ => geom::entry_point(&ds, st.active_side, ratio, 2.0),
            },
            None => geom::center(&ds),
        }
    }

    /// Controller side: stop forwarding and compute where the cursor should return on this computer.
    fn come_home_state(&self, st: &mut State, ratio: Option<f64>) -> (f64, f64) {
        let p = self.come_home_pos(st, ratio);
        self.release_forwarded_locked(st);
        self.mode.store(LOCAL, Ordering::SeqCst);
        st.last_switch = Instant::now();
        st.local_buttons.clear();
        st.push = 0.0;
        st.keys_to_peer = false;
        st.keyboard_pinned = false;
        st.hotkey_down = false;
        st.swallow_ups.clear();
        st.copy_key_down = false;
        st.copy_taps.reset();
        p
    }

    fn escape_from_remote_locked(&self, st: &mut State) -> (f64, f64) {
        info!("Escape hotkey: taking control back");
        let swallow: Vec<u16> = st.forwarded_keys.iter().copied().collect();
        self.release_forwarded_locked(st);
        self.send(Msg::Leave { ratio: 0.5 }); // tells the target to let go
        let p = self.come_home_state(st, None);
        st.swallow_ups.extend(swallow);
        p
    }

    /// This computer was clicked with its own mouse or trackpad: from now on the other computer's
    /// keyboard types here too, until it is clicked itself ("the keyboard follows the click").
    /// Not when this computer has a keyboard of its own: then a click here means working here
    /// with that keyboard, and the other computer's keyboard stays where it is.
    fn claim_keyboard(&self, st: &mut State) {
        let (follows, has_kb) = {
            let c = self.cfg.read().unwrap();
            (c.keyboard_follows_click, c.has_keyboard)
        };
        if st.peer.is_none() || st.keyboard_pinned || !follows {
            return;
        }
        if st.keys_to_peer {
            self.keyboard_home(st);
        }
        if !has_kb {
            self.send(Msg::Focus);
        }
    }

    /// A key was pressed on this computer's own keyboard for the first time: remember it, so
    /// clicking here keeps each keyboard on its own computer from now on.
    fn note_own_keyboard(&self) {
        self.cfg.write().unwrap().has_keyboard = true;
        info!("This computer has its own keyboard: clicking here won't borrow the other one's");
        #[cfg(not(test))]
        std::thread::spawn(|| {
            let mut c = Config::load();
            c.has_keyboard = true;
            c.save();
        });
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    /// Release all keys we told the other computer were held (e.g. if the input tap was reset).
    pub fn release_forwarded(&self) {
        let mut st = self.st.lock().unwrap();
        if !st.forwarded_keys.is_empty() {
            self.release_forwarded_locked(&mut st);
        }
    }

    fn release_forwarded_locked(&self, st: &mut State) {
        let (mods, keys): (Vec<u16>, Vec<u16>) =
            std::mem::take(&mut st.forwarded_keys).into_iter().partition(|&h| keymap::is_modifier(h));
        for h in keys.into_iter().chain(mods) {
            self.send(Msg::Key { hid: h, down: false });
        }
    }

    /// Stop sending our keyboard to the other computer (releasing any keys held there).
    fn keyboard_home(&self, st: &mut State) {
        st.swallow_ups.extend(st.forwarded_keys.iter().copied());
        self.release_forwarded_locked(st);
        st.keys_to_peer = false;
        st.keyboard_pinned = false;
        st.copy_taps.reset();
        info!("Keyboard back on this computer");
    }

    fn displays(&self, st: &mut State) -> Vec<Rect> {
        if st.displays_at.elapsed() > Duration::from_secs(2) {
            let fresh = platform::displays();
            // Keep the last known geometry if all displays temporarily vanish (e.g. display sleep).
            if !fresh.is_empty() {
                let changed = st.displays != fresh;
                st.displays = fresh;
                if changed {
                    self.update_placement(st);
                }
            }
            st.displays_at = Instant::now();
        }
        st.displays.clone()
    }

    fn handle_enter(&self, st: &mut State, mode: u8, ratio: f64, their_side: Side, displays_asleep: bool) -> EnterEffect {
        let home = if mode == REMOTE {
            // Both pushed at once; let theirs win and give ours back.
            self.release_forwarded_locked(st);
            Some(self.come_home_state(st, Some(0.5)))
        } else {
            None
        };
        let release = take_injected(st);
        if st.keys_to_peer {
            self.keyboard_home(st);
        }
        st.local_buttons.clear();
        st.local_motion = 0.0;
        st.keyboard_pinned = false;
        st.hotkey_down = false;
        st.swallow_ups.clear();
        st.copy_key_down = false;
        st.copy_taps.reset();
        if displays_asleep {
            self.mode.store(LOCAL, Ordering::SeqCst);
            st.last_switch = Instant::now();
            self.send(Msg::Leave { ratio });
            info!("Ignoring enter while displays are asleep");
            return EnterEffect { home, release, warp: None };
        }
        // Leaving their right edge means arriving at our left edge.
        let side = their_side.opposite();
        st.active_side = side;
        let ds = self.displays(st);
        let p = geom::entry_point(&ds, side, ratio, 1.0);
        st.cur = p;
        st.last_switch = Instant::now();
        st.push = 0.0;
        self.mode.store(CONTROLLED, Ordering::SeqCst);
        let name = st.peer.as_ref().map(|p| p.name.clone()).unwrap_or_default();
        info!("← {name} is controlling this computer");
        EnterEffect { home, release, warp: Some(p) }
    }

    /// Send our clipboard text to the other computer if it changed. Runs off the input thread
    /// because reading the clipboard can block.
    fn share_clipboard(&self) {
        if !self.cfg.read().unwrap().clipboard {
            return;
        }
        let Some(core) = platform::try_core() else { return };
        std::thread::spawn(move || {
            // When the clipboard holds files (e.g. received from the peer, or copied on macOS where
            // Finder also puts the filename as text), don't overwrite the peer's clipboard with text.
            if platform::clipboard_files().is_some() {
                return;
            }
            let Ok(mut cb) = arboard::Clipboard::new() else { return };
            let Ok(text) = cb.get_text() else { return };
            if text.is_empty() || text.len() > MAX_CLIPBOARD {
                return;
            }
            let mut st = core.st.lock().unwrap();
            if st.last_clipboard.as_deref() != Some(text.as_str()) {
                st.last_clipboard = Some(text.clone());
                core.send(Msg::Clipboard { text });
            }
        });
    }
}

/// Store an arrangement that came from the other computer; the config watcher applies it.
fn save_layout(layout: Option<crate::config::Layout>, time: u64) {
    let mut c = Config::load();
    c.layout = layout;
    c.layout_time = time;
    c.save();
}

/// A key from the other computer, as this one types it: Ctrl and Cmd/Win swap between a Mac and
/// a PC (if turned on), so each side's shortcuts do the native thing. Two Macs (or two PCs)
/// already share the same shortcuts, so their keys pass through unchanged.
fn key_here(hid: u16, swap_ctrl_cmd: bool, peer_os: Option<Os>) -> u16 {
    match peer_os {
        Some(os) if swap_ctrl_cmd && os != Os::current() => keymap::swap_ctrl_gui(hid),
        _ => hid,
    }
}

/// Reconcile `local_keys` against the OS key state so stale entries are pruned and modifiers
/// already held across a transition (even if their initial press was missed) are tracked.
fn reconcile_local_keys_with(st: &mut State, is_key_down: impl Fn(u16) -> Option<bool>) {
    st.local_keys.retain(|&hid| is_key_down(hid) != Some(false));
    for hid in 0xE0..=0xE7 {
        if !st.forwarded_keys.contains(&hid)
            && !st.swallow_ups.contains(&hid)
            && is_key_down(hid) == Some(true)
        {
            st.local_keys.insert(hid);
        }
    }
}

fn reconcile_local_keys(st: &mut State) {
    #[cfg(not(test))]
    reconcile_local_keys_with(st, platform::is_key_down);
    #[cfg(test)]
    let _ = st;
}

/// This computer's own mouse moved on purpose (`TAKE_OVER_MOTION` within half a second), not
/// just a twitch.
fn deliberate_motion(st: &mut State, dx: f64, dy: f64) -> bool {
    if st.local_motion_at.elapsed() > Duration::from_millis(500) {
        st.local_motion = 0.0;
    }
    st.local_motion += dx.abs() + dy.abs();
    st.local_motion_at = Instant::now();
    st.local_motion > TAKE_OVER_MOTION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected(has_keyboard: bool) -> (Core, crossbeam_channel::Receiver<Msg>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let core = Core::new(Config { has_keyboard, ..Config::default() }, tx);
        core.on_connect(Peer { name: "PC".into(), os: Os::Windows, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        (core, rx)
    }

    fn connected_with_hotkey(hotkey: &str, follows_click: bool) -> (Core, crossbeam_channel::Receiver<Msg>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let core = Core::new(
            Config {
                has_keyboard: true,
                keyboard_follows_click: follows_click,
                keyboard_hotkey: hotkey.into(),
                clipboard: false,
                ..Config::default()
            },
            tx,
        );
        core.on_connect(Peer { name: "Mac".into(), os: Os::Mac, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        (core, rx)
    }

    fn key(hid: u16, down: bool) -> LocalEvent {
        LocalEvent::Key { hid, down, mods: keymap::Modifiers::NONE }
    }

    #[test]
    fn keys_swap_ctrl_and_cmd_only_between_a_mac_and_a_pc() {
        let cmd = 0xE3; // left Cmd / Win (HID)
        let other = if Os::current() == Os::Mac { Os::Windows } else { Os::Mac };
        assert_ne!(key_here(cmd, true, Some(other)), cmd);
        assert_eq!(key_here(cmd, false, Some(other)), cmd, "swap turned off");
        assert_eq!(key_here(cmd, true, Some(Os::current())), cmd, "same kind of computer on both ends");
    }

    #[test]
    fn the_peer_os_is_known_while_connected() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let core = Core::new(Config::default(), tx);
        assert_eq!(core.peer_os(), None);
        core.on_connect(Peer { name: "Studio".into(), os: Os::Mac, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        assert_eq!(core.peer_os(), Some(Os::Mac));
    }

    #[test]
    fn a_click_borrows_the_other_keyboard_only_without_one_here() {
        let (core, rx) = connected(false);
        core.on_local_input(LocalEvent::Button { button: Button::Left, down: true });
        assert!(matches!(rx.try_recv(), Ok(Msg::Focus)));

        let (core, rx) = connected(true);
        core.on_local_input(LocalEvent::Button { button: Button::Left, down: true });
        assert!(rx.try_recv().is_err(), "each keyboard stays on its own computer");
    }

    #[test]
    fn remote_does_not_swallow_keyup_from_before_crossing() {
        let (core, rx) = connected(true);
        core.mode.store(REMOTE, Ordering::SeqCst);
        let swallowed = core.on_local_input(key(0xE0, false));
        assert!(!swallowed, "KeyUp for a key pressed before crossing must reach the local OS");
        assert!(rx.try_recv().is_err(), "must not forward spurious KeyUp to peer");
    }

    #[test]
    fn remote_dedups_modifier_auto_repeat_and_releases() {
        let (core, rx) = connected(true);
        core.mode.store(REMOTE, Ordering::SeqCst);
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE0, false)));
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(msgs, vec![Msg::Key { hid: 0xE0, down: true }, Msg::Key { hid: 0xE0, down: false }]);
    }

    #[test]
    fn release_forwarded_clears_stuck_modifiers() {
        let (core, rx) = connected(true);
        core.mode.store(REMOTE, Ordering::SeqCst);
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE2, true)));
        while rx.try_recv().is_ok() {}
        core.release_forwarded();
        let mut released: Vec<u16> = rx
            .try_iter()
            .filter_map(|m| match m {
                Msg::Key { hid, down: false } => Some(hid),
                _ => None,
            })
            .collect();
        released.sort();
        assert_eq!(released, vec![0xE0, 0xE2]);
        assert!(!core.on_local_input(key(0xE0, false)));
    }

    #[test]
    fn on_remote_orders_leave_behind_queued_key_events() {
        let (core, _rx) = connected(true);
        core.replay.lock().unwrap().busy = true;
        core.on_remote(Msg::Key { hid: 0xE0, down: false });
        core.on_remote(Msg::Leave { ratio: 0.5 });
        let items: Vec<Msg> = core.replay.lock().unwrap().items.iter().cloned().collect();
        assert_eq!(items, vec![Msg::Key { hid: 0xE0, down: false }, Msg::Leave { ratio: 0.5 }]);
    }

    #[test]
    fn controlled_can_leave_with_empty_displays_and_offset_placement() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let core = Core::new(Config { clipboard: false, ..Config::default() }, tx);
        core.on_connect(Peer { name: "PC".into(), os: Os::Windows, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        {
            let mut st = core.st.lock().unwrap();
            st.displays.clear();
            st.displays_at = Instant::now();
            st.placement = Some(geom::Placement { side: Side::Left, offset: 200.0, length: 800.0 });
            st.active_side = Side::Left;
            st.cur = (0.0, 0.0);
        }
        core.mode.store(CONTROLLED, Ordering::SeqCst);
        core.apply(Msg::Move { dx: -5.0, dy: 0.0, t: 0 });
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);
        assert!(matches!(rx.try_recv(), Ok(Msg::Leave { .. })));
    }

    #[test]
    fn rejects_enter_and_bounces_back_when_displays_asleep() {
        let (core, rx) = connected(true);
        {
            let mut st = core.st.lock().unwrap();
            let effect = core.handle_enter(&mut st, LOCAL, 0.35, Side::Right, true);
            assert_eq!(effect.warp, None);
        }
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);
        assert!(matches!(rx.try_recv(), Ok(Msg::Leave { ratio }) if (ratio - 0.35).abs() < 1e-9));
    }

    #[test]
    fn scroll_lock_toggles_keyboard_forwarding_and_suppresses_repeat() {
        // Without a connected peer, ScrollLock passes through normally.
        let (tx, _rx) = crossbeam_channel::unbounded();
        let solo = Core::new(Config { clipboard: false, ..Config::default() }, tx);
        assert!(!solo.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(!solo.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));

        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        // Press, auto-repeat, release -> toggles ON once and swallows every ScrollLock event.
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        assert!(rx.try_recv().is_err(), "ScrollLock trigger itself must not be forwarded");
        assert!(core.status().keyboard_to_peer);
        assert_eq!(core.using_peer(), Some(true));

        // Typed key and held key forward to peer.
        assert!(core.on_local_input(key(0x04, true)));
        assert!(core.on_local_input(key(0x04, false)));
        assert!(core.on_local_input(key(0x05, true)));
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            vec![
                Msg::Key { hid: 0x04, down: true },
                Msg::Key { hid: 0x04, down: false },
                Msg::Key { hid: 0x05, down: true },
            ]
        );

        // Press ScrollLock again while 0x05 is held -> releases 0x05 on peer and toggles OFF.
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![Msg::Key { hid: 0x05, down: false }]);
        assert!(!core.status().keyboard_to_peer);
        assert_eq!(core.using_peer(), None);
        // Releasing 0x05 locally is swallowed instead of leaking an orphan KeyUp.
        assert!(core.on_local_input(key(0x05, false)));
        // Subsequent typing stays local.
        assert!(!core.on_local_input(key(0x04, true)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pinned_keyboard_survives_local_mouse_motion_and_clicks() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 }];
            st.displays_at = Instant::now();
        }
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));

        assert!(!core.on_local_input(LocalEvent::Move { x: 500.0, y: 500.0, dx: 40.0, dy: 40.0 }));
        assert!(!core.on_local_input(LocalEvent::Button { button: Button::Left, down: true }));
        assert!(!core.on_local_input(LocalEvent::Button { button: Button::Left, down: false }));
        assert!(core.st.lock().unwrap().keyboard_pinned);
        assert!(core.status().keyboard_to_peer);
        assert!(core.on_local_input(key(0x04, true)));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![Msg::Key { hid: 0x04, down: true }]);
    }

    #[test]
    fn key_held_before_hotkey_still_releases_locally() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        // 'w' pressed in Windows game before toggling keyboard to Mac.
        assert!(!core.on_local_input(key(0x1A, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        // Releasing 'w' must still reach the local OS and not be forwarded.
        assert!(!core.on_local_input(key(0x1A, false)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn combo_hotkey_toggles_cleanly_and_swallows_local_modifier_ups() {
        let (core, rx) = connected_with_hotkey("Ctrl+Alt+K", true);
        let ctrl_alt = keymap::Modifiers { ctrl: true, alt: true, shift: false, meta: false };

        assert!(!core.on_local_input(key(0xE0, true)));
        assert!(!core.on_local_input(key(0xE2, true)));
        assert!(core.on_local_input(LocalEvent::Key { hid: 0x0E, down: true, mods: ctrl_alt }));
        assert!(core.status().keyboard_to_peer);
        assert!(core.on_local_input(key(0x0E, false)));
        // Modifiers pressed before switching must release locally so they don't stick.
        assert!(!core.on_local_input(key(0xE2, false)));
        assert!(!core.on_local_input(key(0xE0, false)));
        assert!(rx.try_recv().is_err());

        // Toggle back off: swallowed modifiers live in `forwarded_keys`, so `mods` on KeyDown may be NONE.
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE2, true)));
        assert!(core.on_local_input(key(0x0E, true)));
        assert!(!core.status().keyboard_to_peer);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 4);
        assert_eq!(&msgs[..2], &[Msg::Key { hid: 0xE0, down: true }, Msg::Key { hid: 0xE2, down: true }]);
        let mut released: Vec<u16> = msgs[2..]
            .iter()
            .filter_map(|m| match m {
                Msg::Key { hid, down: false } => Some(*hid),
                _ => None,
            })
            .collect();
        released.sort();
        assert_eq!(released, vec![0xE0, 0xE2]);
        // Releasing K, Alt, Ctrl locally is swallowed so no orphan KeyUps reach Windows.
        assert!(core.on_local_input(key(0x0E, false)));
        assert!(core.on_local_input(key(0xE2, false)));
        assert!(core.on_local_input(key(0xE0, false)));
    }

    #[test]
    fn ctrl_alt_esc_releases_pinned_keyboard() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE2, true)));
        assert!(core.on_local_input(key(keymap::HID_ESCAPE, true)));
        assert!(!core.status().keyboard_to_peer);
        assert!(!core.st.lock().unwrap().keyboard_pinned);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 5);
        assert_eq!(&msgs[..2], &[Msg::Key { hid: 0xE0, down: true }, Msg::Key { hid: 0xE2, down: true }]);
        let mut released: Vec<u16> = msgs[2..]
            .iter()
            .filter_map(|m| match m {
                Msg::Key { hid, down: false } => Some(*hid),
                _ => None,
            })
            .collect();
        assert_eq!(released[0], keymap::HID_ESCAPE);
        released.sort();
        assert_eq!(released, vec![keymap::HID_ESCAPE, 0xE0, 0xE2]);
        assert!(core.on_local_input(key(keymap::HID_ESCAPE, false)));
        assert!(core.on_local_input(key(0xE2, false)));
        assert!(core.on_local_input(key(0xE0, false)));
    }

    #[test]
    fn focus_message_does_not_clobber_pinned_keyboard() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", false);
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        core.apply(Msg::Focus);
        assert!(core.status().keyboard_to_peer);
        assert!(core.st.lock().unwrap().keyboard_pinned);
    }

    #[test]
    fn disconnect_and_reload_clear_pinned_keyboard() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        core.on_disconnect();
        {
            let st = core.st.lock().unwrap();
            assert!(!st.keys_to_peer);
            assert!(!st.keyboard_pinned);
            assert!(!st.hotkey_down);
            assert!(st.swallow_ups.is_empty());
        }

        core.on_connect(Peer { name: "Mac".into(), os: Os::Mac, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        // Same hotkey with keyboard_follows_click = false keeps pinned state intact.
        core.reload(Config {
            keyboard_follows_click: false,
            keyboard_hotkey: "ScrollLock".into(),
            clipboard: false,
            ..Config::default()
        });
        assert!(core.st.lock().unwrap().keyboard_pinned);
        // Changing the hotkey releases the pinned keyboard safely.
        core.reload(Config {
            keyboard_follows_click: false,
            keyboard_hotkey: "F13".into(),
            clipboard: false,
            ..Config::default()
        });
        assert!(!core.st.lock().unwrap().keyboard_pinned);
        assert!(!core.status().keyboard_to_peer);
    }

    #[test]
    fn copy_taps_triggers_on_three_taps_and_enforces_gap_and_cooldown() {
        let t0 = Instant::now();
        let mut taps = CopyTaps::new(t0 - Duration::from_secs(10));
        let mut seq = 10u64;
        assert_eq!(taps.on_copy(t0, || Some(seq)), None);
        seq = 11;
        assert_eq!(taps.on_copy(t0 + Duration::from_millis(120), || Some(seq)), None);
        assert_eq!(taps.on_copy(t0 + Duration::from_millis(240), || Some(seq)), Some(Some(10)));

        // Cooldown suppresses immediate extra taps.
        assert_eq!(taps.on_copy(t0 + Duration::from_millis(400), || Some(12)), None);
        assert_eq!(taps.on_copy(t0 + Duration::from_millis(600), || Some(12)), None);
        assert_eq!(taps.on_copy(t0 + Duration::from_millis(800), || Some(12)), None);

        // After cooldown, a gap > COPY_TAP_GAP restarts at tap 1 with a fresh sequence number.
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(taps.on_copy(t1, || Some(20)), None);
        assert_eq!(taps.on_copy(t1 + Duration::from_millis(200), || Some(21)), None);
        assert_eq!(taps.on_copy(t1 + Duration::from_millis(800), || Some(22)), None);
        assert_eq!(taps.on_copy(t1 + Duration::from_millis(950), || Some(23)), None);
        assert_eq!(taps.on_copy(t1 + Duration::from_millis(1100), || Some(24)), Some(Some(22)));
    }

    #[test]
    fn local_triple_copy_triggers_file_send_and_ignores_repeats_and_other_keys() {
        let copy_mods = || keymap::Modifiers {
            ctrl: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            alt: false,
            shift: false,
        };
        let copy_ev = |down| LocalEvent::Key { hid: keymap::HID_C, down, mods: copy_mods() };

        // Disconnected: never triggers.
        let (tx_msg, _rx_msg) = crossbeam_channel::unbounded();
        let solo = Core::new(Config { clipboard: false, ..Config::default() }, tx_msg);
        let (ftx, frx) = crossbeam_channel::unbounded();
        solo.set_file_trigger(ftx);
        for _ in 0..3 {
            assert!(!solo.on_local_input(copy_ev(true)));
            assert!(!solo.on_local_input(copy_ev(false)));
        }
        assert!(frx.try_recv().is_err());

        // Disabled (clipboard_file_max_mb = 0): never triggers.
        let (tx_msg, _rx_msg) = crossbeam_channel::unbounded();
        let disabled = Core::new(Config { clipboard: false, clipboard_file_max_mb: 0, ..Config::default() }, tx_msg);
        disabled.on_connect(Peer { name: "Mac".into(), os: Os::Mac, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        let (ftx, frx) = crossbeam_channel::unbounded();
        disabled.set_file_trigger(ftx);
        for _ in 0..3 {
            assert!(!disabled.on_local_input(copy_ev(true)));
            assert!(!disabled.on_local_input(copy_ev(false)));
        }
        assert!(frx.try_recv().is_err());

        // Connected: ignores auto-repeats, resets on intervening keys or wrong modifiers, and triggers once on 3 real taps.
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        let (ftx, frx) = crossbeam_channel::unbounded();
        core.set_file_trigger(ftx);

        // Tap 1 + auto-repeat while held -> counts as 1.
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(false)));
        // Tap 2.
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(false)));
        assert!(frx.try_recv().is_err());

        // Intervening non-modifier key resets the count.
        assert!(!core.on_local_input(key(0x04, true)));
        assert!(!core.on_local_input(key(0x04, false)));
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(false)));
        assert!(frx.try_recv().is_err());

        // Wrong modifier combo (e.g. Ctrl+Shift+C / Cmd+Shift+C) resets the count.
        let mut wrong_mods = copy_mods();
        wrong_mods.shift = true;
        assert!(!core.on_local_input(LocalEvent::Key { hid: keymap::HID_C, down: true, mods: wrong_mods }));
        assert!(!core.on_local_input(LocalEvent::Key { hid: keymap::HID_C, down: false, mods: wrong_mods }));

        // Three taps (holding modifier across taps) -> triggers once and never swallows keys.
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(false)));
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(false)));
        assert!(frx.try_recv().is_err());
        assert!(!core.on_local_input(copy_ev(true)));
        assert!(!core.on_local_input(copy_ev(false)));
        assert!(frx.try_recv().is_ok());
        assert!(frx.try_recv().is_err());

        // When keyboard is forwarded to peer (ScrollLock), taps forward to peer and never trigger local file send.
        let (core2, _rx2) = connected_with_hotkey("ScrollLock", true);
        let (ftx2, frx2) = crossbeam_channel::unbounded();
        core2.set_file_trigger(ftx2);
        assert!(core2.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core2.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        for _ in 0..3 {
            assert!(core2.on_local_input(copy_ev(true)));
            assert!(core2.on_local_input(copy_ev(false)));
        }
        assert!(frx2.try_recv().is_err());
    }

    #[test]
    fn remote_injected_triple_copy_triggers_file_send() {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let core = Core::new(Config { clipboard: false, swap_ctrl_cmd: true, ..Config::default() }, tx);
        let peer_os = if Os::current() == Os::Mac { Os::Windows } else { Os::Mac };
        core.on_connect(Peer { name: "Peer".into(), os: peer_os, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        let (ftx, frx) = crossbeam_channel::unbounded();
        core.set_file_trigger(ftx);

        let peer_copy_mod = if peer_os == Os::Windows { 0xE0 } else { 0xE3 };
        let mut st = core.st.lock().unwrap();
        assert_eq!(core.prepare_remote_key(&mut st, peer_copy_mod, true), Some((if Os::current() == Os::Mac { 0xE3 } else { 0xE0 }, None)));
        for tap in 0..3 {
            let prepared = core.prepare_remote_key(&mut st, keymap::HID_C, true).unwrap();
            if tap < 2 {
                assert_eq!(prepared.1, None);
                // Auto-repeat while held does not count as another tap.
                assert_eq!(core.prepare_remote_key(&mut st, keymap::HID_C, true).unwrap().1, None);
            } else {
                assert!(prepared.1.is_some());
                core.trigger_file_send(prepared.1.unwrap());
            }
            assert_eq!(core.prepare_remote_key(&mut st, keymap::HID_C, false), Some((keymap::HID_C, None)));
        }
        assert!(core.prepare_remote_key(&mut st, peer_copy_mod, false).is_some());
        drop(st);

        assert!(frx.try_recv().is_ok());
        assert!(frx.try_recv().is_err());
    }

    #[test]
    fn escape_from_remote_centers_cursor_and_swallows_key_ups() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![
                Rect { x: -1920.0, y: 0.0, w: 1920.0, h: 1080.0 },
                Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 },
            ];
            st.displays_at = Instant::now();
        }
        core.mode.store(REMOTE, Ordering::SeqCst);
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE2, true)));

        let p = {
            let mut st = core.st.lock().unwrap();
            st.forwarded_keys.insert(keymap::HID_ESCAPE);
            core.escape_from_remote_locked(&mut st)
        };

        assert_eq!(p, (1280.0, 720.0));
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);

        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert!(msgs.contains(&Msg::Leave { ratio: 0.5 }));
        for hid in [keymap::HID_ESCAPE, 0xE2, 0xE0] {
            assert!(msgs.contains(&Msg::Key { hid, down: false }));
            assert!(core.on_local_input(key(hid, false)), "KeyUp for {hid:#x} must be swallowed");
        }
        assert!(rx.try_recv().is_err());
        assert!(!core.on_local_input(key(0x04, true)));
    }

    #[test]
    fn raw_edge_push_crosses_clipped_fullscreen_edge_with_vertical_jitter() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
            st.side = Some(Side::Left);
        }
        let t0 = Instant::now();
        let res1 = core.handle_raw_edge_push(0.0, 720.0, -8.0, 2.0, None, t0);
        assert!(res1.is_none());
        assert_eq!(core.st.lock().unwrap().push, 8.0);
        // Simulate clamped WH_MOUSE_LL move carrying 1px vertical jitter between raw packets.
        // Use x = 0.0 so `at_edge` holds regardless of the CI host's real `GetClipCursor()`.
        assert!(!core.on_local_input(LocalEvent::Move { x: 0.0, y: 721.0, dx: 0.0, dy: 1.0 }));
        if cfg!(windows) {
            assert_eq!(core.st.lock().unwrap().push, 8.0);
        } else {
            core.st.lock().unwrap().push = 8.0;
        }

        let res2 = core.handle_raw_edge_push(0.0, 721.0, -8.0, 2.0, None, t0 + Duration::from_millis(16));
        let Some((_ratio, side, _release)) = res2 else {
            panic!("expected clipped raw edge push to enter REMOTE");
        };
        assert_eq!(side, Side::Left);
        assert_eq!(core.mode.load(Ordering::SeqCst), REMOTE);
    }

    #[test]
    fn raw_edge_push_crosses_inset_clip_rect() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        let clip = Some(Rect { x: 1.0, y: 1.0, w: 2558.0, h: 1438.0 });
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
            st.side = Some(Side::Left);
        }
        let t0 = Instant::now();
        assert!(core.handle_raw_edge_push(1.0, 720.0, -8.0, 2.0, clip, t0).is_none());
        assert_eq!(core.st.lock().unwrap().push, 8.0);
        let res = core.handle_raw_edge_push(1.0, 721.0, -8.0, 2.0, clip, t0 + Duration::from_millis(16));
        let Some((_ratio, side, _release)) = res else {
            panic!("expected inset clipped raw edge push to enter REMOTE");
        };
        assert_eq!(side, Side::Left);
        assert_eq!(core.mode.load(Ordering::SeqCst), REMOTE);
    }

    #[test]
    fn raw_edge_push_ignores_center_locked_3d_camera_and_scrollbar_sliding() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        let clip = Some(Rect { x: 1.0, y: 1.0, w: 2558.0, h: 1438.0 });
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
            st.side = Some(Side::Right);
        }
        let t0 = Instant::now();
        // Cursor locked near screen center while rotating a 3D camera.
        assert!(core.handle_raw_edge_push(1280.0, 720.0, 500.0, 0.0, clip, t0).is_none());
        // Vertical scrolling / dragging along the right edge must not cross.
        assert!(core.handle_raw_edge_push(2558.0, 720.0, 1.0, 20.0, clip, t0 + Duration::from_millis(16)).is_none());
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);
        assert_eq!(core.st.lock().unwrap().push, 0.0);
    }

    #[test]
    fn raw_edge_push_does_not_double_count_when_hook_sees_outward_motion() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
            st.side = Some(Side::Left);
            st.ll_edge_at = Instant::now();
            st.push = 0.0;
        }
        let now = Instant::now();
        assert!(core.handle_raw_edge_push(0.0, 720.0, -50.0, 0.0, None, now).is_none());
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);
        assert_eq!(core.st.lock().unwrap().push, 0.0);
    }

    #[test]
    fn remote_ignores_auto_repeat_and_releases_key_held_before_crossing() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        let ds = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
        assert!(!core.on_local_input(key(0xE0, true)));
        {
            let mut st = core.st.lock().unwrap();
            st.displays = ds.clone();
            st.displays_at = Instant::now();
            core.enter_remote_locked(&mut st, &ds, 0.0, 720.0, Side::Left);
        }
        // Auto-repeats while still held from before crossing are swallowed without forwarding.
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(rx.try_recv().is_err());
        // Releasing must pass through to the local OS and not forward to the peer.
        assert!(!core.on_local_input(key(0xE0, false)));
        assert!(rx.try_recv().is_err());
        // Subsequent press/release in REMOTE forwards normally.
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE0, false)));
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            vec![Msg::Key { hid: 0xE0, down: true }, Msg::Key { hid: 0xE0, down: false }]
        );
    }

    #[test]
    fn keys_to_peer_ignores_auto_repeat_and_releases_pre_hotkey_modifier() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        assert!(!core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, true)));
        assert!(core.on_local_input(key(keymap::HID_SCROLL_LOCK, false)));
        assert!(core.status().keyboard_to_peer);
        // Auto-repeat while held from before switching keyboard to peer is ignored.
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(rx.try_recv().is_err());
        // Releasing returns to the local OS without forwarding.
        assert!(!core.on_local_input(key(0xE0, false)));
        assert!(rx.try_recv().is_err());
        // New press/release forwards to peer.
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(core.on_local_input(key(0xE0, false)));
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            vec![Msg::Key { hid: 0xE0, down: true }, Msg::Key { hid: 0xE0, down: false }]
        );
    }

    #[test]
    fn reconcile_local_keys_prunes_stale_and_seeds_held_modifiers() {
        let (core, _rx) = connected_with_hotkey("ScrollLock", true);
        let mut st = core.st.lock().unwrap();
        st.local_keys.insert(0xE3);
        st.local_keys.insert(0x0F);
        st.swallow_ups.insert(0xE2);
        reconcile_local_keys_with(&mut st, |hid| match hid {
            0xE0 | 0xE2 => Some(true),
            0xE3 | 0x0F => Some(false),
            _ => Some(false),
        });
        assert!(!st.local_keys.contains(&0xE3));
        assert!(!st.local_keys.contains(&0x0F));
        assert!(st.local_keys.contains(&0xE0));
        assert!(!st.local_keys.contains(&0xE2));
    }

    #[test]
    fn controlled_takeover_tracks_local_key_across_subsequent_crossing() {
        let (core, rx) = connected_with_hotkey("ScrollLock", true);
        let ds = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
        {
            let mut st = core.st.lock().unwrap();
            st.displays = ds.clone();
            st.displays_at = Instant::now();
        }
        core.mode.store(CONTROLLED, Ordering::SeqCst);
        assert!(!core.on_local_input(key(0xE0, true)));
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);
        while rx.try_recv().is_ok() {}
        {
            let mut st = core.st.lock().unwrap();
            core.enter_remote_locked(&mut st, &ds, 0.0, 720.0, Side::Left);
        }
        assert!(core.on_local_input(key(0xE0, true)));
        assert!(rx.try_recv().is_err());
        assert!(!core.on_local_input(key(0xE0, false)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn platform_is_key_down_returns_none_for_unmapped_hid() {
        assert_eq!(platform::is_key_down(0xFFFF), None);
    }

    #[test]
    fn repeated_clicks_without_keyboard_reclaim_focus() {
        let (core, rx) = connected(false);
        core.on_local_input(LocalEvent::Button { button: Button::Left, down: true });
        core.on_local_input(LocalEvent::Button { button: Button::Left, down: true });
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![Msg::Focus, Msg::Focus]);
    }

    #[test]
    fn keyboardless_trackpad_move_takeover_keeps_keyboard_focus() {
        let (core, rx) = connected(false);
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
            st.active_side = Side::Right;
            st.cur = (500.0, 500.0);
        }
        core.mode.store(CONTROLLED, Ordering::SeqCst);
        assert!(!core.on_local_input(LocalEvent::Move { x: 540.0, y: 500.0, dx: 40.0, dy: 0.0 }));
        assert_eq!(core.mode.load(Ordering::SeqCst), LOCAL);
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert_eq!(msgs.len(), 2);
        assert!(matches!(msgs[0], Msg::Leave { .. }));
        assert_eq!(msgs[1], Msg::Focus);

        let (core_kb, rx_kb) = connected(true);
        {
            let mut st = core_kb.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
            st.active_side = Side::Right;
            st.cur = (500.0, 500.0);
        }
        core_kb.mode.store(CONTROLLED, Ordering::SeqCst);
        assert!(!core_kb.on_local_input(LocalEvent::Move { x: 540.0, y: 500.0, dx: 40.0, dy: 0.0 }));
        let msgs_kb: Vec<Msg> = rx_kb.try_iter().collect();
        assert_eq!(msgs_kb.len(), 1);
        assert!(matches!(msgs_kb[0], Msg::Leave { .. }));
    }

    #[test]
    fn auto_detect_keyboard_false_keeps_has_keyboard_false() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let core = Core::new(
            Config { has_keyboard: false, auto_detect_keyboard: false, clipboard: false, ..Config::default() },
            tx,
        );
        core.on_connect(Peer { name: "PC".into(), os: Os::Windows, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        core.on_local_input(key(0x04, true));
        assert!(!core.cfg.read().unwrap().has_keyboard);
        core.on_local_input(LocalEvent::Button { button: Button::Left, down: true });
        assert!(matches!(rx.try_recv(), Ok(Msg::Focus)));
    }

    #[test]
    fn keyboardless_controlled_ignores_synthetic_key_takeover() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let core = Core::new(
            Config { has_keyboard: false, auto_detect_keyboard: false, clipboard: false, ..Config::default() },
            tx,
        );
        core.on_connect(Peer { name: "PC".into(), os: Os::Windows, side_hint: None, screens: vec![], layout: None, layout_time: 0 });
        {
            let mut st = core.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
        }
        core.mode.store(CONTROLLED, Ordering::SeqCst);
        assert!(!core.on_local_input(key(0x04, true)));
        assert_eq!(core.mode.load(Ordering::SeqCst), CONTROLLED);
        assert!(rx.try_recv().is_err());

        // A computer with its own keyboard still takes control back on a local key press.
        let (core_kb, rx_kb) = connected(true);
        {
            let mut st = core_kb.st.lock().unwrap();
            st.displays = vec![Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 }];
            st.displays_at = Instant::now();
        }
        core_kb.mode.store(CONTROLLED, Ordering::SeqCst);
        assert!(!core_kb.on_local_input(key(0x04, true)));
        assert_eq!(core_kb.mode.load(Ordering::SeqCst), LOCAL);
        assert!(matches!(rx_kb.try_recv(), Ok(Msg::Leave { .. })));
    }
}
