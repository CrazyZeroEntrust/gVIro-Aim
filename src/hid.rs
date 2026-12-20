// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only Windows HID scanner and reader threads for DualShock 4, DualSense,
//! DualSense Edge, and Sony's DS4 wireless adapter (USB + Bluetooth).

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData, HidD_GetAttributes,
    HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData, HidD_GetSerialNumberString,
    HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
use windows_sys::Win32::System::Threading::CreateEventW;

use crate::config;
use crate::input;
use crate::gyro::{self, ImuCalibration, Motion, Sony, Tracker};
use crate::steering;
use crate::touchpad;

const SCAN_INTERVAL: Duration = Duration::from_secs(2);
const QUIET_MS: u32 = 250;

struct Pad {
    id: u64,
    name: &'static str,
    path: Vec<u16>,
    mac: Option<[u8; 6]>,
    last_report: Option<Instant>,
    motion: Option<Motion>,
}

static PADS: LazyLock<Mutex<Vec<Pad>>> = LazyLock::new(Mutex::default);
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn connected_summary() -> String {
    let pads = PADS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(p) = pads.iter().find(|p| p.last_report.is_some()).or_else(|| pads.first()) {
        p.name.to_string()
    } else if crate::sdl::has_connected_pad() {
        "SDL3 pad".to_string()
    } else {
        "None".to_string()
    }
}

pub fn start() {
    let _ = std::thread::Builder::new()
        .name("gyro-hid-scan".into())
        .spawn(move || loop {
            scan();
            std::thread::sleep(SCAN_INTERVAL);
        });
}

/// Drains all Sony HID pads so switching pads never replays old motion.
pub fn take_gyro() -> [f32; 2] {
    let now = Instant::now();
    let mut delta = [0.0; 2];
    let mut pads = PADS.lock().unwrap_or_else(PoisonError::into_inner);
    let active = pads
        .iter()
        .find(|p| p.last_report.is_some())
        .map(|p| p.id);
    for pad in pads.iter_mut() {
        if let Some(motion) = pad.motion.as_mut() {
            let angle = motion.drain(now);
            if Some(pad.id) == active {
                delta = angle;
            }
        }
    }
    delta
}

fn scan() {
    for path in hid_paths() {
        let lower = String::from_utf16_lossy(&path).to_ascii_lowercase();
        if !lower.contains("054c") {
            continue;
        }
        if PADS.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|p| p.path == path) {
            continue;
        }
        let Some((handle, mut input_len, mut feat_len, kind, dongle)) = open(&path) else {
            continue;
        };
        if input_len == 0 {
            input_len = 78;
        }
        if feat_len == 0 {
            feat_len = 64;
        }
        let bluetooth = lower.contains("{00001124-") || input_len > 64;
        let mut feat = vec![0u8; feat_len];
        let got_full = feature(handle, kind.full_reports_feature(), &mut feat);
        let cal = if kind == Sony::DualShock4 && bluetooth {
            let mut bt_cal = vec![0u8; feat_len];
            if feature(handle, 0x05, &mut bt_cal) {
                ImuCalibration::from_feature(kind, &bt_cal, true, dongle)
            } else if got_full {
                ImuCalibration::from_feature(kind, &feat, true, dongle)
            } else {
                ImuCalibration::default()
            }
        } else if got_full {
            ImuCalibration::from_feature(kind, &feat, bluetooth, dongle)
        } else {
            ImuCalibration::default()
        };
        let mac = address(handle, kind, bluetooth, &mut feat);
        let id = {
            let mut pads = PADS.lock().unwrap_or_else(PoisonError::into_inner);
            if mac.is_some() && pads.iter().any(|p| p.mac == mac) {
                None
            } else {
                let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                pads.push(Pad {
                    id,
                    name: kind.name(),
                    path: path.clone(),
                    mac,
                    last_report: None,
                    motion: None,
                });
                Some(id)
            }
        };
        let Some(id) = id else {
            unsafe { CloseHandle(handle) };
            continue;
        };
        tracing::info!(pad = kind.name(), bluetooth, got_full, input_len, feat_len, "GyroAim connected Sony HID pad");
        let latest = config::current();
        let tracker = Tracker::new(cal, latest);
        let tilt = steering::Tilt::from_settings(latest);
        let raw = handle as usize;
        if std::thread::Builder::new()
            .name("gyro-hid-reader".into())
            .spawn(move || read_loop(raw as HANDLE, id, kind, dongle, bluetooth, input_len, tracker, tilt))
            .is_err()
        {
            steering::forget(id);
            PADS.lock().unwrap_or_else(PoisonError::into_inner).retain(|p| p.id != id);
            unsafe { CloseHandle(handle) };
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn read_loop(
    handle: HANDLE,
    id: u64,
    kind: Sony,
    dongle: bool,
    bluetooth: bool,
    input_len: usize,
    mut tracker: Tracker,
    mut tilt: steering::Tilt,
) {
    let mut last_rev = config::revision();
    let mut last_full_retry = Instant::now();
    let mut logged_short = false;
    let mut buf = vec![0u8; input_len];
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if !event.is_null() {
        loop {
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let mut got = 0u32;
            let started = unsafe {
                ReadFile(handle, buf.as_mut_ptr(), buf.len() as u32, std::ptr::null_mut(), &mut overlapped)
            };
            if started == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                tracing::warn!(pad = kind.name(), error = unsafe { GetLastError() }, "GyroAim HID ReadFile failed");
                break;
            }
            let done = loop {
                let ok = unsafe { GetOverlappedResultEx(handle, &overlapped, &mut got, QUIET_MS, 0) };
                if ok != 0 {
                    break got > 0;
                }
                if unsafe { GetLastError() } != WAIT_TIMEOUT {
                    break false;
                }
            };
            if !done {
                unsafe {
                    CancelIoEx(handle, &overlapped);
                    GetOverlappedResult(handle, &overlapped, &mut got, 1);
                }
                break;
            }
            let report = &buf[..got as usize];
            if dongle && report.len() >= 64 && report[0] == 0x01 && report[31] & 0x04 != 0 {
                continue;
            }
            // Retry switching Bluetooth pads to full sensor reports (0x11 / 0x31) if still receiving short 0x01 packets.
            if bluetooth && report.first() == Some(&0x01) {
                if !logged_short {
                    logged_short = true;
                    tracing::warn!(pad = kind.name(), len = report.len(), "GyroAim BT pad sending short 0x01 report without IMU; retrying full report feature");
                }
                if last_full_retry.elapsed() >= Duration::from_secs(2) {
                    last_full_retry = Instant::now();
                    let mut feat = vec![0u8; 64];
                    let _ = feature(handle, kind.full_reports_feature(), &mut feat);
                }
            }
            if let Some(ParsedButtons { l2, r3, menu }) = parse_buttons(kind, report, bluetooth) {
                input::publish(input::Source::Hid, id, menu);
                let rev = config::revision();
                if rev != last_rev {
                    last_rev = rev;
                    let latest = config::current();
                    tracker.set_settings(latest);
                    tilt.set_settings(latest);
                }
                let now = Instant::now();
                let (touch, clicked) = touchpad::parse_report(kind, report, bluetooth);
                let (motion, imu) = tracker.sample_sony_full(
                    kind,
                    report,
                    bluetooth,
                    l2,
                    r3,
                    touch.any_touch(),
                    now,
                );
                if let Some((cal_gyro, accel_g, dt_s)) = imu {
                    tilt.update(id, cal_gyro, accel_g, dt_s, &touch, clicked, now);
                }
                let mut pads = PADS.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(pad) = pads.iter_mut().find(|p| p.id == id) {
                    pad.last_report = Some(now);
                    Motion::record(&mut pad.motion, motion);
                }
            }
        }
        unsafe { CloseHandle(event) };
    }
    steering::forget(id);
    input::forget(input::Source::Hid, id);
    PADS.lock().unwrap_or_else(PoisonError::into_inner).retain(|p| p.id != id);
    unsafe { CloseHandle(handle) };
    tracing::info!(pad = kind.name(), bluetooth, "GyroAim disconnected Sony HID pad");
}

struct ParsedButtons {
    l2: f32,
    r3: bool,
    /// Menu navigation buttons (see [`input`]).
    menu: u32,
}

fn parse_buttons(pad: Sony, report: &[u8], bluetooth: bool) -> Option<ParsedButtons> {
    let report_id = *report.first()?;
    let (triggers, buttons) = match (pad, report_id, bluetooth) {
        (Sony::DualSense, 0x01, false) => (5, 8),
        (Sony::DualSense, 0x31, true) => (6, 9),
        (Sony::DualSense, 0x01, true) => (8, 5),
        (Sony::DualShock4, 0x01, _) => (8, 5),
        (Sony::DualShock4, 0x11, _) => (10, 7),
        _ => return None,
    };
    if report.len() <= triggers || report.len() <= buttons + 1 {
        return None;
    }
    let l2 = f32::from(report[triggers]) / 255.0;
    let r3 = (report[buttons + 1] & 0x80) != 0;
    let _ = gyro::RIGHT_STICK_BUTTON;
    let menu = input::from_sony(report[buttons], report[buttons + 1]);
    Some(ParsedButtons { l2, r3, menu })
}

fn feature(handle: HANDLE, id: u8, buffer: &mut [u8]) -> bool {
    if buffer.is_empty() {
        return false;
    }
    buffer.fill(0);
    buffer[0] = id;
    unsafe { HidD_GetFeature(handle, buffer.as_mut_ptr().cast(), buffer.len() as u32) }
}

fn address(handle: HANDLE, pad: Sony, bluetooth: bool, buffer: &mut [u8]) -> Option<[u8; 6]> {
    if pad == Sony::DualShock4 && bluetooth {
        let mut serial = [0u16; 128];
        let ok = unsafe {
            HidD_GetSerialNumberString(handle, serial.as_mut_ptr().cast(), size_of_val(&serial) as u32)
        };
        if !ok {
            return None;
        }
        let end = serial.iter().position(|&c| c == 0).unwrap_or(serial.len());
        let text = String::from_utf16_lossy(&serial[..end]);
        let hex: String = text.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() != 12 {
            return None;
        }
        let mut out = [0u8; 6];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
        }
        return Some(out);
    }
    let id = match pad {
        Sony::DualShock4 => 0x12,
        Sony::DualSense => 0x09,
    };
    if !feature(handle, id, buffer) {
        return None;
    }
    let mac: [u8; 6] = buffer.get(1..7)?.try_into().ok()?;
    (mac != [0; 6]).then_some(mac)
}

fn open(path: &[u16]) -> Option<(HANDLE, usize, usize, Sony, bool)> {
    let mut name = path.to_vec();
    name.push(0);
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut attrs = HIDD_ATTRIBUTES { Size: size_of::<HIDD_ATTRIBUTES>() as u32, ..Default::default() };
    let kind = unsafe { HidD_GetAttributes(handle, &mut attrs) }
        .then(|| Sony::of(attrs.VendorID, attrs.ProductID))
        .flatten();
    if let Some(kind) = kind {
        let mut preparsed = 0;
        if unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } {
            let mut caps = HIDP_CAPS::default();
            let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
            unsafe { HidD_FreePreparsedData(preparsed) };
            if status == HIDP_STATUS_SUCCESS {
                let dongle = attrs.VendorID == 0x054C && attrs.ProductID == 0x0BA0;
                return Some((
                    handle,
                    usize::from(caps.InputReportByteLength),
                    usize::from(caps.FeatureReportByteLength),
                    kind,
                    dongle,
                ));
            }
        }
    }
    unsafe { CloseHandle(handle) };
    None
}

fn hid_paths() -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    unsafe {
        let mut guid = std::mem::zeroed();
        HidD_GetHidGuid(&mut guid);
        let list = SetupDiGetClassDevsW(&guid, std::ptr::null(), std::ptr::null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if list == INVALID_HANDLE_VALUE as isize {
            return paths;
        }
        let mut index = 0u32;
        loop {
            let mut iface: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
            iface.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(list, std::ptr::null(), &guid, index, &mut iface) == 0 {
                break;
            }
            index += 1;
            let mut need = 0u32;
            SetupDiGetDeviceInterfaceDetailW(list, &mut iface, std::ptr::null_mut(), 0, &mut need, std::ptr::null_mut());
            if need == 0 || need > 8192 {
                continue;
            }
            let mut buf = vec![0u16; (need as usize).div_ceil(2)];
            let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(list, &mut iface, detail, need, std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
                let start = 2; // skip cbSize (4 bytes)
                let end = buf[start..].iter().position(|&c| c == 0).unwrap_or(buf.len() - start);
                paths.push(buf[start..start + end].to_vec());
            }
        }
        SetupDiDestroyDeviceInfoList(list);
    }
    paths
}
