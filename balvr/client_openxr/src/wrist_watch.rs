//! Compact, glanceable Wrist Watch HUD on the outside (dorsal/back) of the left wrist.
//!
//! Roll your left wrist naturally toward your face (like checking a real wristwatch) and hold
//! briefly (250 ms) to display local time, real PC game FPS, PC CPU/RAM usage, headset &
//! controller status, and connected PICO Motion Tracker batteries. Zero GPU cost when lowered.

use crate::desktop_panel::MenuFrame;
use balvr_common::{
    Pose,
    glam::{Mat3, Quat, Vec3},
};
use balvr_graphics::MenuQuad;
use balvr_packets::PcTelemetry;
use std::time::{Duration, Instant};

// Compact smartwatch proportions matching `WATCH_LABELS` (448x76 = 5.89:1, centered, 38px font).
const WATCH_W_M: f32 = 0.116;
const WATCH_ROW_H_M: f32 = 0.0195;
const WATCH_PAD_Y_M: f32 = 0.007;

// Glance thresholds (with hysteresis + deliberate dwell so fast Beat Saber swings never trigger).
const SHOW_NORMAL_DOT: f32 = 0.60;
const HIDE_NORMAL_DOT: f32 = 0.42;
const SHOW_GAZE_DOT: f32 = 0.70;
const HIDE_GAZE_DOT: f32 = 0.54;
const MIN_DIST_M: f32 = 0.14;
const MAX_DIST_M: f32 = 0.72;
const GLANCE_DWELL: Duration = Duration::from_millis(250);
const MAX_WRIST_SPEED_MPS: f32 = 0.65;
const FADE_SPEED: f32 = 9.5;

const BG_BORDER: [f32; 4] = [0.08, 0.13, 0.22, 1.0];
const BG_CARD: [f32; 4] = [0.008, 0.012, 0.022, 0.96];
const TEXT_TIME: [f32; 4] = [0.96, 0.98, 1.00, 1.0];
const TEXT_SUB: [f32; 4] = [0.62, 0.76, 0.96, 1.0];
const TEXT_BATT: [f32; 4] = [0.52, 0.88, 0.74, 1.0];
const TEXT_MUTED: [f32; 4] = [0.46, 0.58, 0.76, 1.0];

#[derive(Clone, Debug)]
pub struct WatchTelemetry {
    /// Real PC game FPS (from incoming VR video frames, NOT headset display refresh).
    pub game_fps: Option<u32>,
    pub pc: Option<PcTelemetry>,
    pub battery: Option<(u8, bool)>,
    pub controllers_active: [bool; 2],
    /// Connected PICO Motion Trackers as `(short_label, battery_pct)` e.g. `("W", Some(82))`.
    pub trackers: Vec<(&'static str, Option<u8>)>,
    pub overlay_mode: bool,
    pub dark_room: bool,
}

#[derive(Clone, Copy, Default)]
enum GlanceState {
    #[default]
    Idle,
    Dwelling {
        since: Instant,
    },
    Engaged,
}

pub struct WristWatch {
    pose: Pose,
    alpha: f32,
    glance: GlanceState,
    prev_wrist_pos: Option<Vec3>,
}

impl Default for WristWatch {
    fn default() -> Self {
        Self {
            pose: Pose::IDENTITY,
            alpha: 0.0,
            glance: GlanceState::Idle,
            prev_wrist_pos: None,
        }
    }
}

/// Formats the headset's local wall-clock time as `H:MM AM/PM`.
fn format_local_time() -> String {
    #[cfg(unix)]
    {
        #[repr(C)]
        struct Tm {
            tm_sec: i32,
            tm_min: i32,
            tm_hour: i32,
            tm_mday: i32,
            tm_mon: i32,
            tm_year: i32,
            tm_wday: i32,
            tm_yday: i32,
            tm_isdst: i32,
            tm_gmtoff: isize,
            tm_zone: *const u8,
        }
        unsafe extern "C" {
            fn time(t: *mut i64) -> i64;
            fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
        }
        unsafe {
            let now = time(std::ptr::null_mut());
            let mut tm = std::mem::zeroed::<Tm>();
            if !localtime_r(&now, &mut tm).is_null() {
                let (hour12, suffix) = match tm.tm_hour {
                    0 => (12, "AM"),
                    1..=11 => (tm.tm_hour, "AM"),
                    12 => (12, "PM"),
                    h => (h - 12, "PM"),
                };
                return format!("{hour12}:{:02} {suffix}", tm.tm_min);
            }
        }
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mins = (secs / 60) % (24 * 60);
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

/// Computes the watch face pose on the **outside/back (dorsal `-X`)** of the left wrist from the
/// left controller's OpenXR grip pose. Rolling your left wrist naturally toward your face brings
/// the watch straight up to your eyes, right-side-up:
/// - Watch `+X` (text left→right) = Grip `-Z` (elbow → knuckles)
/// - Watch `+Y` (text bottom→top) = Grip `-Y` (thumb → pinky when wrist is rolled across chest)
/// - Watch `+Z` (face normal)     = Grip `-X` (straight out the back of the left wrist)
pub fn watch_pose_from_left_grip(grip: Pose) -> Pose {
    let base = Quat::from_mat3(&Mat3::from_cols(Vec3::NEG_Z, Vec3::NEG_Y, Vec3::NEG_X));
    let local_offset = Pose {
        position: Vec3::new(-0.036, 0.0, 0.088),
        orientation: base * Quat::from_rotation_z(22.5_f32.to_radians()),
    };
    grip * local_offset
}

impl WristWatch {
    pub fn is_visible(&self) -> bool {
        self.alpha > 0.01
    }

    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// Updates the wrist pose and glance fade-in/out.
    pub fn update(&mut self, head: Pose, gaze: Option<Pose>, left_grip: Option<Pose>, dt: f32) {
        let Some(grip) = left_grip else {
            self.glance = GlanceState::Idle;
            self.prev_wrist_pos = None;
            self.alpha = (self.alpha - FADE_SPEED * dt.clamp(0.0, 0.1)).max(0.0);
            return;
        };

        let speed = self
            .prev_wrist_pos
            .map_or(0.0, |prev| prev.distance(grip.position) / dt.max(0.004));
        self.prev_wrist_pos = Some(grip.position);
        self.pose = watch_pose_from_left_grip(grip);

        let to_head_vec = head.position - self.pose.position;
        let dist = to_head_vec.length();
        let look_pose = gaze.unwrap_or(head);
        let look_fwd = (look_pose.orientation * Vec3::NEG_Z).normalize_or_zero();
        let to_watch = (-to_head_vec).normalize_or_zero();
        let watch_normal = (self.pose.orientation * Vec3::Z).normalize_or_zero();

        let normal_dot = watch_normal.dot(to_head_vec.normalize_or_zero());
        let gaze_dot = look_fwd.dot(to_watch);

        let in_range = (MIN_DIST_M..=MAX_DIST_M).contains(&dist);
        self.glance = match self.glance {
            GlanceState::Engaged => {
                if in_range && normal_dot > HIDE_NORMAL_DOT && gaze_dot > HIDE_GAZE_DOT {
                    GlanceState::Engaged
                } else {
                    GlanceState::Idle
                }
            }
            GlanceState::Idle | GlanceState::Dwelling { .. } => {
                if in_range
                    && speed <= MAX_WRIST_SPEED_MPS
                    && normal_dot > SHOW_NORMAL_DOT
                    && gaze_dot > SHOW_GAZE_DOT
                {
                    let since = match self.glance {
                        GlanceState::Dwelling { since } => since,
                        _ => Instant::now(),
                    };
                    if since.elapsed() >= GLANCE_DWELL {
                        GlanceState::Engaged
                    } else {
                        GlanceState::Dwelling { since }
                    }
                } else {
                    GlanceState::Idle
                }
            }
        };

        let target_alpha = if matches!(self.glance, GlanceState::Engaged) {
            0.96
        } else {
            0.0
        };
        let step = FADE_SPEED * dt.clamp(0.0, 0.1);
        if self.alpha < target_alpha {
            self.alpha = (self.alpha + step).min(target_alpha);
        } else {
            self.alpha = (self.alpha - step).max(target_alpha);
        }
    }

    fn card_height(row_count: usize) -> f32 {
        row_count as f32 * WATCH_ROW_H_M + WATCH_PAD_Y_M * 2.0
    }

    pub fn frame(&self, row_count: usize) -> Option<MenuFrame> {
        let h = Self::card_height(row_count);
        self.is_visible().then_some(MenuFrame {
            pose: self.pose,
            width_m: WATCH_W_M * 1.06,
            height_m: h * 1.08,
            button_height_m: WATCH_ROW_H_M,
        })
    }

    pub fn labels(&self, telemetry: &WatchTelemetry) -> Vec<String> {
        let time_str = format_local_time();
        let row0 = match telemetry.game_fps {
            Some(fps) if telemetry.overlay_mode => format!("{time_str}  ·  {fps} fps"),
            _ => time_str,
        };
        let row1 = if let Some(pc) = telemetry.pc {
            format!(
                "CPU {}%  ·  RAM {:.0}/{:.0}G",
                pc.cpu_pct, pc.ram_used_gb, pc.ram_total_gb
            )
        } else if telemetry.overlay_mode {
            "VR Mode".to_string()
        } else if telemetry.dark_room {
            "Desktop  ·  Dark Room".to_string()
        } else {
            "Desktop  ·  Passthrough".to_string()
        };
        let batt_str = match telemetry.battery {
            Some((pct, true)) => format!("HMD {pct}%+"),
            Some((pct, false)) => format!("HMD {pct}%"),
            None => "HMD --".to_string(),
        };
        let l_st = if telemetry.controllers_active[0] {
            "ON"
        } else {
            "--"
        };
        let r_st = if telemetry.controllers_active[1] {
            "ON"
        } else {
            "--"
        };
        let row2 = format!("{batt_str}  ·  L:{l_st} R:{r_st}");

        let mut rows = vec![row0, row1, row2];
        if !telemetry.trackers.is_empty() {
            let trk = telemetry
                .trackers
                .iter()
                .map(|(name, pct)| match pct {
                    Some(p) => format!("{name} {p}%"),
                    None => format!("{name} ON"),
                })
                .collect::<Vec<_>>()
                .join("  ");
            rows.push(trk);
        }
        rows
    }

    pub fn quads(&self, row_count: usize) -> Vec<MenuQuad> {
        // Quads are built in local `Pose::IDENTITY` space so moving the wrist never re-renders
        // the watch texture; `PanelSurface` positions it at `self.pose` each frame.
        let total_lines = row_count.max(1) as f32;
        let span = |idx: usize| [idx as f32 / total_lines, (idx + 1) as f32 / total_lines];
        let card_h = Self::card_height(row_count);
        let hw = WATCH_W_M * 0.5;
        let hh = card_h * 0.5;

        let q = |y: f32,
                 q_hw: f32,
                 q_hh: f32,
                 depth: f32,
                 color: [f32; 4],
                 radius: f32,
                 label: bool,
                 label_span: [f32; 2]| MenuQuad {
            center: Vec3::new(0.0, y, depth),
            right: Vec3::X * q_hw,
            up: Vec3::Y * q_hh,
            corner_radius: radius,
            color,
            label,
            label_span,
        };

        let mut quads = Vec::with_capacity(2 + row_count);
        quads.push(q(
            0.0,
            hw + 0.0018,
            hh + 0.0018,
            0.002,
            BG_BORDER,
            0.009,
            false,
            [0.0, 1.0],
        ));
        quads.push(q(0.0, hw, hh, 0.004, BG_CARD, 0.008, false, [0.0, 1.0]));

        let row_colors = [TEXT_TIME, TEXT_SUB, TEXT_BATT, TEXT_MUTED];
        let top_y = hh - WATCH_PAD_Y_M - WATCH_ROW_H_M * 0.5;
        for idx in 0..row_count {
            let y = top_y - idx as f32 * WATCH_ROW_H_M;
            quads.push(q(
                y,
                hw * 0.94,
                WATCH_ROW_H_M * 0.50,
                0.007,
                row_colors[idx.min(row_colors.len() - 1)],
                0.0,
                true,
                span(idx),
            ));
        }

        quads
    }
}
