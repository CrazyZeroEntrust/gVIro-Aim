// SPDX-License-Identifier: GPL-3.0-or-later
//! Live hotkey settings menu (`F4` by default, `Shift+F4` reloads `GyroAim.ini`).
//! Uses a lightweight dark-themed native Win32 topmost popup window so it works
//! with or without ViceHook. Changes apply immediately and save to `GyroAim.ini`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, DT_LEFT, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HWND_TOPMOST, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow,
    TranslateMessage, CW_USEDEFAULT, IDC_ARROW, MSG, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEWHEEL, WM_PAINT,
    WNDCLASSW, WS_CAPTION, WS_EX_TOPMOST, WS_OVERLAPPED, WS_SYSMENU, WS_VISIBLE,
};
use windows_sys::w;

use crate::config::{self, Settings};

static OPEN: AtomicBool = AtomicBool::new(false);
static SELECTED: AtomicUsize = AtomicUsize::new(0);
static MENU_HWND: AtomicIsize = AtomicIsize::new(0);
static WINDOW_THREAD_RUNNING: AtomicBool = AtomicBool::new(false);

const ROW_H: i32 = 26;
const HEADER_H: i32 = 40;
const STATUS_H: i32 = 24;
const FOOTER_H: i32 = 34;
const WIN_W: i32 = 460;
const ITEM_COUNT: usize = 16;

const RGB_BG: COLORREF = 0x001E1916;       // #16191E
const RGB_ROW_ALT: COLORREF = 0x00241F1B;  // #1B1F24
const RGB_SEL: COLORREF = 0x006A4224;      // #24426A
const RGB_HEADER: COLORREF = 0x00171310;   // #101317
const RGB_TEXT: COLORREF = 0x00F0EAE4;     // #E4EAF0
const RGB_DIM: COLORREF = 0x00ACA096;      // #96A0AC
const RGB_ACCENT: COLORREF = 0x00FFBE7A;   // #7ABEFF

pub fn is_open() -> bool {
    OPEN.load(Ordering::Acquire)
}

/// Returns `true` only while the settings window itself has keyboard focus, so
/// clicking back into the game lets gyro aiming work immediately even if the
/// `F4` menu stays open for live tuning.
pub fn is_focused() -> bool {
    let hwnd = MENU_HWND.load(Ordering::Acquire);
    if hwnd == 0 || !is_open() {
        return false;
    }
    unsafe { GetForegroundWindow() == hwnd as HWND }
}

/// Starts the background hotkey watcher thread.
pub fn start() {
    let _ = std::thread::Builder::new()
        .name("gyro-aim-hotkey".into())
        .spawn(|| {
            let mut prev_down = false;
            loop {
                let s = config::current();
                if let Some(vk) = s.menu_vk {
                    let down = unsafe { GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 };
                    let rising = down && !prev_down;
                    prev_down = down;
                    if rising && (is_open() || is_our_process_foreground()) {
                        let shift =
                            unsafe { GetAsyncKeyState(i32::from(VK_SHIFT)) as u16 & 0x8000 != 0 };
                        if shift {
                            let reloaded = config::reload_from_disk();
                            tracing::info!(
                                enabled = reloaded.enabled,
                                activation = ?reloaded.activation,
                                driving = ?reloaded.driving,
                                space = ?reloaded.space,
                                touch_gate = reloaded.touch_gate,
                                steering = reloaded.steering,
                                "GyroAim reloaded settings from GyroAim.ini"
                            );
                            repaint();
                        } else {
                            toggle();
                        }
                    }
                } else {
                    prev_down = false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
}

fn is_our_process_foreground() -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
    pid == std::process::id()
}

pub fn toggle() {
    if is_open() {
        close();
    } else {
        open();
    }
}

fn open() {
    OPEN.store(true, Ordering::Release);
    let existing = MENU_HWND.load(Ordering::Acquire);
        if existing != 0 {
        unsafe {
            let hwnd = existing as HWND;
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 1);
        }
        return;
    }
    if WINDOW_THREAD_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("gyro-aim-menu".into())
        .spawn(|| {
            run_window();
            MENU_HWND.store(0, Ordering::Release);
            OPEN.store(false, Ordering::Release);
            WINDOW_THREAD_RUNNING.store(false, Ordering::Release);
        });
}

fn close() {
    OPEN.store(false, Ordering::Release);
    let hwnd = MENU_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
        }
    }
}

fn repaint() {
    let hwnd = MENU_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        unsafe {
            InvalidateRect(hwnd as HWND, std::ptr::null(), 1);
        }
    }
}

pub fn item_row(settings: &Settings, index: usize) -> (&'static str, String) {
    let on_off = |b: bool| if b { "On".to_string() } else { "Off".to_string() };
    match index {
        0 => ("Gyro Aiming", on_off(settings.enabled)),
        1 => ("Horizontal Sens", format!("{}%", (settings.gain_x * 100.0).round() as i32)),
        2 => ("Vertical Sens", format!("{}%", (settings.gain_y.abs() * 100.0).round() as i32)),
        3 => ("Invert Vertical", on_off(settings.gain_y < 0.0)),
        4 => ("Activation", settings.activation.label().to_string()),
        5 => ("Driving Gyro", settings.driving.label().to_string()),
        6 => ("Gyro Space", settings.space.label().to_string()),
        7 => ("Smoothing", format!("{:.0} ms", settings.smoothing_ms)),
        8 => ("Stabilization", format!("{:.1} deg/s", settings.tightening_dps)),
        9 => ("Deadzone", format!("{:.1} deg/s", settings.deadzone_dps)),
        10 => ("Acceleration", format!("{:.2}x", settings.accel_max)),
        11 => ("Auto Calibrate", on_off(settings.auto_calibrate)),
        12 => ("Touchpad Gate", on_off(settings.touch_gate)),
        13 => ("Gyro Steering", on_off(settings.steering)),
        14 => ("Steering Sens", format!("{:.2}x", settings.steering_sensitivity)),
        15 => ("Steering Deadzone", format!("{:.1} deg", settings.steering_deadzone_deg)),
        _ => ("", String::new()),
    }
}

pub fn adjust_item(settings: &mut Settings, index: usize, dir: i32) {
    let step_f = |v: f32, delta: f32, min: f32, max: f32| (v + delta * dir as f32).clamp(min, max);
    match index {
        0 => settings.enabled = !settings.enabled,
        1 => {
            let pct = ((settings.gain_x * 100.0).round() as i32 + dir * 5).clamp(1, 300);
            settings.gain_x = pct as f32 / 100.0;
        }
        2 => {
            let sign = if settings.gain_y < 0.0 { -1.0 } else { 1.0 };
            let pct = ((settings.gain_y.abs() * 100.0).round() as i32 + dir * 5).clamp(1, 300);
            settings.gain_y = sign * pct as f32 / 100.0;
        }
        3 => settings.gain_y = -settings.gain_y,
        4 => settings.activation = settings.activation.cycle(dir),
        5 => settings.driving = settings.driving.cycle(dir),
        6 => settings.space = settings.space.cycle(dir),
        7 => settings.smoothing_ms = step_f(settings.smoothing_ms, 2.0, 0.0, 50.0),
        8 => settings.tightening_dps = step_f(settings.tightening_dps, 0.5, 0.0, 20.0),
        9 => settings.deadzone_dps = step_f(settings.deadzone_dps, 0.1, 0.0, 5.0),
        10 => settings.accel_max = step_f(settings.accel_max, 0.1, 1.0, 4.0),
        11 => settings.auto_calibrate = !settings.auto_calibrate,
        12 => settings.touch_gate = !settings.touch_gate,
        13 => settings.steering = !settings.steering,
        14 => settings.steering_sensitivity = step_f(settings.steering_sensitivity, 0.1, 0.2, 5.0),
        15 => settings.steering_deadzone_deg = step_f(settings.steering_deadzone_deg, 0.5, 0.0, 15.0),
        _ => {}
    }
}

fn run_window() {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(std::ptr::null());
        let class_name = w!("GyroAimSettingsMenu");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name,
        };
        let _ = RegisterClassW(&wc);
        let client_h = HEADER_H + STATUS_H + (ITEM_COUNT as i32) * ROW_H + FOOTER_H;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            class_name,
            w!("GyroAim Settings"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WIN_W + 16,
            client_h + 39,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null::<c_void>(),
        );
        if hwnd.is_null() {
            return;
        }
        MENU_HWND.store(hwnd as isize, Ordering::Release);
        SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);

            let bg_brush = CreateSolidBrush(RGB_BG);
            let alt_brush = CreateSolidBrush(RGB_ROW_ALT);
            let sel_brush = CreateSolidBrush(RGB_SEL);
            let hdr_brush = CreateSolidBrush(RGB_HEADER);
            let font = CreateFontW(
                -15,
                0,
                0,
                0,
                500,
                0,
                0,
                0,
                0,
                0,
                0,
                5,
                0,
                w!("Segoe UI"),
            );
            let old_font = SelectObject(hdc, font);
            SetBkMode(hdc, TRANSPARENT as i32);

            FillRect(hdc, &rc, bg_brush);

            let hdr_rc = RECT { left: 0, top: 0, right: rc.right, bottom: HEADER_H };
            FillRect(hdc, &hdr_rc, hdr_brush);
            SetTextColor(hdc, RGB_ACCENT);
            let mut title_rc = RECT { left: 16, top: 0, right: rc.right - 16, bottom: HEADER_H };
            let title = to_wide("GyroAim  •  Live Settings");
            DrawTextW(hdc, title.as_ptr(), title.len() as i32, &mut title_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            let status_rc = RECT { left: 0, top: HEADER_H, right: rc.right, bottom: HEADER_H + STATUS_H };
            FillRect(hdc, &status_rc, alt_brush);
            SetTextColor(hdc, RGB_DIM);
            let mut st_rc = RECT { left: 16, top: HEADER_H, right: rc.right - 16, bottom: HEADER_H + STATUS_H };
            let hook_label = crate::hook::status_label();
            let pad_label = crate::hid::connected_summary();
            let status_text = to_wide(&format!("Hook: {hook_label}   •   Pad: {pad_label}"));
            DrawTextW(hdc, status_text.as_ptr(), status_text.len() as i32, &mut st_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            let list_top = HEADER_H + STATUS_H;
            let settings = config::current();
            let sel = SELECTED.load(Ordering::Acquire);
            for i in 0..ITEM_COUNT {
                let top = list_top + (i as i32) * ROW_H;
                let row_rc = RECT { left: 0, top, right: rc.right, bottom: top + ROW_H };
                if i == sel {
                    FillRect(hdc, &row_rc, sel_brush);
                } else if i % 2 == 1 {
                    FillRect(hdc, &row_rc, alt_brush);
                }
                let (label, value) = item_row(&settings, i);
                SetTextColor(hdc, if i == sel { RGB_ACCENT } else { RGB_TEXT });
                let mut lrc = RECT { left: 16, top, right: rc.right - 160, bottom: top + ROW_H };
                let lw = to_wide(label);
                DrawTextW(hdc, lw.as_ptr(), lw.len() as i32, &mut lrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

                SetTextColor(hdc, RGB_TEXT);
                let mut vrc = RECT { left: rc.right - 160, top, right: rc.right - 16, bottom: top + ROW_H };
                let vw = to_wide(&if i == sel { format!("< {value} >") } else { value });
                DrawTextW(hdc, vw.as_ptr(), vw.len() as i32, &mut vrc, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
            }

            let ftr_top = list_top + (ITEM_COUNT as i32) * ROW_H;
            let ftr_rc = RECT { left: 0, top: ftr_top, right: rc.right, bottom: rc.bottom };
            FillRect(hdc, &ftr_rc, hdr_brush);
            SetTextColor(hdc, RGB_DIM);
            let mut hrc = RECT { left: 16, top: ftr_top, right: rc.right - 16, bottom: rc.bottom };
            let key = config::format_vk(settings.menu_vk);
            let hint = to_wide(&format!("↑/↓ Select   ←/→ Change   R Reload   Esc/{key} Close"));
            DrawTextW(hdc, hint.as_ptr(), hint.len() as i32, &mut hrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

            SelectObject(hdc, old_font);
            DeleteObject(font);
            DeleteObject(bg_brush);
            DeleteObject(alt_brush);
            DeleteObject(sel_brush);
            DeleteObject(hdr_brush);
            EndPaint(hwnd, &ps);
            0
        },
        WM_KEYDOWN => {
            let vk = wparam as u16;
            if vk == VK_ESCAPE {
                close();
                return 0;
            }
            if vk == VK_UP {
                let sel = SELECTED.load(Ordering::Acquire);
                SELECTED.store((sel + ITEM_COUNT - 1) % ITEM_COUNT, Ordering::Release);
                repaint();
                return 0;
            }
            if vk == VK_DOWN {
                let sel = SELECTED.load(Ordering::Acquire);
                SELECTED.store((sel + 1) % ITEM_COUNT, Ordering::Release);
                repaint();
                return 0;
            }
            if vk == VK_LEFT || vk == VK_RIGHT || vk == VK_RETURN || vk == VK_SPACE {
                let dir = if vk == VK_LEFT { -1 } else { 1 };
                let sel = SELECTED.load(Ordering::Acquire);
                let mut next = config::current();
                adjust_item(&mut next, sel, dir);
                config::update_and_save(next);
                repaint();
                return 0;
            }
            if vk == b'R' as u16 {
                let _ = config::reload_from_disk();
                repaint();
                return 0;
            }
            0
        }
        WM_LBUTTONDOWN => {
            let y = ((lparam >> 16) & 0xffff) as i16 as i32;
            let x = (lparam & 0xffff) as i16 as i32;
            let list_top = HEADER_H + STATUS_H;
            if y >= list_top && y < list_top + (ITEM_COUNT as i32) * ROW_H {
                let idx = ((y - list_top) / ROW_H) as usize;
                let prev = SELECTED.swap(idx, Ordering::AcqRel);
                if prev == idx || x >= WIN_W - 180 {
                    let dir = if x < WIN_W - 85 { -1 } else { 1 };
                    let mut next = config::current();
                    adjust_item(&mut next, idx, dir);
                    config::update_and_save(next);
                }
                repaint();
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xffff) as i16;
            let dir = if delta > 0 { 1 } else { -1 };
            let sel = SELECTED.load(Ordering::Acquire);
            let mut next = config::current();
            adjust_item(&mut next, sel, dir);
            config::update_and_save(next);
            repaint();
            0
        }
        WM_CLOSE => unsafe {
            OPEN.store(false, Ordering::Release);
            DestroyWindow(hwnd);
            0
        },
        WM_DESTROY => unsafe {
            OPEN.store(false, Ordering::Release);
            MENU_HWND.store(0, Ordering::Release);
            PostQuitMessage(0);
            0
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_adjusts_and_formats_all_items() {
        let mut s = Settings::default();
        for i in 0..ITEM_COUNT {
            let (label, value) = item_row(&s, i);
            assert!(!label.is_empty());
            assert!(!value.is_empty());
        }
        adjust_item(&mut s, 0, 1);
        assert!(!s.enabled);
        adjust_item(&mut s, 1, 2);
        assert!((s.gain_x - 1.10).abs() < 1e-5);
        adjust_item(&mut s, 4, 1);
        assert_eq!(s.activation, config::ActivationMode::WeaponHeld);
        adjust_item(&mut s, 12, 1);
        assert!(s.touch_gate);
        adjust_item(&mut s, 13, 1);
        assert!(s.steering);
    }
}
