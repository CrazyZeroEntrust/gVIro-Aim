// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone native VODKA mod (`mods/GyroAim.dll`) providing pure-Rust 6-DOF
//! gyro aiming for DualShock 4, DualSense / DualSense Edge, and SDL3 motion pads.
//!
//! No VODKA fork or ViceHook installation is required. When ViceHook is loaded,
//! its `getGameBase` / `getGameVersion` helpers are used as a fast path.
#![allow(non_snake_case)]

pub mod config;
pub mod game;
pub mod gyro;
pub mod hid;
pub mod hook;
pub mod input;
pub mod menu;
pub mod remap;
pub mod sdl;
pub mod steering;
pub mod touchpad;
pub mod trackpad_haptics;
pub mod update;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleFileNameW,
    GetModuleHandleExW,
};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;

const NAME: &str = "GyroAim";
static STARTED: AtomicBool = AtomicBool::new(false);

fn mod_dir(module: HMODULE) -> Option<PathBuf> {
    let mut buf = [0u16; 2048];
    let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    use std::os::windows::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])).parent()?.to_path_buf())
}

fn init(module_raw: usize) {
    let dir = mod_dir(module_raw as HMODULE).unwrap_or_else(|| PathBuf::from("."));
    if let Ok(file) = std::fs::File::create(dir.join(format!("{NAME}.log"))) {
        let _ = tracing_subscriber::fmt()
            .with_writer(Mutex::new(file))
            .with_ansi(false)
            .with_target(false)
            .try_init();
    }
    let ini_path = dir.join(format!("{NAME}.ini"));
    let settings = config::Settings::load(&ini_path);
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        enabled = settings.enabled,
        activation = ?settings.activation,
        driving = ?settings.driving,
        space = ?settings.space,
        smoothing_ms = settings.smoothing_ms,
        tightening_dps = settings.tightening_dps,
        deadzone_dps = settings.deadzone_dps,
        accel = settings.accel_max,
        auto_calibrate = settings.auto_calibrate,
        touch_gate = settings.touch_gate,
        steering = settings.steering,
        menu_key = %config::format_vk(settings.menu_vk),
        "{NAME} initialized"
    );
    let remap_path = dir.join("GyroRemap.ini");
    remap::load(&remap_path);
    {
        let (radio, probe) = remap::hud_settings();
        game::configure_hud(radio, probe);
    }
    menu::start();
    hid::start();
    sdl::start();
    update::start();
    if !settings.enabled {
        tracing::info!(
            "{NAME} started disabled (press {}{} to enable live)",
            config::format_vk(settings.menu_vk),
            if settings.controller_shortcut { " or View + D-pad down" } else { "" }
        );
    }

    match hook::wait_and_install() {
        Ok(base) => {
            tracing::info!(base = format_args!("{base:#x}"), "{NAME} hooked look_pull (build 1.0.2.1)");
        }
        Err(err) => {
            hook::mark_failed();
            tracing::warn!(%err, "{NAME} could not install look_pull hook; gyro stays idle and only `any` remap rules apply");
            // The game can't be read, so the remap context stays unknown; keep
            // picking up edits to the rules.
            loop {
                std::thread::sleep(Duration::from_secs(2));
                remap::reload_if_changed(&remap_path);
            }
        }
    }

    // The game may load XInput after the camera hook is in: keep trying.
    let mut xinput_hooked = steering::install_xinput_hook();
    let mut last_xinput_try = std::time::Instant::now();
    let mut last_remap_check = std::time::Instant::now();
    let mut last_ctx: Option<(bool, bool, bool, bool)> = None;
    let mut last_probe = std::time::Instant::now();
    let mut last_stats = std::time::Instant::now();

    loop {
        if !xinput_hooked && last_xinput_try.elapsed() >= Duration::from_secs(2) {
            last_xinput_try = std::time::Instant::now();
            xinput_hooked = steering::install_xinput_hook();
        }
        if last_remap_check.elapsed() >= Duration::from_secs(2) {
            last_remap_check = std::time::Instant::now();
            remap::reload_if_changed(&remap_path);
            let (radio, probe) = remap::hud_settings();
            game::configure_hud(radio, probe);
        }
        let cur = config::current();
        let (driving, blocked) = game::refresh_context();
        let (radio, wheel) = {
            let gc = gyro::game_ctx();
            (gc.radio, gc.wheel)
        };
        if last_ctx != Some((driving, blocked, radio, wheel)) {
            last_ctx = Some((driving, blocked, radio, wheel));
            tracing::info!(driving, blocked, radio, wheel, "GyroAim context changed");
        }
        if last_probe.elapsed() >= Duration::from_millis(250) {
            last_probe = std::time::Instant::now();
            game::probe_hud_changes();
        }
        if last_stats.elapsed() >= Duration::from_secs(15) {
            last_stats = std::time::Instant::now();
            tracing::info!(calls = ?steering::xinput_call_counts(), "GyroAim XInputGetState calls per slot");
        }
        steering::update_context(cur.steering, driving, blocked, std::time::Instant::now());
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[unsafe(no_mangle)]
#[allow(non_snake_case)]
pub extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH && !STARTED.swap(true, Ordering::AcqRel) {
        // Pin the module because our MinHook detour stays installed for process lifetime.
        let mut pinned: HMODULE = std::ptr::null_mut();
        unsafe {
            let _ = GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                module as *const u16,
                &mut pinned,
            );
        }
        let raw = module as usize;
        let _ = std::thread::Builder::new()
            .name("gyro-aim-init".into())
            .spawn(move || init(raw));
    }
    1
}
