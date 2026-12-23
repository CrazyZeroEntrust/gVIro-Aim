// SPDX-License-Identifier: GPL-3.0-or-later
//! Gravity-based gyro steering wheel (ported from `joisful/vodka-dualsense`).
//! Tilting the controller left/right against gravity produces a drift-free
//! steering value `[-1.0, 1.0]` invariant to pitch/grip angle.
//! Recenters automatically when entering a driving seat and on a two-finger
//! touchpad tap.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use minhook::MinHook;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::w;

use crate::config::Settings;
use crate::touchpad::{TouchPackets, TwoFingerTap};

const SETTLE_S: f32 = 0.4;
const STALE: Duration = Duration::from_millis(250);
const OUT_RESET: Duration = Duration::from_millis(500);

static LIVE: AtomicBool = AtomicBool::new(false);
static RECENTER_GEN: AtomicU32 = AtomicU32::new(0);
static LAST_IN_SEAT: AtomicBool = AtomicBool::new(false);
static LEFT_SEAT_AT: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(Mutex::default);
static PADS: LazyLock<Mutex<Vec<(u64, f32, Instant)>>> = LazyLock::new(Mutex::default);

type XInputGetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
static ORIG_XINPUT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static XI_CALLS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static INJECT_LOGS: AtomicU32 = AtomicU32::new(0);

/// `(last change made to the pad state, packet number offset)`.
static PACKET: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// Amount to add to the packet number: goes up by one each time the remap
/// layer's change to the pad state differs from the previous call's, because
/// games may skip a state whose packet number has not moved.
fn packet_offset(last: &mut (u32, u32), change: u32) -> u32 {
    if last.0 != change {
        *last = (change, last.1.wrapping_add(1));
    }
    last.1
}

/// How many times the game (or its layer) has called the hooked `XInputGetState`, per slot.
pub fn xinput_call_counts() -> [u32; 4] {
    [0, 1, 2, 3].map(|i| XI_CALLS[i].load(Ordering::Relaxed))
}

#[repr(C)]
#[derive(Default)]
struct XInputGamepad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    thumb_lx: i16,
    thumb_ly: i16,
    thumb_rx: i16,
    thumb_ry: i16,
}

#[repr(C)]
#[derive(Default)]
struct XInputState {
    packet_number: u32,
    gamepad: XInputGamepad,
}

/// Whether steering is actively controlling a vehicle (gyro aiming should pause).
pub fn is_live() -> bool {
    LIVE.load(Ordering::Acquire)
}

/// Refreshes driver-seat lifecycle for automatic recentering and aim suppression.
pub fn update_context(enabled: bool, in_driving_seat: bool, blocked: bool, now: Instant) {
    if !enabled {
        LIVE.store(false, Ordering::Release);
        LAST_IN_SEAT.store(false, Ordering::Release);
        return;
    }
    let active = in_driving_seat && !blocked;
    LIVE.store(active, Ordering::Release);

    let was_in = LAST_IN_SEAT.swap(in_driving_seat, Ordering::AcqRel);
    if !in_driving_seat {
        if was_in {
            *LEFT_SEAT_AT.lock().unwrap_or_else(PoisonError::into_inner) = Some(now);
        }
        return;
    }
    let left_at = LEFT_SEAT_AT.lock().unwrap_or_else(PoisonError::into_inner).take();
    if !was_in && left_at.is_none_or(|t| now.saturating_duration_since(t) >= OUT_RESET) {
        RECENTER_GEN.fetch_add(1, Ordering::Release);
    }
}

pub fn forget(id: u64) {
    PADS.lock().unwrap_or_else(PoisonError::into_inner).retain(|p| p.0 != id);
}

pub fn current_value() -> f32 {
    if !is_live() {
        return 0.0;
    }
    let now = Instant::now();
    PADS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|p| now.saturating_duration_since(p.2) < STALE)
        .max_by_key(|p| p.2)
        .map_or(0.0, |p| p.1)
}

/// Converts a tilt angle (degrees right of center) into steering `[-1.0, 1.0]`.
pub fn wheel_curve(tilt_deg: f32, deadzone_deg: f32, lock_deg: f32, sensitivity: f32) -> f32 {
    let span = (lock_deg - deadzone_deg).max(1.0);
    let past = (tilt_deg.abs() - deadzone_deg).max(0.0) * tilt_deg.signum();
    (past * sensitivity / span).clamp(-1.0, 1.0)
}

/// Per-controller gravity-fused tilt tracker.
pub struct Tilt {
    up: Option<[f32; 3]>,
    center_deg: Option<f32>,
    seen_gen: u32,
    tap: TwoFingerTap,
    deadzone_deg: f32,
    lock_deg: f32,
    sensitivity: f32,
    enabled: bool,
}

impl Tilt {
    pub fn from_settings(s: Settings) -> Self {
        Self {
            up: None,
            center_deg: None,
            seen_gen: RECENTER_GEN.load(Ordering::Acquire),
            tap: TwoFingerTap::default(),
            deadzone_deg: s.steering_deadzone_deg,
            lock_deg: s.steering_lock_deg,
            sensitivity: s.steering_sensitivity,
            enabled: s.steering,
        }
    }

    pub fn set_settings(&mut self, s: Settings) {
        self.deadzone_deg = s.steering_deadzone_deg;
        self.lock_deg = s.steering_lock_deg;
        self.sensitivity = s.steering_sensitivity;
        self.enabled = s.steering;
    }

    pub fn update(
        &mut self,
        id: u64,
        gyro_dps: [f32; 3],
        accel_g: [f32; 3],
        dt_s: f32,
        touch: &TouchPackets,
        clicked: bool,
        now: Instant,
    ) {
        if !self.enabled {
            return;
        }
        let tapped = self.tap.update(touch, clicked, now) && is_live();
        let Some(tilt_deg) = self.tilt_deg(gyro_dps, accel_g, dt_s) else {
            return;
        };
        let recenter_gen = RECENTER_GEN.load(Ordering::Acquire);
        if tapped || recenter_gen != self.seen_gen || self.center_deg.is_none() {
            self.seen_gen = recenter_gen;
            self.center_deg = Some(tilt_deg);
            if tapped {
                tracing::info!("GyroAim recentered gyro steering (two-finger touchpad tap)");
            }
        }
        let turned = wheel_curve(
            tilt_deg - self.center_deg.unwrap_or(tilt_deg),
            self.deadzone_deg,
            self.lock_deg,
            self.sensitivity,
        );
        let mut pads = PADS.lock().unwrap_or_else(PoisonError::into_inner);
        match pads.iter_mut().find(|p| p.0 == id) {
            Some(entry) => *entry = (id, turned, now),
            None => pads.push((id, turned, now)),
        }
    }

    fn tilt_deg(&mut self, gyro_dps: [f32; 3], accel_g: [f32; 3], dt_s: f32) -> Option<f32> {
        let force = (accel_g[0] * accel_g[0] + accel_g[1] * accel_g[1] + accel_g[2] * accel_g[2]).sqrt();
        let steady = (0.7..1.3).contains(&force);
        let up = match (self.up, dt_s > 0.0 && dt_s <= 0.1) {
            (Some(up), true) => {
                let to_rad = std::f32::consts::PI / 180.0 * dt_s;
                let w = [gyro_dps[0] * to_rad, gyro_dps[1] * to_rad, gyro_dps[2] * to_rad];
                let turned = [
                    up[0] - (w[1] * up[2] - w[2] * up[1]),
                    up[1] - (w[2] * up[0] - w[0] * up[2]),
                    up[2] - (w[0] * up[1] - w[1] * up[0]),
                ];
                let share = if steady { 1.0 - (-dt_s / SETTLE_S).exp() } else { 0.0 };
                let denom = force.max(0.1);
                [0, 1, 2].map(|i| turned[i] + (accel_g[i] / denom - turned[i]) * share)
            }
            _ if steady => accel_g,
            _ => return None,
        };
        let len = (up[0] * up[0] + up[1] * up[1] + up[2] * up[2]).sqrt();
        if !len.is_finite() || len < 0.1 {
            self.up = None;
            return None;
        }
        let up = [up[0] / len, up[1] / len, up[2] / len];
        self.up = Some(up);
        Some((-up[0]).atan2(up[1].hypot(up[2])).to_degrees())
    }
}

unsafe extern "system" fn xinput_get_state_detour(user_index: u32, state: *mut XInputState) -> u32 {
    let orig_addr = ORIG_XINPUT.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 1167; // ERROR_DEVICE_NOT_CONNECTED
    }
    let orig: XInputGetStateFn = unsafe { std::mem::transmute(orig_addr) };
    let res = unsafe { orig(user_index, state) };
    if let Some(calls) = XI_CALLS.get(user_index as usize)
        && calls.fetch_add(1, Ordering::Relaxed) == 0
    {
        let buttons = if res == 0 && !state.is_null() { unsafe { (*state).gamepad.buttons } } else { 0 };
        tracing::info!(user_index, result = res, buttons = format_args!("{buttons:#06x}"), "GyroAim XInputGetState first call");
    }
    if res != 0 || state.is_null() {
        return res;
    }
    if crate::menu::is_open() {
        // The menu is driven with the D-pad / A / B: keep those presses (and
        // the sticks) from also reaching the game. Flipping the top bit of the
        // packet number makes the game re-read the real state once it closes.
        unsafe {
            (*state).packet_number ^= 0x8000_0000;
            (*state).gamepad = XInputGamepad::default();
        }
        return res;
    }
    if user_index == 0 {
        // Context-aware remap of extra inputs (grips, trackpads) onto Xbox buttons.
        let (injected, change) = unsafe {
            let gp = &mut (*state).gamepad;
            let (buttons, lt, rt) = (gp.buttons, gp.left_trigger, gp.right_trigger);
            let injected = crate::remap::apply(
                &mut gp.buttons,
                &mut gp.left_trigger,
                &mut gp.right_trigger,
                crate::gyro::game_ctx(),
            );
            let change = u32::from(buttons ^ gp.buttons)
                | u32::from(lt != gp.left_trigger) << 16
                | u32::from(rt != gp.right_trigger) << 17;
            (injected, change)
        };
        if injected {
            if INJECT_LOGS.fetch_add(1, Ordering::Relaxed) < 10 {
                tracing::info!(
                    driving = crate::gyro::driving_seat(),
                    blocked = crate::gyro::world_paused(),
                    buttons = format_args!("{:#06x}", unsafe { (*state).gamepad.buttons }),
                    "GyroAim remap injected into XInput slot 0"
                );
            }
        }
        let offset = packet_offset(&mut PACKET.lock().unwrap_or_else(|e| e.into_inner()), change);
        unsafe { (*state).packet_number = (*state).packet_number.wrapping_add(offset) };
        let steer = current_value();
        if steer != 0.0 {
            let cur = unsafe { f32::from((*state).gamepad.thumb_lx) / 32767.0 };
            let next = (cur + steer).clamp(-1.0, 1.0);
            unsafe {
                (*state).gamepad.thumb_lx = (next * 32767.0).round() as i16;
            }
        }
    }
    res
}

fn loaded_xinput_get_state() -> Option<XInputGetStateFn> {
    unsafe {
        let module = [w!("xinput1_4.dll"), w!("xinput9_1_0.dll"), w!("xinput1_3.dll")]
            .into_iter()
            .map(|name| GetModuleHandleW(name))
            .find(|m| !m.is_null())?;
        let target = GetProcAddress(module, c"XInputGetState".as_ptr().cast())?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, XInputGetStateFn>(target))
    }
}

/// Reads one XInput slot's buttons without the menu masking or steering
/// applied (`None` when no XInput DLL is loaded or the slot is empty).
pub fn xinput_raw_buttons(user_index: u32) -> Option<u16> {
    let orig_addr = ORIG_XINPUT.load(Ordering::Acquire);
    let get: XInputGetStateFn = if orig_addr != 0 {
        unsafe { std::mem::transmute::<usize, XInputGetStateFn>(orig_addr) }
    } else {
        loaded_xinput_get_state()?
    };
    let mut state = XInputState::default();
    (unsafe { get(user_index, &mut state) } == 0).then_some(state.gamepad.buttons)
}

/// Hooks `xinput1_4.dll!XInputGetState` (when loaded) so gyro steering blends
/// cleanly into the driver's left stick without patching game memory, and the
/// menu can hold controller input back from the game while it is open.
/// Returns `false` while no XInput DLL is loaded yet, so the caller can retry.
pub fn install_xinput_hook() -> bool {
    if ORIG_XINPUT.load(Ordering::Acquire) != 0 {
        return true;
    }
    let Some(target) = loaded_xinput_get_state() else {
        return false;
    };
    let target = target as *mut c_void;
    unsafe {
        match MinHook::create_hook(target, xinput_get_state_detour as *const () as *mut c_void) {
            Ok(orig) => {
                ORIG_XINPUT.store(orig as usize, Ordering::Release);
                if let Err(err) = MinHook::enable_hook(target) {
                    tracing::warn!(?err, "GyroAim failed to enable XInputGetState hook");
                } else {
                    tracing::info!("GyroAim hooked XInputGetState (gyro steering + menu input)");
                }
            }
            Err(err) => {
                tracing::warn!(?err, "GyroAim failed to create XInputGetState hook");
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_offset_moves_whenever_the_injected_input_changes() {
        let mut last = (0, 0);
        assert_eq!(packet_offset(&mut last, 0), 0);
        assert_eq!(packet_offset(&mut last, 0x100), 1);
        assert_eq!(packet_offset(&mut last, 0x100), 1);
        assert_eq!(packet_offset(&mut last, 0x2100), 2, "a second button while the first is held");
        assert_eq!(packet_offset(&mut last, 0), 3);
    }

    fn leaning(right_deg: f32, pitch_deg: f32) -> [f32; 3] {
        let (r, p) = (right_deg.to_radians(), pitch_deg.to_radians());
        [-r.sin(), r.cos() * p.cos(), r.cos() * p.sin()]
    }

    #[test]
    fn wheel_curve_applies_deadzone_sensitivity_and_clamp() {
        assert_eq!(wheel_curve(1.0, 1.5, 45.0, 1.0), 0.0);
        assert_eq!(wheel_curve(-1.4, 1.5, 45.0, 1.0), 0.0);
        assert!((wheel_curve(23.25, 1.5, 45.0, 1.0) - 0.5).abs() < 1e-4);
        assert_eq!(wheel_curve(90.0, 1.5, 45.0, 1.0), 1.0);
        assert_eq!(wheel_curve(-20.0, 1.5, 45.0, 5.0), -1.0);
    }

    #[test]
    fn tilt_is_pitch_invariant_and_recenters() {
        let s = Settings { steering: true, ..Settings::default() };
        let mut tilt = Tilt::from_settings(s);
        let t0 = Instant::now();
        update_context(true, true, false, t0);
        // Upright grip at 0 deg roll, 35 deg pitch
        tilt.update(1, [0.0; 3], leaning(0.0, 35.0), 0.004, &TouchPackets::default(), false, t0);
        // Lean 23.25 deg right at same grip
        for i in 1..400 {
            tilt.update(1, [0.0; 3], leaning(23.25, 35.0), 0.004, &TouchPackets::default(), false, t0 + Duration::from_millis(i * 4));
        }
        assert!((current_value() - 0.5).abs() < 0.02);
        forget(1);
    }
}
