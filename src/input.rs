// SPDX-License-Identifier: GPL-3.0-or-later
//! Controller button state for the in-game menu, merged from every source the
//! mod already reads: Sony HID reports, SDL3 gamepads, and XInput.
//!
//! Buttons use Xbox positions: `X` is the left face button (Square on
//! PlayStation), `A` the bottom one (Cross), `B` the right one (Circle), `Y`
//! the top one (Triangle), `VIEW` is Back / Share / Create, and `RB` is the
//! right bumper (R1).

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const UP: u32 = 1 << 0;
pub const DOWN: u32 = 1 << 1;
pub const LEFT: u32 = 1 << 2;
pub const RIGHT: u32 = 1 << 3;
pub const A: u32 = 1 << 4;
pub const B: u32 = 1 << 5;
pub const X: u32 = 1 << 6;
pub const Y: u32 = 1 << 7;
pub const VIEW: u32 = 1 << 8;
pub const RB: u32 = 1 << 9;

/// Shortcut that toggles the menu from a controller (View + D-pad down).
pub const MENU_COMBO: u32 = VIEW | DOWN;

const STALE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Hid,
    Sdl,
}

/// `(source, pad id, buttons, last report)`.
type PadButtons = (Source, u64, u32, Instant);

static PADS: LazyLock<Mutex<Vec<PadButtons>>> = LazyLock::new(Mutex::default);

/// Records the latest buttons of one pad.
pub fn publish(source: Source, id: u64, buttons: u32) {
    let now = Instant::now();
    let mut pads = PADS.lock().unwrap_or_else(PoisonError::into_inner);
    match pads.iter_mut().find(|p| p.0 == source && p.1 == id) {
        Some(p) => {
            p.2 = buttons;
            p.3 = now;
        }
        None => pads.push((source, id, buttons, now)),
    }
}

/// Drops a disconnected pad so its last buttons are not held forever.
pub fn forget(source: Source, id: u64) {
    PADS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|p| !(p.0 == source && p.1 == id));
}

/// Buttons currently held on any connected controller.
pub fn poll() -> u32 {
    let now = Instant::now();
    let reported = PADS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|p| now.saturating_duration_since(p.3) < STALE)
        .fold(0, |acc, p| acc | p.2);
    reported | xinput_buttons()
}

fn xinput_buttons() -> u32 {
    (0..4)
        .filter_map(crate::steering::xinput_raw_buttons)
        .fold(0, |acc, b| acc | from_xinput(b))
}

/// Maps `XINPUT_GAMEPAD` button bits.
pub fn from_xinput(b: u16) -> u32 {
    let mut out = 0;
    for (bit, ours) in [
        (0x0001, UP),
        (0x0002, DOWN),
        (0x0004, LEFT),
        (0x0008, RIGHT),
        (0x0020, VIEW),
        (0x0200, RB),
        (0x1000, A),
        (0x2000, B),
        (0x4000, X),
        (0x8000, Y),
    ] {
        if b & bit != 0 {
            out |= ours;
        }
    }
    out
}

/// Maps the two Sony button bytes (face buttons + D-pad hat, then shoulders +
/// Share/Create), which DualShock 4 and DualSense share.
pub fn from_sony(face: u8, misc: u8) -> u32 {
    let mut out = match face & 0x0f {
        0 => UP,
        1 => UP | RIGHT,
        2 => RIGHT,
        3 => DOWN | RIGHT,
        4 => DOWN,
        5 => DOWN | LEFT,
        6 => LEFT,
        7 => UP | LEFT,
        _ => 0,
    };
    if face & 0x10 != 0 {
        out |= X; // Square
    }
    if face & 0x20 != 0 {
        out |= A; // Cross
    }
    if face & 0x40 != 0 {
        out |= B; // Circle
    }
    if face & 0x80 != 0 {
        out |= Y; // Triangle
    }
    if misc & 0x02 != 0 {
        out |= RB; // R1
    }
    if misc & 0x10 != 0 {
        out |= VIEW; // Share / Create
    }
    out
}

/// Edge detection plus held-direction repeat for menu navigation.
#[derive(Default)]
pub struct Repeater {
    prev: u32,
    held_since: Option<Instant>,
    last_fire: Option<Instant>,
}

const REPEAT_DELAY: Duration = Duration::from_millis(380);
const REPEAT_EVERY: Duration = Duration::from_millis(90);

impl Repeater {
    /// Returns `(pressed, repeated)`: buttons newly pressed this poll, and
    /// held directions due for an auto-repeat.
    pub fn update(&mut self, now_down: u32, now: Instant) -> (u32, u32) {
        let pressed = now_down & !self.prev;
        self.prev = now_down;
        let dirs = now_down & (UP | DOWN | LEFT | RIGHT);
        if dirs == 0 || pressed & dirs != 0 {
            self.held_since = (dirs != 0).then_some(now);
            self.last_fire = None;
            return (pressed, 0);
        }
        let Some(since) = self.held_since else {
            return (pressed, 0);
        };
        if now.saturating_duration_since(since) < REPEAT_DELAY {
            return (pressed, 0);
        }
        if self.last_fire.is_some_and(|t| now.saturating_duration_since(t) < REPEAT_EVERY) {
            return (pressed, 0);
        }
        self.last_fire = Some(now);
        (pressed, dirs)
    }

    pub fn held(&self) -> u32 {
        self.prev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_sony_and_xinput_to_the_same_buttons() {
        // Share/Create + D-pad down on a DualSense / DS4.
        assert_eq!(from_sony(0x04, 0x10), MENU_COMBO);
        assert_eq!(from_sony(0x18, 0x10), X | VIEW);
        assert_eq!(from_sony(0x08, 0x00), 0);
        assert_eq!(from_sony(0x25, 0x00), A | DOWN | LEFT);
        // View + D-pad down on an Xbox pad.
        assert_eq!(from_xinput(0x0020 | 0x0002), MENU_COMBO);
    }

    #[test]
    fn repeater_fires_once_then_repeats_while_held() {
        let t0 = Instant::now();
        let mut r = Repeater::default();
        assert_eq!(r.update(DOWN, t0), (DOWN, 0));
        assert_eq!(r.update(DOWN, t0 + Duration::from_millis(100)), (0, 0));
        assert_eq!(r.update(DOWN, t0 + Duration::from_millis(400)), (0, DOWN));
        assert_eq!(r.update(DOWN, t0 + Duration::from_millis(450)), (0, 0));
        assert_eq!(r.update(DOWN, t0 + Duration::from_millis(500)), (0, DOWN));
        assert_eq!(r.update(0, t0 + Duration::from_millis(520)), (0, 0));
        assert_eq!(r.update(A, t0 + Duration::from_millis(540)), (A, 0));
    }
}
