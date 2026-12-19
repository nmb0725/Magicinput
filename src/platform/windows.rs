//! Windows backend: low-level hooks for capture, SendInput for injection.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use crossbeam_channel::{Sender, unbounded};

use windows_sys::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetProcessDpiAwarenessContext};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{MAGIC, core};
use crate::core::LocalEvent;
use crate::geom::Rect;
use crate::keymap;
use crate::proto::Button;

const MAGIC_INFO: usize = MAGIC as usize;
const LLKHF_EXTENDED_BIT: u32 = 0x01;

static GRABBED: AtomicBool = AtomicBool::new(false);
static CENTER_X: AtomicI32 = AtomicI32::new(0);
static CENTER_Y: AtomicI32 = AtomicI32::new(0);
static WANT_HIDDEN: AtomicBool = AtomicBool::new(false);
static CURSOR_HIDDEN: Mutex<bool> = Mutex::new(false);
static SCROLL_REM: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));
static WORKER: OnceLock<Sender<WinAction>> = OnceLock::new();

enum WinAction {
    SyncCursor { wake: bool },
    Release { keys: Vec<u16>, buttons: Vec<Button>, pos: (f64, f64) },
}

fn worker() -> &'static Sender<WinAction> {
    WORKER.get_or_init(|| {
        let (tx, rx) = unbounded();
        std::thread::spawn(move || {
            for action in rx {
                match action {
                    WinAction::SyncCursor { wake } => sync_cursor(wake),
                    WinAction::Release { keys, buttons, pos } => {
                        for hid in keys {
                            inject_key(hid, false);
                        }
                        for b in buttons {
                            inject_button(b, false, pos.0, pos.1);
                        }
                    }
                }
            }
        });
        tx
    })
}

pub fn init() -> Result<(), String> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // In case a previous run was killed while the cursor was hidden.
        SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0);
    }
    Ok(())
}

pub fn run_capture() -> Result<(), String> {
    unsafe {
        let module = GetModuleHandleW(null());
        let m = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
        let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0);
        if m.is_null() || k.is_null() {
            return Err("could not install input hooks".into());
        }
        // Keep the message-only raw-input sink alive for the lifetime of this capture loop.
        let _raw_hwnd = init_raw_mouse(module);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn raw_input_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_INPUT && !GRABBED.load(Ordering::SeqCst) && core().is_local() {
            let mut raw: RAWINPUT = std::mem::zeroed();
            let mut size = size_of::<RAWINPUT>() as u32;
            let got = GetRawInputData(
                lparam as HRAWINPUT,
                RID_INPUT,
                (&mut raw as *mut RAWINPUT).cast::<c_void>(),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            );
            if got != u32::MAX
                && (got as usize) >= size_of::<RAWINPUTHEADER>()
                && raw.header.dwType == RIM_TYPEMOUSE
                && !raw.header.hDevice.is_null()
            {
                let m = raw.data.mouse;
                if (m.usFlags & MOUSE_MOVE_ABSOLUTE) == 0 && (m.lLastX != 0 || m.lLastY != 0) {
                    let mut cur = POINT { x: 0, y: 0 };
                    if GetCursorPos(&mut cur) != 0 {
                        core().on_raw_edge_push(cur.x as f64, cur.y as f64, m.lLastX as f64, m.lLastY as f64);
                    }
                }
            }
            return 0;
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Register a passive message-only Raw Input mouse listener so we can still see unclamped
/// hardware deltas when a fullscreen game pins the cursor via `ClipCursor`.
fn init_raw_mouse(module: HMODULE) -> HWND {
    let class: Vec<u16> = "MagicInputRawMouse\0".encode_utf16().collect();
    unsafe {
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(raw_input_wnd_proc);
        wc.hInstance = module;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            module,
            null(),
        );
        if hwnd.is_null() {
            log::warn!("Could not create Raw Input message window for clipped-cursor edge pushes");
            return null_mut();
        }
        let dev = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        if RegisterRawInputDevices(&dev, 1, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
            log::warn!("Could not register Raw Input mouse sink for clipped-cursor edge pushes");
            return null_mut();
        }
        hwnd
    }
}

pub fn cleanup() {
    WANT_HIDDEN.store(false, Ordering::SeqCst);
    let mut hidden = CURSOR_HIDDEN.lock().unwrap();
    if *hidden {
        show_cursor_now();
        *hidden = false;
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(null_mut(), code, wparam, lparam);
        }
        let info = &*(lparam as *const MSLLHOOKSTRUCT);
        if info.dwExtraInfo == MAGIC_INFO {
            return CallNextHookEx(null_mut(), code, wparam, lparam);
        }
        let hi = (info.mouseData >> 16) as u16;
        let button = |b, down| Some(LocalEvent::Button { button: b, down });
        let ev = match wparam as u32 {
            WM_MOUSEMOVE => {
                let (bx, by) = if GRABBED.load(Ordering::SeqCst) {
                    (CENTER_X.load(Ordering::SeqCst), CENTER_Y.load(Ordering::SeqCst))
                } else {
                    let mut cur = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut cur);
                    (cur.x, cur.y)
                };
                Some(LocalEvent::Move {
                    x: info.pt.x as f64,
                    y: info.pt.y as f64,
                    dx: (info.pt.x - bx) as f64,
                    dy: (info.pt.y - by) as f64,
                })
            }
            WM_LBUTTONDOWN => button(Button::Left, true),
            WM_LBUTTONUP => button(Button::Left, false),
            WM_RBUTTONDOWN => button(Button::Right, true),
            WM_RBUTTONUP => button(Button::Right, false),
            WM_MBUTTONDOWN => button(Button::Middle, true),
            WM_MBUTTONUP => button(Button::Middle, false),
            WM_XBUTTONDOWN | WM_XBUTTONUP => button(
                if hi == 1 { Button::Back } else { Button::Forward },
                wparam as u32 == WM_XBUTTONDOWN,
            ),
            WM_MOUSEWHEEL => Some(LocalEvent::Wheel { dx: 0.0, dy: hi as i16 as f64 }),
            WM_MOUSEHWHEEL => Some(LocalEvent::Wheel { dx: hi as i16 as f64, dy: 0.0 }),
            _ => None,
        };
        let swallow = match ev {
            Some(e) => core().on_local_input(e),
            None => core().is_remote(),
        };
        if swallow { 1 } else { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }
}

unsafe fn current_modifiers() -> keymap::Modifiers {
    let down = |vk: u16| unsafe { GetAsyncKeyState(vk as i32) < 0 };
    keymap::Modifiers {
        ctrl: down(VK_CONTROL),
        alt: down(VK_MENU),
        shift: down(VK_SHIFT),
        meta: down(VK_LWIN) || down(VK_RWIN),
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code < 0 {
            return CallNextHookEx(null_mut(), code, wparam, lparam);
        }
        let info = &*(lparam as *const KBDLLHOOKSTRUCT);
        if info.dwExtraInfo == MAGIC_INFO {
            return CallNextHookEx(null_mut(), code, wparam, lparam);
        }
        let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let ext = info.flags & LLKHF_EXTENDED_BIT != 0;
        let sc = info.scanCode as u16;
        let hid = match info.vkCode as u16 {
            VK_PAUSE => Some(keymap::HID_PAUSE),
            VK_SCROLL => Some(keymap::HID_SCROLL_LOCK),
            VK_CANCEL => None,
            // Windows sends a synthetic Left Ctrl (sc 0x21D) around AltGr on international layouts.
            VK_LCONTROL if sc == 0x21D => None,
            VK_LCONTROL => Some(0xE0),
            VK_RCONTROL => Some(0xE4),
            VK_LSHIFT => Some(0xE1),
            VK_RSHIFT => Some(0xE5),
            VK_LMENU => Some(0xE2),
            VK_RMENU => Some(0xE6),
            VK_LWIN => Some(0xE3),
            VK_RWIN => Some(0xE7),
            VK_CONTROL => Some(if ext { 0xE4 } else { 0xE0 }),
            VK_MENU => Some(if ext { 0xE6 } else { 0xE2 }),
            VK_SHIFT => Some(if ext { 0xE5 } else { 0xE1 }),
            // "Fake shift" the keyboard sends around navigation keys when NumLock is on.
            _ if sc == 0x2A && ext => None,
            _ if sc == 0 => None,
            _ => keymap::hid_from_win(if ext { 0xE000 | sc } else { sc }),
        };
        let mods = if down { current_modifiers() } else { keymap::Modifiers::NONE };
        let swallow = match hid {
            Some(hid) => core().on_local_input(LocalEvent::Key { hid, down, mods }),
            None => core().is_remote(),
        };
        if swallow { 1 } else { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }
}

/// Pixels per logical point for pointer movement (the display scaling, e.g. 1.5 at 150%).
pub fn pointer_scale() -> f64 {
    (unsafe { GetDpiForSystem() } as f64 / 96.0).max(1.0)
}

pub fn displays() -> Vec<Rect> {
    unsafe extern "system" fn each(mon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> windows_sys::core::BOOL {
        unsafe {
            let out = &mut *(data as *mut Vec<Rect>);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(mon, &mut mi) != 0 {
                let r = mi.rcMonitor;
                out.push(Rect {
                    x: r.left as f64,
                    y: r.top as f64,
                    w: (r.right - r.left) as f64,
                    h: (r.bottom - r.top) as f64,
                });
            }
            1
        }
    }
    let mut out: Vec<Rect> = Vec::new();
    unsafe {
        EnumDisplayMonitors(null_mut(), null(), Some(each), &mut out as *mut _ as LPARAM);
    }
    out
}

/// True when all displays are asleep or unavailable.
pub fn displays_asleep() -> bool {
    false
}

/// Current Windows cursor confinement rectangle (`ClipCursor`), in physical screen pixels.
pub fn cursor_clip() -> Option<Rect> {
    let mut r = RECT::default();
    unsafe {
        if GetClipCursor(&mut r) == 0 || r.right <= r.left || r.bottom <= r.top {
            return None;
        }
    }
    Some(Rect {
        x: r.left as f64,
        y: r.top as f64,
        w: (r.right - r.left) as f64,
        h: (r.bottom - r.top) as f64,
    })
}

/// Whether any standard mouse button is physically held down right now.
pub fn any_mouse_button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(vk as i32) < 0 })
}

/// Whether a physical key (HID usage) is currently held down on Windows, if mappable.
pub fn is_key_down(hid: u16) -> Option<bool> {
    let vk: u16 = match hid {
        0xE0 => VK_LCONTROL,
        0xE1 => VK_LSHIFT,
        0xE2 => VK_LMENU,
        0xE3 => VK_LWIN,
        0xE4 => VK_RCONTROL,
        0xE5 => VK_RSHIFT,
        0xE6 => VK_RMENU,
        0xE7 => VK_RWIN,
        keymap::HID_PAUSE => VK_PAUSE,
        keymap::HID_SCROLL_LOCK => VK_SCROLL,
        _ => {
            let sc = keymap::win_from_hid(hid)?;
            let vk = unsafe { MapVirtualKeyW(sc as u32, MAPVK_VSC_TO_VK_EX) };
            if vk == 0 {
                return None;
            }
            vk as u16
        }
    };
    Some(unsafe { GetAsyncKeyState(vk as i32) < 0 })
}

pub fn warp(x: f64, y: f64) {
    unsafe {
        SetCursorPos(x as i32, y as i32);
    }
    inject_move(x, y, 0.0, 0.0);
}

/// Park and hide our cursor while input goes to the other computer.
pub fn grab_begin() {
    unsafe {
        let mut clip = RECT::default();
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vr = vx + GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vb = vy + GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let use_clip = GetClipCursor(&mut clip) != 0
            && (clip.right - clip.left) >= 32
            && (clip.bottom - clip.top) >= 32
            && (clip.left > vx || clip.top > vy || clip.right < vr || clip.bottom < vb);
        let (cx, cy) = if use_clip {
            ((clip.left + clip.right) / 2, (clip.top + clip.bottom) / 2)
        } else {
            (GetSystemMetrics(SM_CXSCREEN) / 2, GetSystemMetrics(SM_CYSCREEN) / 2)
        };
        SetCursorPos(cx, cy);
        let mut actual = POINT { x: cx, y: cy };
        let _ = GetCursorPos(&mut actual);
        CENTER_X.store(actual.x, Ordering::SeqCst);
        CENTER_Y.store(actual.y, Ordering::SeqCst);
    }
    GRABBED.store(true, Ordering::SeqCst);
    WANT_HIDDEN.store(true, Ordering::SeqCst);
    let _ = worker().send(WinAction::SyncCursor { wake: false });
}

pub fn grab_end(x: f64, y: f64, wake: bool) {
    unsafe {
        SetCursorPos(x as i32, y as i32);
    }
    GRABBED.store(false, Ordering::SeqCst);
    WANT_HIDDEN.store(false, Ordering::SeqCst);
    let _ = worker().send(WinAction::SyncCursor { wake });
}

pub fn defer_release(keys: Vec<u16>, buttons: Vec<Button>, pos: (f64, f64)) {
    if !keys.is_empty() || !buttons.is_empty() {
        let _ = worker().send(WinAction::Release { keys, buttons, pos });
    }
}

pub fn restore_cursors_now() {
    WANT_HIDDEN.store(false, Ordering::SeqCst);
    let mut hidden = CURSOR_HIDDEN.lock().unwrap();
    show_cursor_now();
    *hidden = false;
}

const CURSOR_IDS: [u32; 13] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
];

fn sync_cursor(wake: bool) {
    let mut hidden = CURSOR_HIDDEN.lock().unwrap();
    let want = WANT_HIDDEN.load(Ordering::SeqCst);
    let mut restored = false;
    if want && !*hidden {
        hide_cursor_now();
        *hidden = true;
    } else if !want && *hidden {
        show_cursor_now();
        *hidden = false;
        restored = true;
    }
    drop(hidden);
    // Only nudge from this worker thread (never inside a hook or while holding Core::st) so
    // Windows immediately repaints the restored cursor and unhides it after keyboard input.
    if (wake || restored) && !WANT_HIDDEN.load(Ordering::SeqCst) {
        send(&[mouse(1, 0, 0, MOUSEEVENTF_MOVE)]);
        send(&[mouse(-1, 0, 0, MOUSEEVENTF_MOVE)]);
    }
}

/// Swap every system cursor for a blank one (Windows has no "hide everywhere" call).
fn hide_cursor_now() {
    let and_mask = [0xFFu8; 128];
    let xor_mask = [0u8; 128];
    unsafe {
        let module = GetModuleHandleW(null());
        for id in CURSOR_IDS {
            let c = CreateCursor(module, 0, 0, 32, 32, and_mask.as_ptr().cast(), xor_mask.as_ptr().cast());
            if !c.is_null() && SetSystemCursor(c, id) == 0 {
                DestroyCursor(c);
            }
        }
    }
}

fn show_cursor_now() {
    unsafe {
        SystemParametersInfoW(SPI_SETCURSORS, 0, null_mut(), 0);
    }
}

fn send(inputs: &[INPUT]) -> u32 {
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) }
}

fn mouse(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: MAGIC_INFO },
        },
    }
}

pub fn inject_move(x: f64, y: f64, _dx: f64, _dy: f64) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f64;
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f64;
        let vw = (GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64 - 1.0).max(1.0);
        let vh = (GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64 - 1.0).max(1.0);
        let nx = ((x - vx) * 65535.0 / vw).round() as i32;
        let ny = ((y - vy) * 65535.0 / vh).round() as i32;
        send(&[mouse(nx, ny, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)]);
    }
}

pub fn inject_button(button: Button, down: bool, _x: f64, _y: f64) {
    let (flags, data) = match (button, down) {
        (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (Button::Back, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
        (Button::Forward, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
    };
    send(&[mouse(0, 0, data, flags)]);
}

pub fn inject_wheel(dx: f64, dy: f64) {
    let mut rem = SCROLL_REM.lock().unwrap();
    let x = dx + rem.0;
    let y = dy + rem.1;
    let (ix, iy) = (x.trunc(), y.trunc());
    *rem = (x - ix, y - iy);
    if iy != 0.0 {
        send(&[mouse(0, 0, iy as i32 as u32, MOUSEEVENTF_WHEEL)]);
    }
    if ix != 0.0 {
        send(&[mouse(0, 0, ix as i32 as u32, MOUSEEVENTF_HWHEEL)]);
    }
}

pub fn inject_key(hid: u16, down: bool) {
    let up = if down { 0 } else { KEYEVENTF_KEYUP };
    let ki = if hid == keymap::HID_PAUSE {
        KEYBDINPUT { wVk: VK_PAUSE, wScan: 0, dwFlags: up, time: 0, dwExtraInfo: MAGIC_INFO }
    } else {
        let Some(sc) = keymap::win_from_hid(hid) else { return };
        let ext = if sc & 0xFF00 == 0xE000 { KEYEVENTF_EXTENDEDKEY } else { 0 };
        KEYBDINPUT { wVk: 0, wScan: sc & 0xFF, dwFlags: KEYEVENTF_SCANCODE | ext | up, time: 0, dwExtraInfo: MAGIC_INFO }
    };
    let sent = send(&[INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }]);
    if sent == 0 && !down && keymap::is_modifier(hid) {
        log::warn!("SendInput blocked releasing modifier {hid:#x} (elevated foreground window?)");
    }
}

/// How long ago (ms) this computer's own keyboard or mouse was last used.
pub fn idle_ms() -> u64 {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if GetLastInputInfo(&mut info) == 0 {
            return u64::MAX;
        }
        windows_sys::Win32::System::SystemInformation::GetTickCount().wrapping_sub(info.dwTime) as u64
    }
}

/// Show a file in Explorer.
pub fn reveal(path: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
}

pub fn clipboard_seq() -> Option<u64> {
    use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;
    let seq = unsafe { GetClipboardSequenceNumber() };
    (seq != 0).then_some(seq as u64)
}

pub fn clipboard_files() -> Option<Vec<std::path::PathBuf>> {
    for attempt in 0..5 {
        match arboard::Clipboard::new().and_then(|mut cb| cb.get().file_list()) {
            Ok(files) => return (!files.is_empty()).then_some(files),
            Err(arboard::Error::ClipboardOccupied) if attempt < 4 => {
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            Err(_) => break,
        }
    }
    None
}

pub fn set_clipboard_files(paths: &[std::path::PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    for attempt in 0..5 {
        match arboard::Clipboard::new().and_then(|mut cb| cb.set().file_list(paths)) {
            Ok(()) => return true,
            Err(arboard::Error::ClipboardOccupied) if attempt < 4 => {
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            Err(_) => break,
        }
    }
    false
}
