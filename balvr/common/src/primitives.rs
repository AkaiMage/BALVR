use glam::{Quat, Vec3};
use serde::{Deserialize, Serialize};
use std::{ops::Mul, time::Duration};

// Field of view in radians
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Copy)]
pub struct Fov {
    pub left: f32,
    pub right: f32,
    pub up: f32,
    pub down: f32,
}

impl Fov {
    pub const DUMMY: Self = Fov {
        left: -1.0,
        right: 1.0,
        up: 1.0,
        down: -1.0,
    };
}

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
pub struct Pose {
    pub orientation: Quat,
    pub position: Vec3,
}

impl Pose {
    pub const IDENTITY: Self = Pose {
        orientation: Quat::IDENTITY,
        position: Vec3::ZERO,
    };

    pub fn inverse(&self) -> Pose {
        let inverse_orientation = self.orientation.conjugate();
        Pose {
            orientation: inverse_orientation,
            position: inverse_orientation * -self.position,
        }
    }
}

impl Mul<Pose> for Pose {
    type Output = Pose;

    fn mul(self, rhs: Pose) -> Pose {
        Pose {
            orientation: self.orientation * rhs.orientation,
            position: self.position + self.orientation * rhs.position,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
pub struct DeviceMotion {
    pub pose: Pose,
    pub linear_velocity: Vec3,
    pub angular_velocity: Vec3,
}

impl Mul<DeviceMotion> for Pose {
    type Output = DeviceMotion;

    fn mul(self, rhs: DeviceMotion) -> DeviceMotion {
        DeviceMotion {
            pose: self * rhs.pose,
            linear_velocity: self.orientation * rhs.linear_velocity,
            angular_velocity: self.orientation * rhs.angular_velocity,
        }
    }
}

// Calculate difference ensuring maximum precision is preserved
fn difference_seconds(from: Duration, to: Duration) -> f32 {
    to.saturating_sub(from).as_secs_f32() - from.saturating_sub(to).as_secs_f32()
}

/// Computes an effective forward prediction duration and end-of-horizon velocity scale for a
/// single velocity/acceleration vector pair.
///
/// - Steady or accelerating motion (`a · v >= 0`) keeps `t_eff == dt_s` (zero added lag).
/// - Decelerating motion (`a · v < 0`, e.g. braking into a Beat Saber wrist reversal) integrates
///   constant deceleration clamped at zero velocity, preventing swing-apex overshoot.
/// - Sharp transverse curvature (`a_perp`) gently shortens tangent extrapolation.
fn damped_horizon(v: Vec3, a: Vec3, dt_s: f32, damping: f32) -> (f32, f32) {
    let damping = damping.clamp(0.0, 1.0);
    if dt_s <= 0.0 || damping <= 0.0 || !v.is_finite() || !a.is_finite() {
        return (dt_s, 1.0);
    }
    let speed = v.length();
    if speed < 1e-4 {
        return (dt_s, 1.0);
    }
    let a_par = a.dot(v) / speed;
    let a_perp = (a - (a_par / speed) * v).length();

    let (mut t_eff, vel_scale) = if a_par < 0.0 {
        let decel = -a_par;
        let t_stop = speed / decel;
        let (t_braked, vel_braked) = if dt_s < t_stop {
            (
                dt_s - 0.5 * (decel / speed) * dt_s * dt_s,
                1.0 - dt_s / t_stop,
            )
        } else {
            (0.5 * t_stop, 0.0)
        };
        (
            dt_s + damping * (t_braked - dt_s),
            1.0 + damping * (vel_braked - 1.0),
        )
    } else {
        (dt_s, 1.0)
    };

    let turn_ratio = (a_perp * dt_s / speed).min(2.0);
    let curve_factor = 1.0 / (1.0 + 0.35 * damping * turn_ratio * turn_ratio);
    t_eff *= curve_factor;

    (t_eff, vel_scale)
}

impl DeviceMotion {
    pub const IDENTITY: Self = DeviceMotion {
        pose: Pose::IDENTITY,
        linear_velocity: Vec3::ZERO,
        angular_velocity: Vec3::ZERO,
    };

    pub fn predict(&self, from_timestamp: Duration, to_timestamp: Duration) -> Self {
        let delta_time_s = difference_seconds(from_timestamp, to_timestamp);

        let delta_position = self.linear_velocity * delta_time_s;
        let delta_orientation = Quat::from_scaled_axis(self.angular_velocity * delta_time_s);

        DeviceMotion {
            pose: Pose {
                orientation: delta_orientation * self.pose.orientation,
                position: self.pose.position + delta_position,
            },
            linear_velocity: self.linear_velocity,
            angular_velocity: self.angular_velocity,
        }
    }

    /// Extrapolates forward by `dt_s` seconds while damping deceleration/reversal overshoot using
    /// short-window `(linear_accel, angular_accel)`. When `reversal_damping == 0.0`, matches
    /// constant-velocity linear extrapolation exactly.
    pub fn predict_damped(
        &self,
        dt_s: f32,
        linear_accel: Vec3,
        angular_accel: Vec3,
        reversal_damping: f32,
    ) -> Self {
        let (lin_dt, lin_scale) =
            damped_horizon(self.linear_velocity, linear_accel, dt_s, reversal_damping);
        let (ang_dt, ang_scale) =
            damped_horizon(self.angular_velocity, angular_accel, dt_s, reversal_damping);

        let delta_position = self.linear_velocity * lin_dt;
        let delta_orientation = Quat::from_scaled_axis(self.angular_velocity * ang_dt);

        DeviceMotion {
            pose: Pose {
                orientation: (delta_orientation * self.pose.orientation).normalize(),
                position: self.pose.position + delta_position,
            },
            linear_velocity: self.linear_velocity * lin_scale,
            angular_velocity: self.angular_velocity * ang_scale,
        }
    }
}

// Per eye view parameters
#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct ViewParams {
    pub pose: Pose,
    pub fov: Fov,
}

impl ViewParams {
    pub const DUMMY: Self = ViewParams {
        pose: Pose::IDENTITY,
        fov: Fov::DUMMY,
    };
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BodySkeletonFb {
    pub upper_body: [Option<Pose>; 18],
    pub lower_body: Option<[Option<Pose>; 14]>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BodySkeletonBd(pub [Option<Pose>; 24]);

#[derive(Serialize, Deserialize, Clone)]
pub enum BodySkeleton {
    Fb(Box<BodySkeletonFb>),
    Bd(Box<BodySkeletonBd>),
}

/// Where a motion tracker is worn, as the headset's body tracking assigned it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MotionTrackerPosition {
    Waist,
    LeftAnkle,
    RightAnkle,
    /// Not assigned yet: body tracking has not run since the tracker connected.
    Unknown,
}

/// A motion tracker connected to the headset.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct MotionTracker {
    pub position: MotionTrackerPosition,
    /// Charge from 0 to 1, when the headset reports one.
    pub battery: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predict_damped_matches_linear_when_damping_is_zero() {
        let motion = DeviceMotion {
            pose: Pose {
                orientation: Quat::from_rotation_x(0.3),
                position: Vec3::new(0.2, 1.1, -0.4),
            },
            linear_velocity: Vec3::new(1.5, -2.0, 0.5),
            angular_velocity: Vec3::new(12.0, -8.0, 4.0),
        };
        let dt = Duration::from_millis(35);
        let linear = motion.predict(Duration::ZERO, dt);
        let damped = motion.predict_damped(
            dt.as_secs_f32(),
            Vec3::new(-40.0, 50.0, -10.0),
            Vec3::new(-500.0, 300.0, -100.0),
            0.0,
        );

        assert!(damped.pose.position.abs_diff_eq(linear.pose.position, 1e-5));
        let dot = damped.pose.orientation.dot(linear.pose.orientation).abs();
        assert!((dot - 1.0).abs() < 1e-5);
        assert!(
            damped
                .linear_velocity
                .abs_diff_eq(linear.linear_velocity, 1e-5)
        );
        assert!(
            damped
                .angular_velocity
                .abs_diff_eq(linear.angular_velocity, 1e-5)
        );
    }

    #[test]
    fn predict_damped_adds_no_lag_on_steady_or_accelerating_swing() {
        let motion = DeviceMotion {
            pose: Pose::IDENTITY,
            linear_velocity: Vec3::new(0.0, -3.0, 0.0),
            angular_velocity: Vec3::new(18.0, 0.0, 0.0),
        };
        let dt = Duration::from_millis(40);
        let linear = motion.predict(Duration::ZERO, dt);
        // Accelerating along the same direction (a · v > 0, no perpendicular curvature).
        let damped = motion.predict_damped(
            dt.as_secs_f32(),
            Vec3::new(0.0, -25.0, 0.0),
            Vec3::new(400.0, 0.0, 0.0),
            0.85,
        );

        assert!(damped.pose.position.abs_diff_eq(linear.pose.position, 1e-5));
        let dot = damped.pose.orientation.dot(linear.pose.orientation).abs();
        assert!((dot - 1.0).abs() < 1e-5);
        assert!(
            damped
                .angular_velocity
                .abs_diff_eq(linear.angular_velocity, 1e-5)
        );
    }

    #[test]
    fn predict_damped_clamps_reversal_at_physical_apex() {
        // 20 rad/s decelerating at -600 rad/s² comes to rest in t_stop = 1/30 s (~33.3 ms),
        // covering 0.5 * 20 * (1/30) = 1/3 rad (~19.1°). Linear prediction over 50 ms would
        // overshoot to 1.0 rad (~57.3°).
        let motion = DeviceMotion {
            pose: Pose::IDENTITY,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::new(20.0, 0.0, 0.0),
        };
        let damped = motion.predict_damped(0.050, Vec3::ZERO, Vec3::new(-600.0, 0.0, 0.0), 1.0);

        let (axis, angle) = damped.pose.orientation.to_axis_angle();
        assert!(axis.abs_diff_eq(Vec3::X, 1e-4));
        assert!(
            (angle - (1.0 / 3.0)).abs() < 1e-4,
            "expected physical stop apex ~0.3333 rad, got {angle}"
        );
        assert!(damped.angular_velocity.abs_diff_eq(Vec3::ZERO, 1e-5));
    }

    #[test]
    fn predict_damped_shortens_tangent_on_sharp_curvature() {
        let motion = DeviceMotion {
            pose: Pose::IDENTITY,
            linear_velocity: Vec3::new(2.0, 0.0, 0.0),
            angular_velocity: Vec3::new(15.0, 0.0, 0.0),
        };
        // Purely perpendicular acceleration (a · v == 0, |a_perp| > 0).
        let damped = motion.predict_damped(
            0.040,
            Vec3::new(0.0, 40.0, 0.0),
            Vec3::new(0.0, 500.0, 0.0),
            0.75,
        );
        let linear = motion.predict(Duration::ZERO, Duration::from_millis(40));

        assert!(damped.pose.position.x > 0.0);
        assert!(damped.pose.position.x < linear.pose.position.x);
        let (_, damped_angle) = damped.pose.orientation.to_axis_angle();
        let (_, linear_angle) = linear.pose.orientation.to_axis_angle();
        assert!(damped_angle > 0.0);
        assert!(damped_angle < linear_angle);
    }
}
