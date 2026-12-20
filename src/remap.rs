// SPDX-License-Identifier: GPL-3.0-or-later
//! Context-aware button remapping for controllers whose extra inputs (grips,
//! trackpads, misc buttons) never reach the game over XInput, e.g. the 2026
//! Steam Controller when Steam Input is not running.
//!
//! `sdl.rs` publishes the raw SDL3 gamepad button / touchpad state here, and
//! the `XInputGetState` detour in `steering.rs` calls [`apply`] to OR the
//! mapped Xbox buttons into the state the game reads. The context (on foot,
//! driving, menu / pause / wheel open) comes from `game.rs`.
//!
//! Rules live in `GyroRemap.ini` beside the DLL (see `GyroRemap.ini.example`):
//!
//! ```text
//! shift = btn17                # optional "mode shift" button (held)
//! driving.btn16 = LB           # while driving: grip btn16 presses LB
//! foot.btn16 = X
//! shift+foot.btn18 = RS        # while `shift` is held, on foot
//! any.touch0 = RS              # left/first touchpad touched -> RS, always
//! ```
//!
//! Rules are additive: they OR into the real controller state and never
//! remove real presses. A rule without `shift+` applies only while the shift
//! button is NOT held, so the shift button works like a Steam Input mode shift.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::SystemTime;

pub const XI_UP: u16 = 0x0001;
pub const XI_DOWN: u16 = 0x0002;
pub const XI_LEFT: u16 = 0x0004;
pub const XI_RIGHT: u16 = 0x0008;
pub const XI_START: u16 = 0x0010;
pub const XI_BACK: u16 = 0x0020;
pub const XI_LS: u16 = 0x0040;
pub const XI_RS: u16 = 0x0080;
pub const XI_LB: u16 = 0x0100;
pub const XI_RB: u16 = 0x0200;
pub const XI_A: u16 = 0x1000;
pub const XI_B: u16 = 0x2000;
pub const XI_X: u16 = 0x4000;
pub const XI_Y: u16 = 0x8000;

/// SDL gamepad buttons beyond this index are not tracked (SDL3 has 26).
pub const MAX_SDL_BUTTONS: u32 = 32;
/// Touchpads tracked (one bit each).
pub const MAX_TOUCHPADS: u32 = 8;

static SDL_BUTTONS: AtomicU32 = AtomicU32::new(0);
static SDL_TOUCH: AtomicU32 = AtomicU32::new(0);

/// Called by the SDL poll thread every tick with the OR of all pads.
pub fn publish_sdl(buttons: u32, touch: u32) {
    SDL_BUTTONS.store(buttons, Ordering::Release);
    SDL_TOUCH.store(touch, Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ctx {
    Foot,
    Driving,
    /// Pause / frontend / modal / radial weapon wheel (anything `world_blocked`).
    Menu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtxMatch {
    Any,
    Only(Ctx),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Btn(u8),
    Touch(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Target {
    pub buttons: u16,
    pub lt: bool,
    pub rt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rule {
    ctx: CtxMatch,
    shifted: bool,
    source: Source,
    target: Target,
}

#[derive(Clone, Debug, Default)]
pub struct RemapConfig {
    shift: Option<Source>,
    rules: Vec<Rule>,
}

impl RemapConfig {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
    pub fn len(&self) -> usize {
        self.rules.len()
    }
}

pub fn context(driving: bool, blocked: bool) -> Ctx {
    if blocked {
        Ctx::Menu
    } else if driving {
        Ctx::Driving
    } else {
        Ctx::Foot
    }
}

fn parse_source(raw: &str) -> Option<Source> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(n) = s.strip_prefix("btn") {
        return n.parse::<u8>().ok().filter(|&n| u32::from(n) < MAX_SDL_BUTTONS).map(Source::Btn);
    }
    if let Some(n) = s.strip_prefix("touch") {
        return n.parse::<u8>().ok().filter(|&n| u32::from(n) < MAX_TOUCHPADS).map(Source::Touch);
    }
    None
}

fn parse_target(raw: &str) -> Option<Target> {
    let mut t = Target::default();
    for part in raw.split('+') {
        match part.trim().to_ascii_uppercase().as_str() {
            "UP" => t.buttons |= XI_UP,
            "DOWN" => t.buttons |= XI_DOWN,
            "LEFT" => t.buttons |= XI_LEFT,
            "RIGHT" => t.buttons |= XI_RIGHT,
            "START" | "MENU" => t.buttons |= XI_START,
            "BACK" | "VIEW" => t.buttons |= XI_BACK,
            "LS" | "L3" => t.buttons |= XI_LS,
            "RS" | "R3" => t.buttons |= XI_RS,
            "LB" | "L1" => t.buttons |= XI_LB,
            "RB" | "R1" => t.buttons |= XI_RB,
            "A" => t.buttons |= XI_A,
            "B" => t.buttons |= XI_B,
            "X" => t.buttons |= XI_X,
            "Y" => t.buttons |= XI_Y,
            "LT" | "L2" => t.lt = true,
            "RT" | "R2" => t.rt = true,
            _ => return None,
        }
    }
    (t != Target::default()).then_some(t)
}

/// Parses `GyroRemap.ini`. Returns the config and one warning per bad line.
pub fn parse(text: &str) -> (RemapConfig, Vec<String>) {
    let mut cfg = RemapConfig::default();
    let mut warnings = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split(['#', ';']).next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            warnings.push(format!("line {}: expected key = value", n + 1));
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key == "shift" {
            match parse_source(val) {
                Some(s) => cfg.shift = Some(s),
                None => warnings.push(format!("line {}: bad shift source '{val}'", n + 1)),
            }
            continue;
        }
        let (shifted, rest) = match key.strip_prefix("shift+") {
            Some(r) => (true, r),
            None => (false, key.as_str()),
        };
        let Some((ctx, src)) = rest.split_once('.') else {
            warnings.push(format!("line {}: key must look like [shift+]<ctx>.<source>", n + 1));
            continue;
        };
        let ctx = match ctx {
            "any" => CtxMatch::Any,
            "foot" => CtxMatch::Only(Ctx::Foot),
            "driving" => CtxMatch::Only(Ctx::Driving),
            "menu" => CtxMatch::Only(Ctx::Menu),
            other => {
                warnings.push(format!("line {}: unknown context '{other}' (any|foot|driving|menu)", n + 1));
                continue;
            }
        };
        let (Some(source), Some(target)) = (parse_source(src), parse_target(val)) else {
            warnings.push(format!("line {}: bad source '{src}' or target '{val}'", n + 1));
            continue;
        };
        cfg.rules.push(Rule { ctx, shifted, source, target });
    }
    (cfg, warnings)
}

fn pressed(source: Source, buttons: u32, touch: u32) -> bool {
    match source {
        Source::Btn(n) => buttons & (1u32 << n) != 0,
        Source::Touch(n) => touch & (1u32 << n) != 0,
    }
}

/// Pure core: returns the extra Xbox inputs to OR in. Any `Menu` rule only
/// fires in `Ctx::Menu`; `foot` / `driving` never fire while a menu is open.
pub fn evaluate(cfg: &RemapConfig, ctx: Ctx, sdl_buttons: u32, sdl_touch: u32) -> Target {
    let shift_held = cfg.shift.is_some_and(|s| pressed(s, sdl_buttons, sdl_touch));
    let mut out = Target::default();
    for rule in &cfg.rules {
        let ctx_ok = match rule.ctx {
            CtxMatch::Any => true,
            CtxMatch::Only(c) => c == ctx,
        };
        if ctx_ok && rule.shifted == shift_held && pressed(rule.source, sdl_buttons, sdl_touch) {
            out.buttons |= rule.target.buttons;
            out.lt |= rule.target.lt;
            out.rt |= rule.target.rt;
        }
    }
    out
}

static CONFIG: LazyLock<RwLock<RemapConfig>> = LazyLock::new(RwLock::default);
static LOADED_MTIME: LazyLock<RwLock<Option<SystemTime>>> = LazyLock::new(RwLock::default);

/// Loads (or reloads) the rules. A missing file means "no remapping".
pub fn load(path: &Path) {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let (cfg, warnings) = parse(&text);
    for w in warnings {
        tracing::warn!("GyroRemap.ini {w}");
    }
    tracing::info!(rules = cfg.len(), path = %path.display(), "GyroAim loaded remap rules");
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = cfg;
    *LOADED_MTIME.write().unwrap_or_else(|e| e.into_inner()) = mtime;
}

/// Reloads the rules when the file changed on disk since the last load.
pub fn reload_if_changed(path: &Path) {
    let now = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if now != *LOADED_MTIME.read().unwrap_or_else(|e| e.into_inner()) {
        load(path);
    }
}

/// ORs the mapped inputs into an XInput gamepad. Returns `true` when anything
/// was added so the caller can bump the packet number.
pub fn apply(buttons: &mut u16, lt: &mut u8, rt: &mut u8, driving: bool, blocked: bool) -> bool {
    let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner());
    if cfg.is_empty() {
        return false;
    }
    let t = evaluate(
        &cfg,
        context(driving, blocked),
        SDL_BUTTONS.load(Ordering::Acquire),
        SDL_TOUCH.load(Ordering::Acquire),
    );
    if t == Target::default() {
        return false;
    }
    *buttons |= t.buttons;
    if t.lt {
        *lt = 255;
    }
    if t.rt {
        *rt = 255;
    }
    true
}

/// Human-readable list of pressed bit indexes, for the probe log.
pub fn describe_bits(bits: u32) -> String {
    (0..32).filter(|i| bits & (1 << i) != 0).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI: &str = "\
# comment
[remap]
shift = btn19
driving.btn16 = LB
foot.btn16 = X
shift+foot.btn16 = RS
any.touch0 = LT+A   # trigger and A
menu.btn17 = B
bogus line
foot.btn99 = A
nope.btn1 = A
";

    #[test]
    fn parses_rules_and_reports_bad_lines() {
        let (cfg, warns) = parse(INI);
        assert_eq!(cfg.len(), 5);
        assert_eq!(warns.len(), 3, "{warns:?}");
    }

    #[test]
    fn same_button_does_different_things_per_context() {
        let (cfg, _) = parse(INI);
        let grip = 1 << 16;
        assert_eq!(evaluate(&cfg, Ctx::Foot, grip, 0).buttons, XI_X);
        assert_eq!(evaluate(&cfg, Ctx::Driving, grip, 0).buttons, XI_LB);
        assert_eq!(evaluate(&cfg, Ctx::Menu, grip, 0), Target::default());
    }

    #[test]
    fn shift_swaps_the_layer() {
        let (cfg, _) = parse(INI);
        let both = (1 << 16) | (1 << 19);
        // With shift held only the shifted rule fires, not the plain foot rule.
        assert_eq!(evaluate(&cfg, Ctx::Foot, both, 0).buttons, XI_RS);
        // Shift held but no shifted rule for driving: nothing fires.
        assert_eq!(evaluate(&cfg, Ctx::Driving, both, 0), Target::default());
    }

    #[test]
    fn touch_sources_and_triggers_work_in_any_context() {
        let (cfg, _) = parse(INI);
        for ctx in [Ctx::Foot, Ctx::Driving, Ctx::Menu] {
            let t = evaluate(&cfg, ctx, 0, 1);
            assert_eq!(t, Target { buttons: XI_A, lt: true, rt: false });
        }
    }

    #[test]
    fn context_priority_blocked_beats_driving() {
        assert_eq!(context(true, true), Ctx::Menu);
        assert_eq!(context(true, false), Ctx::Driving);
        assert_eq!(context(false, false), Ctx::Foot);
    }

    #[test]
    fn apply_is_noop_without_rules() {
        let (mut b, mut lt, mut rt) = (0u16, 0u8, 0u8);
        assert!(!apply(&mut b, &mut lt, &mut rt, false, false));
        assert_eq!((b, lt, rt), (0, 0, 0));
    }
}
