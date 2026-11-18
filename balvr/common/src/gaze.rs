//! Binocular gaze geometry shared by the headset and the streamer. Directions are unit vectors,
//! positions are meters, all in one head-local frame.

use glam::{Quat, Vec3};

/// Farthest fixation distance in meters. Vergence cannot tell distances past this apart.
pub const MAX_FIXATION_DISTANCE: f32 = 100.0;
/// Nearest fixation distance in meters. Eyes cannot converge closer than this.
pub const MIN_FIXATION_DISTANCE: f32 = 0.1;
/// Below this eye openness the eyelid covers the pupil and the reported gaze is not where the
/// eye looks.
pub const BLINK_OPENNESS: f32 = 0.3;

// Eye separations outside this range are not two eyes in meters: the runtime's gaze origins are
// in other units or not filled in, so the view IPD is used instead.
const MIN_EYE_SEPARATION: f32 = 0.04;
const MAX_EYE_SEPARATION: f32 = 0.085;
// Directions shorter than this are not directions. Runtimes need not normalize them: Pico's
// per-eye directions are on the z = -1 plane, longer than 1 away from straight ahead.
const MIN_DIRECTION_LENGTH: f32 = 0.5;

/// Distance in meters from the point between the eyes to where the left and right gazes cross.
///
/// Uses only dot products, so it holds in any frame the runtime reports both eyes in, including a
/// mirrored one. `origins` are the left and right gaze origins in that frame. When they are
/// missing or not a plausible eye separation, `ipd` is used, the fixation is assumed straight
/// ahead of the eyes, and diverging gazes cannot be told from converging ones. Returns None for
/// vectors that are not directions.
pub fn vergence_fixation_distance(
    directions: [Vec3; 2],
    origins: Option<[Vec3; 2]>,
    ipd: f32,
) -> Option<f32> {
    let [left, right] = directions;
    if !left.is_finite()
        || !right.is_finite()
        || left.length() < MIN_DIRECTION_LENGTH
        || right.length() < MIN_DIRECTION_LENGTH
    {
        return None;
    }
    let (left, right) = (left.normalize(), right.normalize());
    let cos = left.dot(right).clamp(-1.0, 1.0);

    let baseline = origins
        .map(|[left_origin, right_origin]| right_origin - left_origin)
        .filter(|baseline| {
            baseline.is_finite()
                && (MIN_EYE_SEPARATION..=MAX_EYE_SEPARATION).contains(&baseline.length())
        });
    let distance = if let Some(baseline) = baseline {
        // Closest approach of the two rays: left origin + t_left * left meets
        // right origin + t_right * right. The fixation point is halfway between the two closest
        // points, so its distance from the eyes' midpoint is half of |t_left left + t_right right|.
        // 1 - cos², from the cross product: subtracting from 1 loses it for nearly parallel gazes.
        let denominator = left.cross(right).length_squared();
        if denominator <= f32::EPSILON {
            return Some(MAX_FIXATION_DISTANCE);
        }
        let left_offset = -left.dot(baseline);
        let right_offset = -right.dot(baseline);
        let t_left = (cos * right_offset - left_offset) / denominator;
        let t_right = (right_offset - cos * left_offset) / denominator;
        // The rays meet behind the eyes: parallel or diverging, the eyes look far away.
        if t_left <= 0.0 || t_right <= 0.0 {
            return Some(MAX_FIXATION_DISTANCE);
        }
        (t_left * t_left + t_right * t_right + 2.0 * t_left * t_right * cos).sqrt() * 0.5
    } else if ipd.is_finite() && ipd > 0.0 {
        let tan = (cos.acos() * 0.5).tan();
        if tan <= ipd * 0.5 / MAX_FIXATION_DISTANCE {
            return Some(MAX_FIXATION_DISTANCE);
        }
        ipd * 0.5 / tan
    } else {
        return None;
    };

    distance
        .is_finite()
        .then(|| distance.clamp(MIN_FIXATION_DISTANCE, MAX_FIXATION_DISTANCE))
}

/// Each eye's direction to the point `fixation_distance` meters along `direction` from the point
/// between `eyes`. Both are `direction` when the distance is not usable.
pub fn fixation_directions(direction: Vec3, fixation_distance: f32, eyes: [Vec3; 2]) -> [Vec3; 2] {
    let direction = direction.normalize();
    if !fixation_distance.is_finite() || fixation_distance <= 0.0 {
        return [direction; 2];
    }
    let fixation = (eyes[0] + eyes[1]) * 0.5 + direction * fixation_distance;
    eyes.map(|eye| {
        (fixation - eye)
            .try_normalize()
            .filter(|eye_direction| eye_direction.is_finite())
            .unwrap_or(direction)
    })
}

/// Per-eye gaze orientations (-Z along each gaze) converging where `combined` crosses
/// `fixation_distance`. Each keeps the roll of `combined`.
pub fn fixation_orientations(combined: Quat, fixation_distance: f32, eyes: [Vec3; 2]) -> [Quat; 2] {
    let direction = combined * Vec3::NEG_Z;
    fixation_directions(direction, fixation_distance, eyes)
        .map(|eye_direction| Quat::from_rotation_arc(direction, eye_direction) * combined)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IPD: f32 = 0.064;
    const EYES: [Vec3; 2] = [
        Vec3::new(-IPD / 2.0, 0.0, 0.0),
        Vec3::new(IPD / 2.0, 0.0, 0.0),
    ];

    fn gazes_at(point: Vec3) -> [Vec3; 2] {
        EYES.map(|eye| (point - eye).normalize())
    }

    #[test]
    fn converging_gazes_give_their_distance() {
        for distance in [0.3, 0.5, 1.0, 2.0] {
            let point = Vec3::new(0.0, 0.0, -distance);
            let result = vergence_fixation_distance(gazes_at(point), Some(EYES), 0.0).unwrap();
            assert!(
                (result - distance).abs() < distance * 1e-3,
                "{distance} -> {result}"
            );
        }
    }

    #[test]
    fn distance_holds_in_rotated_and_mirrored_frames() {
        let point = Vec3::new(0.1, -0.05, -0.6);
        let expected = vergence_fixation_distance(gazes_at(point), Some(EYES), 0.0).unwrap();
        let rotation = Quat::from_euler(glam::EulerRot::YXZ, 0.7, -0.3, 1.1);
        let mirror = Vec3::new(1.0, 1.0, -1.0);
        let transform = |v: Vec3| rotation * v * mirror;
        let result = vergence_fixation_distance(
            gazes_at(point).map(transform),
            Some(EYES.map(transform)),
            0.0,
        )
        .unwrap();
        assert!((result - expected).abs() < 1e-3, "{expected} -> {result}");
    }

    #[test]
    fn far_off_axis_unnormalized_directions_count() {
        // Pico's per-eye directions sit on the z = -1 plane, 1.3 long at 40° off axis.
        let point = Vec3::new(-0.5, 0.0, -0.6);
        let on_plane = gazes_at(point).map(|direction| direction / -direction.z);
        let result = vergence_fixation_distance(on_plane, Some(EYES), 0.0).unwrap();
        assert!((result - point.length()).abs() < 1e-3, "{result}");
    }

    #[test]
    fn parallel_and_diverging_gazes_are_far() {
        let parallel = [Vec3::NEG_Z; 2];
        assert_eq!(
            vergence_fixation_distance(parallel, Some(EYES), IPD),
            Some(MAX_FIXATION_DISTANCE)
        );
        let diverging = [
            Vec3::new(-0.05, 0.0, -1.0).normalize(),
            Vec3::new(0.05, 0.0, -1.0).normalize(),
        ];
        assert_eq!(
            vergence_fixation_distance(diverging, Some(EYES), IPD),
            Some(MAX_FIXATION_DISTANCE)
        );
    }

    #[test]
    fn implausible_origins_fall_back_to_ipd() {
        let point = Vec3::new(0.0, 0.0, -0.5);
        // Origins in millimeters are not an eye separation in meters.
        let result =
            vergence_fixation_distance(gazes_at(point), Some(EYES.map(|e| e * 1000.0)), IPD)
                .unwrap();
        assert!((result - 0.5).abs() < 1e-3);
    }

    #[test]
    fn non_directions_are_rejected() {
        assert_eq!(
            vergence_fixation_distance([Vec3::ZERO, Vec3::NEG_Z], Some(EYES), IPD),
            None
        );
        assert_eq!(
            vergence_fixation_distance([Vec3::splat(f32::NAN), Vec3::NEG_Z], None, IPD),
            None
        );
    }

    #[test]
    fn orientations_meet_at_the_fixation_point() {
        let combined = Quat::from_rotation_y(0.3) * Quat::from_rotation_x(-0.1);
        let distance = 0.4;
        let point = (EYES[0] + EYES[1]) * 0.5 + combined * Vec3::NEG_Z * distance;
        let orientations = fixation_orientations(combined, distance, EYES);
        for (orientation, eye) in orientations.iter().zip(EYES) {
            let expected = (point - eye).normalize();
            assert!((*orientation * Vec3::NEG_Z).dot(expected) > 1.0 - 1e-5);
        }
        let result =
            vergence_fixation_distance(orientations.map(|q| q * Vec3::NEG_Z), Some(EYES), 0.0)
                .unwrap();
        assert!((result - distance).abs() < 1e-3);
    }
}
