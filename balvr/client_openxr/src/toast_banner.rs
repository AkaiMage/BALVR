//! Floating Windows Toast Notification banner for VR and Desktop Mode.
//!
//! Displays queued `VrNotification`s one at a time in the upper-center of the user's view with
//! smooth lazy head-follow and fade-in/out. Zero GPU cost when no notification is active.

use crate::desktop_panel::MenuFrame;
use balvr_common::{
    Pose,
    glam::{Mat3, Quat, Vec3},
};
use balvr_graphics::MenuQuad;
use balvr_packets::VrNotification;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const TOAST_W_M: f32 = 0.44;
const TOAST_ROW_H_M: f32 = 0.032;
const TOAST_PAD_Y_M: f32 = 0.014;
const TOAST_DISTANCE_M: f32 = 1.25;
const TOAST_Y_OFFSET_M: f32 = 0.27;
const FOLLOW_RATE: f32 = 5.5;

const FADE_IN_S: f32 = 0.22;
const HOLD_S: f32 = 4.30;
const FADE_OUT_S: f32 = 0.48;
const TOTAL_S: f32 = FADE_IN_S + HOLD_S + FADE_OUT_S;

const BG_BORDER: [f32; 4] = [0.09, 0.16, 0.28, 1.0];
const BG_CARD: [f32; 4] = [0.009, 0.014, 0.026, 0.96];
const ACCENT_BAR: [f32; 4] = [0.16, 0.52, 1.00, 1.0];
const TEXT_APP: [f32; 4] = [0.46, 0.74, 1.00, 1.0];
const TEXT_TITLE: [f32; 4] = [0.96, 0.98, 1.00, 1.0];
const TEXT_BODY: [f32; 4] = [0.68, 0.76, 0.88, 1.0];

struct ActiveToast {
    notif: VrNotification,
    started_at: Instant,
}

pub struct ToastBanner {
    queue: VecDeque<VrNotification>,
    active: Option<ActiveToast>,
    pose: Pose,
    pose_initialized: bool,
    last_update: Instant,
}

impl Default for ToastBanner {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            active: None,
            pose: Pose::IDENTITY,
            pose_initialized: false,
            last_update: Instant::now(),
        }
    }
}

fn target_pose(head: Pose) -> Pose {
    let forward = head.orientation * Vec3::NEG_Z;
    let horiz = Vec3::new(forward.x, 0.0, forward.z);
    let fwd = if horiz.length_squared() > 1e-4 {
        horiz.normalize()
    } else {
        Vec3::NEG_Z
    };
    let pos = head.position + fwd * TOAST_DISTANCE_M + Vec3::new(0.0, TOAST_Y_OFFSET_M, 0.0);
    // Tilt slightly downward so it faces the user's eyes cleanly from above.
    let to_eye = (head.position - pos).normalize_or_zero();
    let z = if to_eye.length_squared() > 1e-4 {
        to_eye
    } else {
        -fwd
    };
    let x = Vec3::Y.cross(z).normalize_or_zero();
    let y = z.cross(x);
    Pose {
        orientation: Quat::from_mat3(&Mat3::from_cols(x, y, z)),
        position: pos,
    }
}

impl ToastBanner {
    pub fn push(&mut self, notif: VrNotification) {
        if self.queue.len() >= 12 {
            self.queue.pop_front();
        }
        self.queue.push_back(notif);
    }

    pub fn is_visible(&self) -> bool {
        self.active.is_some() || !self.queue.is_empty()
    }

    /// Advances the toast queue, fade alpha, and smooth lazy head-follow. Returns `Some(alpha)`
    /// when a toast should be rendered this frame.
    pub fn tick(&mut self, head: Pose) -> Option<f32> {
        let now = Instant::now();
        let dt = now
            .saturating_duration_since(self.last_update)
            .as_secs_f32()
            .clamp(1.0 / 240.0, 0.1);
        self.last_update = now;

        if let Some(active) = &self.active
            && active.started_at.elapsed() >= Duration::from_secs_f32(TOTAL_S)
        {
            self.active = None;
        }
        if self.active.is_none()
            && let Some(next) = self.queue.pop_front()
        {
            self.active = Some(ActiveToast {
                notif: next,
                started_at: now,
            });
            self.pose = target_pose(head);
            self.pose_initialized = true;
        }

        let active = self.active.as_ref()?;
        let target = target_pose(head);
        if !self.pose_initialized {
            self.pose = target;
            self.pose_initialized = true;
        } else {
            let t = 1.0 - (-FOLLOW_RATE * dt).exp();
            self.pose = Pose {
                position: self.pose.position.lerp(target.position, t),
                orientation: self.pose.orientation.slerp(target.orientation, t),
            };
        }

        let elapsed = active.started_at.elapsed().as_secs_f32();
        let alpha = if elapsed < FADE_IN_S {
            (elapsed / FADE_IN_S).clamp(0.0, 1.0)
        } else if elapsed < FADE_IN_S + HOLD_S {
            1.0
        } else {
            (1.0 - (elapsed - FADE_IN_S - HOLD_S) / FADE_OUT_S).clamp(0.0, 1.0)
        };
        (alpha > 0.01).then_some(alpha * 0.96)
    }

    pub fn labels(&self) -> Vec<String> {
        let Some(active) = &self.active else {
            return Vec::new();
        };
        let mut rows = Vec::with_capacity(3);
        rows.push(active.notif.app.clone());
        if !active.notif.title.is_empty() {
            rows.push(active.notif.title.clone());
        }
        if !active.notif.body.is_empty() {
            rows.push(active.notif.body.clone());
        }
        rows
    }

    fn card_height(row_count: usize) -> f32 {
        row_count.max(1) as f32 * TOAST_ROW_H_M + TOAST_PAD_Y_M * 2.0
    }

    pub fn frame(&self, row_count: usize) -> Option<MenuFrame> {
        self.active.as_ref()?;
        let h = Self::card_height(row_count);
        Some(MenuFrame {
            pose: self.pose,
            width_m: TOAST_W_M * 1.04,
            height_m: h * 1.08,
            button_height_m: TOAST_ROW_H_M,
        })
    }

    pub fn quads(&self, row_count: usize) -> Vec<MenuQuad> {
        let total_lines = row_count.max(1) as f32;
        let span = |idx: usize| [idx as f32 / total_lines, (idx + 1) as f32 / total_lines];
        let card_h = Self::card_height(row_count);
        let hw = TOAST_W_M * 0.5;
        let hh = card_h * 0.5;

        let q = |x: f32,
                 y: f32,
                 q_hw: f32,
                 q_hh: f32,
                 depth: f32,
                 color: [f32; 4],
                 radius: f32,
                 label: bool,
                 label_span: [f32; 2]| MenuQuad {
            center: Vec3::new(x, y, depth),
            right: Vec3::X * q_hw,
            up: Vec3::Y * q_hh,
            corner_radius: radius,
            color,
            label,
            label_span,
        };

        let mut quads = Vec::with_capacity(3 + row_count);
        quads.push(q(
            0.0,
            0.0,
            hw + 0.0025,
            hh + 0.0025,
            0.002,
            BG_BORDER,
            0.015,
            false,
            [0.0, 1.0],
        ));
        quads.push(q(
            0.0,
            0.0,
            hw,
            hh,
            0.004,
            BG_CARD,
            0.013,
            false,
            [0.0, 1.0],
        ));
        // Left accent stripe
        quads.push(q(
            -hw + 0.008,
            0.0,
            0.003,
            hh - 0.012,
            0.006,
            ACCENT_BAR,
            0.002,
            false,
            [0.0, 1.0],
        ));

        let row_colors = [TEXT_APP, TEXT_TITLE, TEXT_BODY];
        let top_y = hh - TOAST_PAD_Y_M - TOAST_ROW_H_M * 0.5;
        for idx in 0..row_count {
            let y = top_y - idx as f32 * TOAST_ROW_H_M;
            quads.push(q(
                0.008,
                y,
                hw - 0.012,
                TOAST_ROW_H_M * 0.52,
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
