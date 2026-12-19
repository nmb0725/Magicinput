//! macOS backend: a Quartz event tap for capture, CGEventPost for injection.

#![allow(non_upper_case_globals)]

use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;

use super::{MAGIC, core};
use crate::core::LocalEvent;
use crate::geom::Rect;
use crate::keymap;
use crate::proto::Button;

type Ref = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type TapCallback = extern "C" fn(Ref, u32, Ref, Ref) -> Ref;

#[link(name = "CoreGraphics", kind = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(tap: u32, place: u32, options: u32, mask: u64, cb: TapCallback, refcon: Ref) -> Ref;
    fn CGEventTapEnable(tap: Ref, enable: bool);
    fn CFMachPortCreateRunLoopSource(alloc: Ref, port: Ref, order: isize) -> Ref;
    fn CFRunLoopGetCurrent() -> Ref;
    fn CFRunLoopAddSource(rl: Ref, source: Ref, mode: Ref);
    fn CFRunLoopRun();
    fn CFRelease(cf: Ref);
    fn CFStringCreateWithCString(alloc: Ref, s: *const i8, encoding: u32) -> Ref;
    static kCFRunLoopCommonModes: Ref;
    static kCFBooleanTrue: Ref;

    fn CGEventGetLocation(e: Ref) -> CGPoint;
    fn CGEventGetIntegerValueField(e: Ref, field: u32) -> i64;
    fn CGEventGetDoubleValueField(e: Ref, field: u32) -> f64;
    fn CGEventSetIntegerValueField(e: Ref, field: u32, value: i64);
    fn CGEventGetFlags(e: Ref) -> u64;
    fn CGEventSetFlags(e: Ref, flags: u64);
    fn CGEventSetType(e: Ref, t: u32);
    fn CGEventCreate(source: Ref) -> Ref;
    fn CGEventCreateMouseEvent(source: Ref, t: u32, p: CGPoint, button: u32) -> Ref;
    fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
    fn CGEventCreateScrollWheelEvent2(source: Ref, units: u32, count: u32, w1: i32, w2: i32, w3: i32) -> Ref;
    fn CGEventPost(tap: u32, e: Ref);
    fn CGEventSourceCreate(state: i32) -> Ref;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: Ref, seconds: f64);
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;

    fn CGWarpMouseCursorPosition(p: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGGetOnlineDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayMirrorsDisplay(display: u32) -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayIsMain(display: u32) -> u32;
    fn CGDisplayIsAsleep(display: u32) -> u32;
    fn CGBeginDisplayConfiguration(config: *mut Ref) -> i32;
    fn CGConfigureDisplayOrigin(config: Ref, display: u32, x: i32, y: i32) -> i32;
    fn CGCompleteDisplayConfiguration(config: Ref, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(config: Ref) -> i32;

    fn AXIsProcessTrusted() -> u8;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;

    // Private but long-standing: lets a background app hide the cursor.
    fn _CGSDefaultConnection() -> i32;
    fn CGSSetConnectionProperty(cid: i32, target: i32, key: Ref, value: Ref) -> i32;
}

// Event types
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const RIGHT_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const SCROLL: u32 = 22;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;
const OTHER_DRAGGED: u32 = 27;
const TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;

// Event fields
const F_CLICK_STATE: u32 = 1;
const F_BUTTON_NUMBER: u32 = 3;
const F_DELTA_X: u32 = 4;
const F_DELTA_Y: u32 = 5;
const F_KEYCODE: u32 = 9;
const F_USER_DATA: u32 = 42;
const F_SCROLL_POINT_Y: u32 = 96;
const F_SCROLL_POINT_X: u32 = 97;

const HID_TAP: u32 = 0;
/// Pixels of Mac scrolling per wheel notch (120 units).
const PX_PER_NOTCH: f64 = 40.0;

static TAP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static SOURCE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static CURSOR_HIDDEN: Mutex<bool> = Mutex::new(false);

struct Inject {
    /// Modifier HID usages currently held by injection.
    mods: Vec<u16>,
    buttons: Vec<Button>,
    last_click: Option<(Button, Instant, CGPoint, i64)>,
    scroll_rem: (f64, f64),
}
static INJECT: Mutex<Inject> = Mutex::new(Inject { mods: Vec::new(), buttons: Vec::new(), last_click: None, scroll_rem: (0.0, 0.0) });

pub fn init() -> Result<(), String> {
    autoreleasepool(|_| unsafe {
        let granted = || AXIsProcessTrusted() != 0 && CGPreflightListenEventAccess();
        if !granted() {
            CGRequestListenEventAccess();
            CGRequestPostEventAccess();
            let _ = std::process::Command::new("open")
                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
                .status();
            let msg = "magicinput needs permission to use the keyboard and mouse. In System Settings → \
                       Privacy & Security, turn on MagicInput (or the terminal app you started it from) under \
                       both Accessibility and Input Monitoring. Waiting…";
            log::warn!("{msg}");
            // Keep waiting instead of exiting, so it just starts working once allowed.
            while !granted() {
                if crate::service::take_quit_signal() {
                    crate::status::clear();
                    std::process::exit(0);
                }
                crate::status::write_waiting();
                for _ in 0..8 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    if crate::service::take_quit_signal() {
                        crate::status::clear();
                        std::process::exit(0);
                    }
                }
            }
            log::info!("Permission granted");
        }
        let src = CGEventSourceCreate(0); // combined session state
        CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0);
        SOURCE.store(src, Ordering::SeqCst);

        let key = CFStringCreateWithCString(null_mut(), c"SetsCursorInBackground".as_ptr(), 0x0800_0100);
        let cid = _CGSDefaultConnection();
        CGSSetConnectionProperty(cid, cid, key, kCFBooleanTrue);
        CFRelease(key);
    });
    Ok(())
}

pub fn run_capture() -> Result<(), String> {
    unsafe {
        // Everything up to event type 34 (covers mouse, keys, scroll, gestures, media keys).
        let mask: u64 = (1u64 << 35) - 2;
        let tap = CGEventTapCreate(HID_TAP, 0, 0, mask, tap_callback, null_mut());
        if tap.is_null() {
            return Err("could not start the input tap (check Accessibility / Input Monitoring permissions)".into());
        }
        TAP.store(tap, Ordering::SeqCst);
        let src = CFMachPortCreateRunLoopSource(null_mut(), tap, 0);
        CFRunLoopAddSource(CFRunLoopGetCurrent(), src, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
        CFRunLoopRun();
    }
    Ok(())
}

pub fn cleanup() {
    if *CURSOR_HIDDEN.lock().unwrap() {
        let p = cursor_pos();
        grab_end(p.x, p.y, false);
    }
}

extern "C" fn tap_callback(_proxy: Ref, ty: u32, ev: Ref, _refcon: Ref) -> Ref {
    autoreleasepool(|_| unsafe {
        if ty == TAP_DISABLED_TIMEOUT || ty == TAP_DISABLED_USER {
            CGEventTapEnable(TAP.load(Ordering::SeqCst), true);
            core().release_forwarded();
            return ev;
        }
        if CGEventGetIntegerValueField(ev, F_USER_DATA) == MAGIC {
            return ev;
        }
        let core = core();
        let local = match ty {
            MOUSE_MOVED | LEFT_DRAGGED | RIGHT_DRAGGED | OTHER_DRAGGED => {
                let p = CGEventGetLocation(ev);
                Some(LocalEvent::Move {
                    x: p.x,
                    y: p.y,
                    dx: CGEventGetDoubleValueField(ev, F_DELTA_X),
                    dy: CGEventGetDoubleValueField(ev, F_DELTA_Y),
                })
            }
            LEFT_DOWN | LEFT_UP => Some(LocalEvent::Button { button: Button::Left, down: ty == LEFT_DOWN }),
            RIGHT_DOWN | RIGHT_UP => Some(LocalEvent::Button { button: Button::Right, down: ty == RIGHT_DOWN }),
            OTHER_DOWN | OTHER_UP => {
                let button = match CGEventGetIntegerValueField(ev, F_BUTTON_NUMBER) {
                    3 => Button::Back,
                    4 => Button::Forward,
                    _ => Button::Middle,
                };
                Some(LocalEvent::Button { button, down: ty == OTHER_DOWN })
            }
            SCROLL => {
                let k = 120.0 / PX_PER_NOTCH;
                Some(LocalEvent::Wheel {
                    dx: -CGEventGetDoubleValueField(ev, F_SCROLL_POINT_X) * k,
                    dy: CGEventGetDoubleValueField(ev, F_SCROLL_POINT_Y) * k,
                })
            }
            KEY_DOWN | KEY_UP => {
                let code = CGEventGetIntegerValueField(ev, F_KEYCODE) as u16;
                let down = ty == KEY_DOWN;
                let mods = if down { modifiers_from_flags(CGEventGetFlags(ev)) } else { keymap::Modifiers::NONE };
                keymap::hid_from_mac(code).map(|hid| LocalEvent::Key { hid, down, mods })
            }
            FLAGS_CHANGED => {
                let code = CGEventGetIntegerValueField(ev, F_KEYCODE) as u16;
                let hid = keymap::hid_from_mac(code);
                if hid == Some(keymap::HID_CAPS_LOCK) {
                    // Caps lock reports one event per toggle; send a full press.
                    let mods = modifiers_from_flags(CGEventGetFlags(ev));
                    let swallow = core.on_local_input(LocalEvent::Key { hid: keymap::HID_CAPS_LOCK, down: true, mods });
                    core.on_local_input(LocalEvent::Key {
                        hid: keymap::HID_CAPS_LOCK,
                        down: false,
                        mods: keymap::Modifiers::NONE,
                    });
                    return if swallow { null_mut() } else { ev };
                }
                hid.and_then(|hid| {
                    let flags = CGEventGetFlags(ev);
                    let down = modifier_is_down(hid, flags)?;
                    Some(LocalEvent::Key { hid, down, mods: modifiers_from_flags(flags) })
                })
            }
            _ => None,
        };
        let swallow = match local {
            Some(e) => core.on_local_input(e),
            None => core.is_remote(), // gestures, media keys... stay out of the way while remote
        };
        if swallow { null_mut() } else { ev }
    })
}

fn modifiers_from_flags(flags: u64) -> keymap::Modifiers {
    keymap::Modifiers {
        ctrl: flags & 0x0004_0000 != 0,
        alt: flags & 0x0008_0000 != 0,
        shift: flags & 0x0002_0000 != 0,
        meta: flags & 0x0010_0000 != 0,
    }
}

fn modifier_masks(hid: u16) -> Option<(u64, u64, u64)> {
    Some(match hid {
        0xE0 => (0x0001, 0x0001 | 0x2000, 0x0004_0000),
        0xE4 => (0x2000, 0x0001 | 0x2000, 0x0004_0000),
        0xE1 => (0x0002, 0x0002 | 0x0004, 0x0002_0000),
        0xE5 => (0x0004, 0x0002 | 0x0004, 0x0002_0000),
        0xE2 => (0x0020, 0x0020 | 0x0040, 0x0008_0000),
        0xE6 => (0x0040, 0x0020 | 0x0040, 0x0008_0000),
        0xE3 => (0x0008, 0x0008 | 0x0010, 0x0010_0000),
        0xE7 => (0x0010, 0x0008 | 0x0010, 0x0010_0000),
        _ => return None,
    })
}

/// Device-dependent flag bit for each modifier (lets us tell left from right).
fn modifier_device_mask(hid: u16) -> Option<u64> {
    modifier_masks(hid).map(|(dev, _, _)| dev)
}

fn modifier_is_down(hid: u16, flags: u64) -> Option<bool> {
    let (dev, pair_dev, generic) = modifier_masks(hid)?;
    if flags & generic == 0 {
        Some(false)
    } else if flags & pair_dev != 0 {
        Some(flags & dev != 0)
    } else {
        Some(true)
    }
}

fn modifier_flags(mods: &[u16]) -> u64 {
    let mut f = 0;
    for &m in mods {
        f |= modifier_device_mask(m).unwrap_or(0);
        f |= match m {
            0xE0 | 0xE4 => 0x0004_0000, // control
            0xE1 | 0xE5 => 0x0002_0000, // shift
            0xE2 | 0xE6 => 0x0008_0000, // option
            0xE3 | 0xE7 => 0x0010_0000, // command
            _ => 0,
        };
    }
    f
}

fn cursor_pos() -> CGPoint {
    autoreleasepool(|_| unsafe {
        let e = CGEventCreate(null_mut());
        if e.is_null() {
            return CGPoint { x: 0.0, y: 0.0 };
        }
        let p = CGEventGetLocation(e);
        CFRelease(e);
        p
    })
}

/// Pixels per logical point for pointer movement (macOS already works in points).
pub fn pointer_scale() -> f64 {
    1.0
}

/// Active displays, falling back to online non-mirrored displays when all screens are asleep.
fn display_ids() -> Vec<u32> {
    unsafe {
        let mut ids = [0u32; 16];
        let mut n = 0u32;
        if CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut n) == 0 && n > 0 {
            return ids[..n as usize].to_vec();
        }
        n = 0;
        if CGGetOnlineDisplayList(16, ids.as_mut_ptr(), &mut n) == 0 && n > 0 {
            return ids[..n as usize]
                .iter()
                .copied()
                .filter(|&id| CGDisplayMirrorsDisplay(id) == 0)
                .collect();
        }
        Vec::new()
    }
}

/// Displays with their ids, and whether each is the main one (the one with the menu bar).
pub fn display_list() -> Vec<(u32, Rect, bool)> {
    autoreleasepool(|_| {
        display_ids()
            .into_iter()
            .filter_map(|id| unsafe {
                let b = CGDisplayBounds(id);
                if b.size.width < 1.0 || b.size.height < 1.0 {
                    return None;
                }
                Some((id, Rect { x: b.origin.x, y: b.origin.y, w: b.size.width, h: b.size.height }, CGDisplayIsMain(id) != 0))
            })
            .collect()
    })
}

/// Move a display in the arrangement, like dragging it in System Settings → Displays.
pub fn move_display(id: u32, x: f64, y: f64) -> Result<(), String> {
    unsafe {
        let mut config: Ref = null_mut();
        if CGBeginDisplayConfiguration(&mut config) != 0 {
            return Err("could not start display configuration".into());
        }
        if CGConfigureDisplayOrigin(config, id, x.round() as i32, y.round() as i32) != 0 {
            CGCancelDisplayConfiguration(config);
            return Err("could not move that display".into());
        }
        // 2 = kCGConfigurePermanently: keep it after restarts, like System Settings does.
        if CGCompleteDisplayConfiguration(config, 2) != 0 {
            return Err("macOS didn't accept the new arrangement".into());
        }
    }
    Ok(())
}

pub fn displays() -> Vec<Rect> {
    autoreleasepool(|_| {
        display_ids()
            .into_iter()
            .filter_map(|id| unsafe {
                let b = CGDisplayBounds(id);
                if b.size.width < 1.0 || b.size.height < 1.0 {
                    return None;
                }
                Some(Rect { x: b.origin.x, y: b.origin.y, w: b.size.width, h: b.size.height })
            })
            .collect()
    })
}

/// True when all displays are asleep or unavailable (cannot show a cursor).
pub fn displays_asleep() -> bool {
    autoreleasepool(|_| unsafe {
        let mut ids = [0u32; 16];
        let mut n = 0u32;
        if CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut n) != 0 || n == 0 {
            return true;
        }
        ids[..n as usize].iter().all(|&id| CGDisplayIsAsleep(id) != 0)
    })
}

/// Active cursor confinement rect (Windows `ClipCursor`); macOS does not expose one.
pub fn cursor_clip() -> Option<Rect> {
    None
}

/// Always `true` on macOS so state tracking stays purely event-driven.
pub fn any_mouse_button_down() -> bool {
    true
}

/// Whether a physical key (HID usage) is currently held down on macOS, if mappable.
pub fn is_key_down(hid: u16) -> Option<bool> {
    let code = keymap::mac_from_hid(hid)?;
    Some(autoreleasepool(|_| unsafe { CGEventSourceKeyState(1, code) }))
}

pub fn warp(x: f64, y: f64) {
    autoreleasepool(|_| unsafe {
        CGWarpMouseCursorPosition(CGPoint { x, y });
        CGAssociateMouseAndMouseCursorPosition(1);
    });
    inject_move(x, y, 0.0, 0.0);
}

/// Freeze and hide our cursor while input goes to the other computer.
pub fn grab_begin() {
    let mut hidden = CURSOR_HIDDEN.lock().unwrap();
    autoreleasepool(|_| unsafe {
        CGAssociateMouseAndMouseCursorPosition(0);
        if !*hidden {
            CGDisplayHideCursor(CGMainDisplayID());
            *hidden = true;
        }
    });
}

pub fn grab_end(x: f64, y: f64, wake: bool) {
    {
        let mut hidden = CURSOR_HIDDEN.lock().unwrap();
        autoreleasepool(|_| unsafe {
            CGAssociateMouseAndMouseCursorPosition(1);
            if *hidden {
                CGDisplayShowCursor(CGMainDisplayID());
                *hidden = false;
            }
            CGWarpMouseCursorPosition(CGPoint { x, y });
        });
    }
    // Post a synthetic move (tagged MAGIC so our tap ignores it) to wake WindowServer's cursor
    // sprite immediately, including when hidden by keyboard input (Control+Option+Esc).
    if wake {
        inject_move(x + 1.0, y, 1.0, 0.0);
        inject_move(x, y, -1.0, 0.0);
    } else {
        inject_move(x, y, 0.0, 0.0);
    }
}

pub fn defer_release(keys: Vec<u16>, buttons: Vec<Button>, pos: (f64, f64)) {
    for hid in keys {
        inject_key(hid, false);
    }
    for b in buttons {
        inject_button(b, false, pos.0, pos.1);
    }
}

unsafe fn post(e: Ref, flags: u64) {
    if e.is_null() {
        return;
    }
    // CGEventPost autoreleases an internal CFData on every call; injection threads are plain
    // Rust threads without a Cocoa runloop pool, so drain it here.
    autoreleasepool(|_| unsafe {
        CGEventSetFlags(e, flags);
        CGEventSetIntegerValueField(e, F_USER_DATA, MAGIC);
        CGEventPost(HID_TAP, e);
        CFRelease(e);
    });
}

pub fn inject_move(x: f64, y: f64, dx: f64, dy: f64) {
    let st = INJECT.lock().unwrap();
    let (ty, button) = match st.buttons.first() {
        Some(Button::Left) => (LEFT_DRAGGED, 0),
        Some(Button::Right) => (RIGHT_DRAGGED, 1),
        Some(_) => (OTHER_DRAGGED, 2),
        None => (MOUSE_MOVED, 0),
    };
    let flags = modifier_flags(&st.mods);
    autoreleasepool(|_| unsafe {
        let e = CGEventCreateMouseEvent(SOURCE.load(Ordering::SeqCst), ty, CGPoint { x, y }, button);
        if e.is_null() {
            return;
        }
        CGEventSetIntegerValueField(e, F_DELTA_X, dx.round() as i64);
        CGEventSetIntegerValueField(e, F_DELTA_Y, dy.round() as i64);
        post(e, flags);
    });
}

pub fn inject_button(button: Button, down: bool, x: f64, y: f64) {
    let mut st = INJECT.lock().unwrap();
    let p = CGPoint { x, y };
    let (ty, num) = match (button, down) {
        (Button::Left, true) => (LEFT_DOWN, 0),
        (Button::Left, false) => (LEFT_UP, 0),
        (Button::Right, true) => (RIGHT_DOWN, 1),
        (Button::Right, false) => (RIGHT_UP, 1),
        (b, d) => {
            let n = match b {
                Button::Back => 3,
                Button::Forward => 4,
                _ => 2,
            };
            (if d { OTHER_DOWN } else { OTHER_UP }, n)
        }
    };
    // Double/triple clicks need a click count.
    let mut clicks = 1;
    if let Some((b, t, lp, n)) = st.last_click {
        let near = (lp.x - x).abs() < 5.0 && (lp.y - y).abs() < 5.0;
        if b == button && near && (t.elapsed() < Duration::from_millis(500) || !down) {
            clicks = if down { n + 1 } else { n };
        }
    }
    if down {
        st.last_click = Some((button, Instant::now(), p, clicks));
        if !st.buttons.contains(&button) {
            st.buttons.push(button);
        }
    } else {
        st.buttons.retain(|b| *b != button);
    }
    let flags = modifier_flags(&st.mods);
    autoreleasepool(|_| unsafe {
        let e = CGEventCreateMouseEvent(SOURCE.load(Ordering::SeqCst), ty, p, num);
        if e.is_null() {
            return;
        }
        CGEventSetIntegerValueField(e, F_BUTTON_NUMBER, num as i64);
        CGEventSetIntegerValueField(e, F_CLICK_STATE, clicks);
        post(e, flags);
    });
}

pub fn inject_wheel(dx: f64, dy: f64) {
    let mut st = INJECT.lock().unwrap();
    let k = PX_PER_NOTCH / 120.0;
    let y = dy * k + st.scroll_rem.1;
    let x = -dx * k + st.scroll_rem.0;
    let (iy, ix) = (y.trunc(), x.trunc());
    st.scroll_rem = (x - ix, y - iy);
    if iy == 0.0 && ix == 0.0 {
        return;
    }
    let flags = modifier_flags(&st.mods);
    autoreleasepool(|_| unsafe {
        let e = CGEventCreateScrollWheelEvent2(SOURCE.load(Ordering::SeqCst), 0, 2, iy as i32, ix as i32, 0);
        post(e, flags);
    });
}

pub fn inject_key(hid: u16, down: bool) {
    let Some(code) = keymap::mac_from_hid(hid) else { return };
    let mut st = INJECT.lock().unwrap();
    let is_mod = modifier_device_mask(hid).is_some();
    if is_mod {
        st.mods.retain(|m| *m != hid);
        if down {
            st.mods.push(hid);
        }
    }
    let flags = modifier_flags(&st.mods);
    autoreleasepool(|_| unsafe {
        let e = CGEventCreateKeyboardEvent(SOURCE.load(Ordering::SeqCst), code, down);
        if e.is_null() {
            return;
        }
        if is_mod {
            CGEventSetType(e, FLAGS_CHANGED);
        }
        post(e, flags);
    });
}

/// How long ago (ms) this computer's own keyboard, mouse or trackpad was last used.
pub fn idle_ms() -> u64 {
    // HID system state, any input event type.
    autoreleasepool(|_| (unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) } * 1000.0) as u64)
}

/// Show a file in Finder.
pub fn reveal(path: &std::path::Path) {
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
}

pub fn clipboard_seq() -> Option<u64> {
    use objc2::rc::Retained;
    use objc2::{ClassType, msg_send};
    use objc2_app_kit::NSPasteboard;
    autoreleasepool(|_| {
        let pb: Option<Retained<NSPasteboard>> = unsafe { msg_send![NSPasteboard::class(), generalPasteboard] };
        pb.map(|p| p.changeCount() as u64)
    })
}

pub fn clipboard_files() -> Option<Vec<std::path::PathBuf>> {
    autoreleasepool(|_| arboard::Clipboard::new().ok()?.get().file_list().ok().filter(|v| !v.is_empty()))
}

pub fn set_clipboard_files(paths: &[std::path::PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    autoreleasepool(|_| arboard::Clipboard::new().and_then(|mut cb| cb.set().file_list(paths)).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_modifier_down_and_up_with_device_and_generic_flags() {
        // Apple keyboard: left ctrl down, then released while right ctrl stays down, then both released.
        assert_eq!(modifier_is_down(0xE0, 0x0004_0000 | 0x0001), Some(true));
        assert_eq!(modifier_is_down(0xE0, 0x0004_0000 | 0x2000), Some(false));
        assert_eq!(modifier_is_down(0xE4, 0x0004_0000 | 0x2000), Some(true));
        assert_eq!(modifier_is_down(0xE4, 0), Some(false));

        // Third-party/remapped keyboard setting only the generic control flag.
        assert_eq!(modifier_is_down(0xE0, 0x0004_0000), Some(true));
        assert_eq!(modifier_is_down(0xE0, 0), Some(false));
        assert_eq!(modifier_is_down(0x04, 0x0004_0000), None);
    }
}
