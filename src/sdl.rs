// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional SDL3.dll sensor reader for non-Sony motion controllers (Switch Pro,
//! Steam Deck, 8BitDo, etc.) using non-destructive `SDL_GetGamepadSensorData`.
//! Skips Sony VID `0x054C` because `hid.rs` handles DualShock 4 & DualSense
//! directly at native HID report rates.

use std::ffi::{CStr, c_char, c_void};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::w;

use crate::config;
use crate::input;
use crate::gyro::{ImuCalibration, Motion, Tracker};

const SONY_VID: u16 = 0x054C;
const SDL_INIT_GAMEPAD: u32 = 0x0000_2000;
const SDL_SENSOR_ACCEL: i32 = 1;
const SDL_SENSOR_GYRO: i32 = 2;
const SDL_GAMEPAD_BUTTON_RIGHT_STICK: i32 = 8;
const SDL_GAMEPAD_AXIS_LEFT_TRIGGER: i32 = 4;

/// `SDL_GamepadButton` values (positional, so `WEST` is X on an Xbox layout).
const SDL_MENU_BUTTONS: [(i32, u32); 10] = [
    (10, input::RB),    // RIGHT_SHOULDER
    (0, input::A),      // SOUTH
    (1, input::B),      // EAST
    (2, input::X),      // WEST
    (3, input::Y),      // NORTH
    (4, input::VIEW),   // BACK
    (11, input::UP),    // DPAD_UP
    (12, input::DOWN),  // DPAD_DOWN
    (13, input::LEFT),  // DPAD_LEFT
    (14, input::RIGHT), // DPAD_RIGHT
];

struct SdlApi {
    init_sub_system: unsafe extern "C" fn(u32) -> bool,
    get_gamepads: unsafe extern "C" fn(*mut i32) -> *mut u32,
    free: unsafe extern "C" fn(*mut c_void),
    open_gamepad: unsafe extern "C" fn(u32) -> *mut c_void,
    close_gamepad: unsafe extern "C" fn(*mut c_void),
    get_name: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    get_vendor: Option<unsafe extern "C" fn(*mut c_void) -> u16>,
    get_button: unsafe extern "C" fn(*mut c_void, i32) -> bool,
    get_axis: unsafe extern "C" fn(*mut c_void, i32) -> i16,
    has_sensor: unsafe extern "C" fn(*mut c_void, i32) -> bool,
    set_sensor_enabled: unsafe extern "C" fn(*mut c_void, i32, bool) -> bool,
    get_sensor_data: unsafe extern "C" fn(*mut c_void, i32, *mut f32, i32) -> bool,
}

struct SdlPad {
    id: u32,
    handle: *mut c_void,
    tracker: Tracker,
    has_accel: bool,
}

static SDL_MOTION: LazyLock<Mutex<Option<Motion>>> = LazyLock::new(Mutex::default);
static HAS_CONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn has_connected_pad() -> bool {
    HAS_CONNECTED.load(std::sync::atomic::Ordering::Acquire)
}

pub fn start() {
    let _ = std::thread::Builder::new()
        .name("gyro-sdl-poll".into())
        .spawn(move || {
            // Wait up to 30 s for VODKA (if configured for SDL) to load SDL3.dll.
            let Some(api) = (0..60).find_map(|_| {
                let api = load_existing_sdl();
                if api.is_none() {
                    std::thread::sleep(Duration::from_millis(500));
                }
                api
            }) else {
                tracing::debug!("SDL3.dll not loaded in process; SDL motion reader idle");
                return;
            };
            unsafe {
                let _ = (api.init_sub_system)(SDL_INIT_GAMEPAD);
            }
            let mut pads: Vec<SdlPad> = Vec::new();
            let mut last_scan = Instant::now() - Duration::from_secs(5);
            let mut last_rev = config::revision();
            loop {
                let rev = config::revision();
                if rev != last_rev {
                    last_rev = rev;
                    let latest = config::current();
                    for pad in &mut pads {
                        pad.tracker.set_settings(latest);
                    }
                }
                if last_scan.elapsed() >= Duration::from_secs(2) {
                    last_scan = Instant::now();
                    rescan(&api, &mut pads);
                }
                let now = Instant::now();
                for pad in &mut pads {
                    let mut gyro_rad = [0.0f32; 3];
                    if !unsafe { (api.get_sensor_data)(pad.handle, SDL_SENSOR_GYRO, gyro_rad.as_mut_ptr(), 3) } {
                        continue;
                    }
                    let accel = if pad.has_accel {
                        let mut a = [0.0f32; 3];
                        unsafe { (api.get_sensor_data)(pad.handle, SDL_SENSOR_ACCEL, a.as_mut_ptr(), 3) }.then_some(a)
                    } else {
                        None
                    };
                    let l2 = (unsafe { (api.get_axis)(pad.handle, SDL_GAMEPAD_AXIS_LEFT_TRIGGER) }.max(0) as f32 / 32767.0).clamp(0.0, 1.0);
                    let r3 = unsafe { (api.get_button)(pad.handle, SDL_GAMEPAD_BUTTON_RIGHT_STICK) };
                    let menu = SDL_MENU_BUTTONS
                        .iter()
                        .filter(|(b, _)| unsafe { (api.get_button)(pad.handle, *b) })
                        .fold(0, |acc, (_, ours)| acc | ours);
                    input::publish(input::Source::Sdl, u64::from(pad.id), menu);
                    let motion = pad.tracker.sample_sdl_ts(gyro_rad, accel, 0, l2, r3, now);
                    Motion::record(&mut SDL_MOTION.lock().unwrap_or_else(PoisonError::into_inner), motion);
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        });
}

pub fn take_gyro() -> [f32; 2] {
    let now = Instant::now();
    SDL_MOTION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .map(|m| m.drain(now))
        .unwrap_or([0.0; 2])
}

fn rescan(api: &SdlApi, pads: &mut Vec<SdlPad>) {
    let mut count = 0i32;
    let ptr = unsafe { (api.get_gamepads)(&mut count) };
    if ptr.is_null() {
        return;
    }
    let ids = if count > 0 {
        unsafe { std::slice::from_raw_parts(ptr, count as usize).to_vec() }
    } else {
        Vec::new()
    };
    unsafe { (api.free)(ptr.cast()) };
    pads.retain(|p| {
        let keep = ids.contains(&p.id);
        if !keep {
            input::forget(input::Source::Sdl, u64::from(p.id));
            unsafe { (api.close_gamepad)(p.handle) };
        }
        keep
    });
    for id in ids {
        if pads.iter().any(|p| p.id == id) {
            continue;
        }
        let handle = unsafe { (api.open_gamepad)(id) };
        if handle.is_null() {
            continue;
        }
        if let Some(get_vendor) = api.get_vendor
            && unsafe { get_vendor(handle) } == SONY_VID
        {
            unsafe { (api.close_gamepad)(handle) };
            continue;
        }
        let has_gyro = unsafe { (api.has_sensor)(handle, SDL_SENSOR_GYRO) }
            && unsafe { (api.set_sensor_enabled)(handle, SDL_SENSOR_GYRO, true) };
        if !has_gyro {
            unsafe { (api.close_gamepad)(handle) };
            continue;
        }
        let has_accel = unsafe { (api.has_sensor)(handle, SDL_SENSOR_ACCEL) }
            && unsafe { (api.set_sensor_enabled)(handle, SDL_SENSOR_ACCEL, true) };
        let name = unsafe {
            let p = (api.get_name)(handle);
            if p.is_null() { "SDL gamepad".into() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        tracing::info!(id, name = %name, has_accel, "GyroAim enabled SDL3 gyro sensor");
        pads.push(SdlPad {
            id,
            handle,
            tracker: Tracker::new(ImuCalibration::default(), config::current()),
            has_accel,
        });
    }
    HAS_CONNECTED.store(!pads.is_empty(), std::sync::atomic::Ordering::Release);
}

fn load_existing_sdl() -> Option<SdlApi> {
    unsafe {
        let module = GetModuleHandleW(w!("SDL3.dll"));
        if module.is_null() {
            return None;
        }
        macro_rules! get {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(module, concat!($name, "\0").as_ptr())?)
            };
        }
        Some(SdlApi {
            init_sub_system: get!("SDL_InitSubSystem"),
            get_gamepads: get!("SDL_GetGamepads"),
            free: get!("SDL_free"),
            open_gamepad: get!("SDL_OpenGamepad"),
            close_gamepad: get!("SDL_CloseGamepad"),
            get_name: get!("SDL_GetGamepadName"),
            get_vendor: GetProcAddress(module, c"SDL_GetGamepadVendor".as_ptr().cast())
                .map(|f| std::mem::transmute::<_, unsafe extern "C" fn(*mut c_void) -> u16>(f)),
            get_button: get!("SDL_GetGamepadButton"),
            get_axis: get!("SDL_GetGamepadAxis"),
            has_sensor: get!("SDL_GamepadHasSensor"),
            set_sensor_enabled: get!("SDL_SetGamepadSensorEnabled"),
            get_sensor_data: get!("SDL_GetGamepadSensorData"),
        })
    }
}
