// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration loaded from `GyroAim.ini` beside `GyroAim.dll`, with
//! optional `LARP_DS_GYRO_*` environment-variable overrides.

use std::collections::HashMap;
use std::path::Path;

pub const DEFAULT_SMOOTHING_MS: f32 = 10.0;
pub const DEFAULT_TIGHTENING_DPS: f32 = 3.0;
pub const DEFAULT_DEADZONE_DPS: f32 = 0.5;
pub const DEFAULT_ACCEL_MAX: f32 = 1.0;
pub const DEFAULT_ACCEL_MIN_DPS: f32 = 5.0;
pub const DEFAULT_ACCEL_MAX_DPS: f32 = 75.0;
pub const DEFAULT_STEERING_SENS: f32 = 1.0;
pub const DEFAULT_STEERING_DEADZONE_DEG: f32 = 1.5;
pub const DEFAULT_STEERING_LOCK_DEG: f32 = 45.0;

pub const DEFAULT_INI: &str = include_str!("../GyroAim.ini.example");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActivationMode {
    #[default]
    L2Hold,
    WeaponHeld,
    L2OrWeapon,
    AlwaysOn,
}

impl ActivationMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "weapon" | "weapon_held" | "armed" => Self::WeaponHeld,
            "l2_or_weapon" | "l2_weapon" | "weapon_or_l2" | "aim_or_weapon" => Self::L2OrWeapon,
            "always" | "always_on" | "on" => Self::AlwaysOn,
            _ => Self::L2Hold,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GyroSpace {
    #[default]
    Player,
    World,
    Local,
}

impl GyroSpace {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "world" => Self::World,
            "local" => Self::Local,
            _ => Self::Player,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DrivingMode {
    #[default]
    R3Toggle,
    L2Hold,
    Off,
}

impl DrivingMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "l2_hold" | "same" | "hold" => Self::L2Hold,
            "off" | "disabled" => Self::Off,
            _ => Self::R3Toggle,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub gain_x: f32,
    pub gain_y: f32,
    pub smoothing_ms: f32,
    pub tightening_dps: f32,
    pub deadzone_dps: f32,
    pub accel_max: f32,
    pub accel_min_dps: f32,
    pub accel_max_dps: f32,
    pub activation: ActivationMode,
    pub space: GyroSpace,
    pub driving: DrivingMode,
    pub auto_calibrate: bool,
    /// Only turn camera while a finger touches the DualSense / DualShock 4 touchpad (ratcheting).
    pub touch_gate: bool,
    /// Tilt-based gyro steering wheel while driving (auto-recenters on entry & 2-finger tap).
    pub steering: bool,
    pub steering_sensitivity: f32,
    pub steering_deadzone_deg: f32,
    pub steering_lock_deg: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            gain_x: 1.0,
            gain_y: 1.0,
            smoothing_ms: DEFAULT_SMOOTHING_MS,
            tightening_dps: DEFAULT_TIGHTENING_DPS,
            deadzone_dps: DEFAULT_DEADZONE_DPS,
            accel_max: DEFAULT_ACCEL_MAX,
            accel_min_dps: DEFAULT_ACCEL_MIN_DPS,
            accel_max_dps: DEFAULT_ACCEL_MAX_DPS,
            activation: ActivationMode::L2Hold,
            space: GyroSpace::Player,
            driving: DrivingMode::R3Toggle,
            auto_calibrate: true,
            touch_gate: false,
            steering: false,
            steering_sensitivity: DEFAULT_STEERING_SENS,
            steering_deadzone_deg: DEFAULT_STEERING_DEADZONE_DEG,
            steering_lock_deg: DEFAULT_STEERING_LOCK_DEG,
        }
    }
}

impl Settings {
    pub fn load(ini_path: &Path) -> Self {
        if !ini_path.exists() {
            let _ = std::fs::write(ini_path, DEFAULT_INI);
        }
        let text = std::fs::read_to_string(ini_path).unwrap_or_default();
        Self::parse_with_env(&text, |k| std::env::var(k).ok())
    }

    pub fn parse_with_env(ini: &str, env: impl Fn(&str) -> Option<String>) -> Self {
        let map = parse_ini(ini);
        let get = |ini_key: &str, env_key: &str| -> Option<String> {
            env(env_key)
                .filter(|v| !v.trim().is_empty())
                .or_else(|| map.get(ini_key).cloned())
        };
        let get_bool = |ini_key: &str, env_key: &str, default: bool| -> bool {
            get(ini_key, env_key)
                .and_then(|v| parse_bool(&v))
                .unwrap_or(default)
        };
        let get_f32 = |ini_key: &str, env_key: &str, default: f32, min: f32, max: f32| -> f32 {
            get(ini_key, env_key)
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(default)
                .clamp(min, max)
        };
        let get_gain = |ini_key: &str, env_key: &str| -> f32 {
            get(ini_key, env_key)
                .and_then(|v| v.trim().parse::<i32>().ok())
                .unwrap_or(100)
                .clamp(1, 300) as f32
                / 100.0
        };

        let enabled = get_bool("enabled", "LARP_DS_GYRO", true);
        let invert_y = get_bool("invert_y", "LARP_DS_GYRO_INVERT_Y", false);
        let gain_x = get_gain("sensitivity_x", "LARP_DS_GYRO_X");
        let gain_y = get_gain("sensitivity_y", "LARP_DS_GYRO_Y") * if invert_y { -1.0 } else { 1.0 };
        let smoothing_ms = parse_smoothing_ms(get("smoothing_ms", "LARP_DS_GYRO_SMOOTHING").as_deref());
        let tightening_dps = get_f32("tightening_dps", "LARP_DS_GYRO_TIGHTENING", DEFAULT_TIGHTENING_DPS, 0.0, 20.0);
        let deadzone_dps = get_f32("deadzone_dps", "LARP_DS_GYRO_DEADZONE", DEFAULT_DEADZONE_DPS, 0.0, 5.0);
        let accel_max = get_f32("accel", "LARP_DS_GYRO_ACCEL", DEFAULT_ACCEL_MAX, 1.0, 4.0);
        let accel_min_dps = get_f32("accel_min_dps", "LARP_DS_GYRO_ACCEL_MIN", DEFAULT_ACCEL_MIN_DPS, 0.0, 100.0);
        let accel_max_dps = get_f32("accel_max_dps", "LARP_DS_GYRO_ACCEL_MAX", DEFAULT_ACCEL_MAX_DPS, 0.0, 300.0);
        let activation = get("activation", "LARP_DS_GYRO_ACTIVATION")
            .map(|v| ActivationMode::parse(&v))
            .unwrap_or_default();
        let space = get("space", "LARP_DS_GYRO_SPACE")
            .map(|v| GyroSpace::parse(&v))
            .unwrap_or_default();
        let driving = get("driving", "LARP_DS_GYRO_DRIVING")
            .map(|v| DrivingMode::parse(&v))
            .unwrap_or_default();
        let auto_calibrate = get_bool("auto_calibrate", "LARP_DS_GYRO_AUTOCAL", true);
        let touch_gate = get_bool("touch_gate", "LARP_DS_GYRO_TOUCH", false);
        let steering = get_bool("steering", "LARP_DS_GYRO_STEERING", false);
        let steering_sensitivity = get_f32("steering_sensitivity", "LARP_DS_GYRO_STEERING_SENS", DEFAULT_STEERING_SENS, 0.2, 5.0);
        let steering_deadzone_deg = get_f32("steering_deadzone_deg", "LARP_DS_GYRO_STEERING_DEADZONE", DEFAULT_STEERING_DEADZONE_DEG, 0.0, 15.0);
        let steering_lock_deg = get_f32("steering_lock_deg", "LARP_DS_GYRO_STEERING_LOCK", DEFAULT_STEERING_LOCK_DEG, 10.0, 90.0);

        Self {
            enabled,
            gain_x,
            gain_y,
            smoothing_ms,
            tightening_dps,
            deadzone_dps,
            accel_max,
            accel_min_dps,
            accel_max_dps,
            activation,
            space,
            driving,
            auto_calibrate,
            touch_gate,
            steering,
            steering_sensitivity,
            steering_deadzone_deg,
            steering_lock_deg,
        }
    }

    #[inline]
    pub fn accel_scale(self, speed_dps: f32) -> f32 {
        if !speed_dps.is_finite() || self.accel_max <= 1.0 || speed_dps <= self.accel_min_dps {
            return 1.0;
        }
        let span = self.accel_max_dps - self.accel_min_dps;
        if span <= 1e-3 {
            return self.accel_max;
        }
        let t = ((speed_dps - self.accel_min_dps) / span).clamp(0.0, 1.0);
        1.0 + t * (self.accel_max - 1.0)
    }
}

fn parse_ini(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') || trimmed.starts_with('[') {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            let val = val.split('#').next().unwrap_or(val).trim();
            out.insert(key.trim().to_ascii_lowercase(), val.to_string());
        }
    }
    out
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn parse_smoothing_ms(raw: Option<&str>) -> f32 {
    let Some(val) = raw.map(str::trim) else {
        return DEFAULT_SMOOTHING_MS;
    };
    match val.to_ascii_lowercase().as_str() {
        "" => DEFAULT_SMOOTHING_MS,
        "off" => 0.0,
        "low" => 8.0,
        "medium" => 16.0,
        "high" => 32.0,
        _ => val
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(DEFAULT_SMOOTHING_MS)
            .clamp(0.0, 50.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ini_and_env_overrides() {
        let ini = r#"
            [gyro]
            enabled = true
            sensitivity_x = 150
            sensitivity_y = 120
            invert_y = true
            activation = weapon
            driving = l2_hold
            space = world
            smoothing_ms = high
            tightening_dps = 4.5
            deadzone_dps = 0.8
            accel = 2.0
            auto_calibrate = false
        "#;
        let s = Settings::parse_with_env(ini, |k| match k {
            "LARP_DS_GYRO_X" => Some("200".into()),
            "LARP_DS_GYRO_SPACE" => Some("local".into()),
            _ => None,
        });
        assert!(s.enabled);
        assert_eq!(s.gain_x, 2.0);
        assert!((s.gain_y + 1.2).abs() < 1e-6);
        assert_eq!(s.activation, ActivationMode::WeaponHeld);
        assert_eq!(s.driving, DrivingMode::L2Hold);
        assert_eq!(s.space, GyroSpace::Local);
        assert_eq!(s.smoothing_ms, 32.0);
        assert_eq!(s.tightening_dps, 4.5);
        assert_eq!(s.deadzone_dps, 0.8);
        assert_eq!(s.accel_max, 2.0);
        assert!(!s.auto_calibrate);
    }

    #[test]
    fn default_ini_example_is_valid() {
        let s = Settings::parse_with_env(DEFAULT_INI, |_| None);
        assert_eq!(s, Settings::default());
    }
}
