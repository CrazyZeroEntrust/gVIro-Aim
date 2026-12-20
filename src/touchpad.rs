// SPDX-License-Identifier: GPL-3.0-or-later
//! Capacitive touchpad packet decoding and two-finger tap detection for
//! DualSense / DualSense Edge and DualShock 4 (USB & Bluetooth).
//!
//! Report layouts follow Linux `drivers/hid/hid-playstation.c` and
//! `joisful/vodka-dualsense`:
//! - DualSense USB `0x01`: 2 touch points at bytes `33..41` (`1920 x 1080`).
//! - DualSense BT `0x31`: 2 touch points at bytes `34..42` (`1920 x 1080`).
//! - DualShock 4 USB `0x01`: count at byte `33` (up to 3), 9-byte frames from `34` (`1920 x 943`).
//! - DualShock 4 BT `0x11`: count at byte `35` (up to 4), 9-byte frames from `36` (`1920 x 943`).

use std::time::{Duration, Instant};

use crate::gyro::Sony;

pub const DS_WIDTH: u16 = 1920;
pub const DS4_WIDTH: u16 = 1920;

const TAP_WINDOW: Duration = Duration::from_millis(350);
const TAP_SLIP_FRAC: f32 = 0.06;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchPoint {
    pub id: u8,
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchFrame {
    pub width: u16,
    pub points: [Option<TouchPoint>; 2],
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TouchPackets {
    frames: Vec<TouchFrame>,
}

impl TouchPackets {
    pub fn as_slice(&self) -> &[TouchFrame] {
        &self.frames
    }

    pub fn any_touch(&self) -> bool {
        self.frames
            .last()
            .is_some_and(|f| f.points.iter().any(Option::is_some))
    }

    #[cfg(test)]
    pub fn one(frame: TouchFrame) -> Self {
        Self { frames: vec![frame] }
    }
}

fn decode_point(bytes: &[u8]) -> Option<TouchPoint> {
    if bytes.len() < 4 || (bytes[0] & 0x80) != 0 {
        return None;
    }
    let id = bytes[0] & 0x7f;
    let x = u16::from(bytes[1]) | (u16::from(bytes[2] & 0x0f) << 8);
    let y = (u16::from(bytes[2] >> 4)) | (u16::from(bytes[3]) << 4);
    Some(TouchPoint { id, x, y })
}

/// Decodes capacitive touchpad frames and physical touchpad click state from a Sony HID report.
/// Returns `(packets, clicked)`.
pub fn parse_report(pad: Sony, report: &[u8], bluetooth: bool) -> (TouchPackets, bool) {
    let Some(&report_id) = report.first() else {
        return (TouchPackets::default(), false);
    };
    let mut frames = Vec::new();
    let clicked = match (pad, report_id, bluetooth) {
        (Sony::DualSense, 0x01, false) => {
            if report.len() >= 41 {
                frames.push(TouchFrame {
                    width: DS_WIDTH,
                    points: [decode_point(&report[33..37]), decode_point(&report[37..41])],
                });
            }
            report.get(10).is_some_and(|b| b & 0x02 != 0)
        }
        (Sony::DualSense, 0x31, true) => {
            if report.len() >= 42 {
                frames.push(TouchFrame {
                    width: DS_WIDTH,
                    points: [decode_point(&report[34..38]), decode_point(&report[38..42])],
                });
            }
            report.get(11).is_some_and(|b| b & 0x02 != 0)
        }
        (Sony::DualShock4, 0x01, _) => {
            if report.len() >= 34 {
                let count = usize::from(report[33]).min(3);
                for i in 0..count {
                    let off = 34 + i * 9;
                    if report.len() >= off + 9 {
                        frames.push(TouchFrame {
                            width: DS4_WIDTH,
                            points: [decode_point(&report[off + 1..off + 5]), decode_point(&report[off + 5..off + 9])],
                        });
                    }
                }
            }
            report.get(7).is_some_and(|b| b & 0x02 != 0)
        }
        (Sony::DualShock4, 0x11, _) => {
            if report.len() >= 36 {
                let count = usize::from(report[35]).min(4);
                for i in 0..count {
                    let off = 36 + i * 9;
                    if report.len() >= off + 9 {
                        frames.push(TouchFrame {
                            width: DS4_WIDTH,
                            points: [decode_point(&report[off + 1..off + 5]), decode_point(&report[off + 5..off + 9])],
                        });
                    }
                }
            }
            report.get(9).is_some_and(|b| b & 0x02 != 0)
        }
        _ => false,
    };
    (TouchPackets { frames }, clicked)
}

/// Detects a quick two-finger tap on the touchpad (used to recenter gyro steering).
#[derive(Default)]
pub struct TwoFingerTap {
    since: Option<Instant>,
    from: [Option<(u8, u16, u16)>; 2],
    both: bool,
    spoiled: bool,
}

impl TwoFingerTap {
    /// Returns `true` on the report where both fingers lift after a valid tap.
    pub fn update(&mut self, touch: &TouchPackets, clicked: bool, now: Instant) -> bool {
        let mut tapped = false;
        for frame in touch.as_slice() {
            if frame.points.iter().all(Option::is_none) {
                tapped |= self.both
                    && !self.spoiled
                    && self
                        .since
                        .is_some_and(|since| now.saturating_duration_since(since) <= TAP_WINDOW);
                *self = Self::default();
                continue;
            }
            self.since.get_or_insert(now);
            self.both |= frame.points.iter().all(Option::is_some);
            for finger in frame.points.iter().flatten() {
                let known = self.from.iter().flatten().find(|k| k.0 == finger.id).copied();
                match known {
                    Some((_, x, y)) => {
                        let far = (f32::from(finger.x) - f32::from(x))
                            .hypot(f32::from(finger.y) - f32::from(y));
                        self.spoiled |= far > TAP_SLIP_FRAC * f32::from(frame.width);
                    }
                    None => match self.from.iter_mut().find(|slot| slot.is_none()) {
                        Some(slot) => *slot = Some((finger.id, finger.x, finger.y)),
                        None => self.spoiled = true,
                    },
                }
            }
        }
        self.spoiled |= clicked && self.since.is_some();
        tapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_pt(id: u8, active: bool, x: u16, y: u16) -> [u8; 4] {
        [
            (id & 0x7f) | if active { 0 } else { 0x80 },
            (x & 0xff) as u8,
            (((x >> 8) & 0x0f) | ((y & 0x0f) << 4)) as u8,
            ((y >> 4) & 0xff) as u8,
        ]
    }

    #[test]
    fn decodes_dualsense_and_ds4_touch_reports() {
        let mut ds = [0u8; 64];
        ds[0] = 0x01;
        ds[10] = 0x02; // clicked
        ds[33..37].copy_from_slice(&encode_pt(3, true, 960, 540));
        ds[37..41].copy_from_slice(&encode_pt(4, false, 0, 0));
        let (pkts, clicked) = parse_report(Sony::DualSense, &ds, false);
        assert!(clicked);
        assert!(pkts.any_touch());
        assert_eq!(pkts.as_slice()[0].points[0], Some(TouchPoint { id: 3, x: 960, y: 540 }));
        assert_eq!(pkts.as_slice()[0].points[1], None);

        let mut ds4_bt = [0u8; 78];
        ds4_bt[0] = 0x11;
        ds4_bt[35] = 1;
        ds4_bt[37..41].copy_from_slice(&encode_pt(1, true, 500, 300));
        ds4_bt[41..45].copy_from_slice(&encode_pt(2, true, 1200, 300));
        let (pkts_bt, clicked_bt) = parse_report(Sony::DualShock4, &ds4_bt, true);
        assert!(!clicked_bt);
        assert!(pkts_bt.any_touch());
        assert_eq!(pkts_bt.as_slice()[0].points[1], Some(TouchPoint { id: 2, x: 1200, y: 300 }));
    }

    #[test]
    fn two_finger_tap_detects_clean_tap_and_rejects_slip_or_click() {
        let t0 = Instant::now();
        let frame = |pts: [Option<TouchPoint>; 2]| TouchPackets::one(TouchFrame { width: 1920, points: pts });
        let p0 = Some(TouchPoint { id: 0, x: 400, y: 400 });
        let p1 = Some(TouchPoint { id: 1, x: 1400, y: 400 });

        let mut tap = TwoFingerTap::default();
        assert!(!tap.update(&frame([p0, p1]), false, t0));
        assert!(tap.update(&frame([None, None]), false, t0 + Duration::from_millis(120)));

        // Slip spoils tap
        let mut slip = TwoFingerTap::default();
        assert!(!slip.update(&frame([p0, p1]), false, t0));
        let moved = Some(TouchPoint { id: 0, x: 700, y: 400 });
        assert!(!slip.update(&frame([moved, p1]), false, t0 + Duration::from_millis(60)));
        assert!(!slip.update(&frame([None, None]), false, t0 + Duration::from_millis(120)));

        // Click spoils tap
        let mut click = TwoFingerTap::default();
        assert!(!click.update(&frame([p0, p1]), true, t0));
        assert!(!click.update(&frame([None, None]), false, t0 + Duration::from_millis(120)));

        // Timeout spoils tap
        let mut slow = TwoFingerTap::default();
        assert!(!slow.update(&frame([p0, p1]), false, t0));
        assert!(!slow.update(&frame([None, None]), false, t0 + Duration::from_millis(500)));
    }
}
