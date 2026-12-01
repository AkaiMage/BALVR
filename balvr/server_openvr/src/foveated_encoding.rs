use balvr_common::{
    BalvrFoveatedEncodingParams, ViewParams, gaze,
    glam::{Quat, UVec2, Vec2, Vec3},
};
use balvr_server_core::{EyeSample, align_foveation_center_shift};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

// Smooths tracker noise while the eye holds still or follows something slowly.
const GAZE_FILTER_TIME_CONSTANT: Duration = Duration::from_millis(30);
// A sample this far from the filtered gaze is a saccade: the center jumps to it instead of easing
// over, which would add the filter's lag to every landing. Tracker noise stays well inside it.
const SACCADE_SNAP_ANGLE: f32 = 3.0 * std::f32::consts::PI / 180.0;
// Vergence is noisier than direction and only shifts each eye's center by a little.
const VERGENCE_FILTER_TIME_CONSTANT: Duration = Duration::from_millis(100);
const INVALID_GAZE_HOLD_DURATION: Duration = Duration::from_secs(1);
// Once the held gaze expires the centers ease back to the configured ones over this long.
const GAZE_LOSS_RETURN_DURATION: Duration = Duration::from_millis(500);
// A frame stamp without its own centers takes the latest earlier ones up to this old.
const CENTER_LOOKUP_MAX_AGE: Duration = Duration::from_millis(100);
// Maximum retained center entries: tracking updates, not video frames.
const CENTER_HISTORY_CAPACITY: usize = 360;
const CENTER_BOUNDARY_EPSILON: f32 = 1e-5;

#[derive(Clone, Copy)]
struct FilteredGaze {
    // Tracking timestamp and server event-processing time of the sample.
    timestamp: Duration,
    processed_at: Instant,
    // Head-local direction, in the head orientation predicted for the frame.
    direction: Vec3,
    // Vergence in diopters (1 / meters), once a fixation distance has arrived.
    diopters: Option<f32>,
}

#[derive(Clone, Copy)]
enum GazeTrackState {
    Static,
    Tracking {
        sample: FilteredGaze,
        /// Tracking timestamp and centers of the last update that produced valid gaze centers.
        last_centers: Option<(Duration, [[f32; 2]; 2])>,
    },
    Returning {
        started_at: Duration,
        from_centers: [[f32; 2]; 2],
    },
}

pub struct EyeTrackedFoveation {
    pub view_params: Option<[ViewParams; 2]>,
    params: BalvrFoveatedEncodingParams,
    // Total non-central extent on each axis, in pixels (both edges combined).
    edge_size: Vec2,
    last_update_timestamp: Option<Duration>,
    track_state: GazeTrackState,
    center_history: VecDeque<(Duration, [[f32; 2]; 2])>,
}

impl EyeTrackedFoveation {
    pub fn new(params: BalvrFoveatedEncodingParams, view_resolution: UVec2) -> Self {
        let resolution = view_resolution.as_vec2();

        Self {
            view_params: None,
            params,
            edge_size: resolution - Vec2::from_array(params.center_size) * resolution,
            last_update_timestamp: None,
            track_state: GazeTrackState::Static,
            center_history: VecDeque::new(),
        }
    }

    /// Update from the eye sample at the tracking `poll_timestamp`, used for filtering and history.
    /// `head_correction` rotates the head-local gaze into the head orientation the frame is
    /// rendered with: predicted head orientation inverse times sampled head orientation. While
    /// the head turns the eyes hold on the world, so they counter-rotate in the head by as much.
    /// `now` is the server's monotonic time when handling the event. Either clock can expire a
    /// held sample; missing, invalid or blinking gaze does not refresh its age.
    pub fn update(
        &mut self,
        timestamp: Duration,
        sample: EyeSample,
        head_correction: Quat,
        now: Instant,
    ) {
        // Duplicate or reordered tracking packets must not rewind or refresh the filter.
        if self
            .last_update_timestamp
            .is_some_and(|previous| timestamp <= previous)
        {
            return;
        }
        self.last_update_timestamp = Some(timestamp);

        if let GazeTrackState::Tracking {
            sample: previous,
            last_centers,
        } = self.track_state
            && (timestamp.saturating_sub(previous.timestamp) > INVALID_GAZE_HOLD_DURATION
                || now.saturating_duration_since(previous.processed_at)
                    > INVALID_GAZE_HOLD_DURATION)
        {
            self.track_state = match last_centers {
                Some((lost_at, from_centers)) => GazeTrackState::Returning {
                    started_at: lost_at,
                    from_centers,
                },
                None => GazeTrackState::Static,
            };
        }

        // A blink holds the last gaze instead of following the eyelid.
        let blinking = sample
            .openness
            .is_some_and(|openness| openness < gaze::BLINK_OPENNESS);
        if !blinking
            && let Some(orientation) = sample.gaze
            && orientation.is_finite()
            && orientation.length_squared().is_finite()
            && orientation.length_squared() > f32::EPSILON
            && head_correction.is_finite()
        {
            let direction =
                (head_correction.normalize() * (orientation.normalize() * Vec3::NEG_Z)).normalize();
            if direction.z < -f32::EPSILON {
                let diopters = sample
                    .fixation_distance
                    .filter(|distance| distance.is_finite() && *distance > 0.0)
                    .map(|distance| 1.0 / distance);
                let (prev_sample, prev_centers) = match self.track_state {
                    GazeTrackState::Tracking {
                        sample,
                        last_centers,
                    } => (Some(sample), last_centers),
                    GazeTrackState::Returning {
                        started_at,
                        from_centers,
                    } => (None, Some((started_at, from_centers))),
                    GazeTrackState::Static => (None, None),
                };
                let filtered = match prev_sample {
                    Some(previous)
                        if previous.direction.angle_between(direction) <= SACCADE_SNAP_ANGLE =>
                    {
                        let delta = timestamp.saturating_sub(previous.timestamp).as_secs_f32();
                        let alpha = |time_constant: Duration| {
                            1.0 - (-delta / time_constant.as_secs_f32()).exp()
                        };
                        FilteredGaze {
                            timestamp,
                            processed_at: now,
                            direction: previous
                                .direction
                                .lerp(direction, alpha(GAZE_FILTER_TIME_CONSTANT))
                                .normalize(),
                            diopters: match (previous.diopters, diopters) {
                                (Some(previous), Some(current)) => Some(
                                    previous
                                        + (current - previous)
                                            * alpha(VERGENCE_FILTER_TIME_CONSTANT),
                                ),
                                (previous, current) => current.or(previous),
                            },
                        }
                    }
                    previous => FilteredGaze {
                        timestamp,
                        processed_at: now,
                        direction,
                        diopters: diopters.or(previous.and_then(|previous| previous.diopters)),
                    },
                };
                self.track_state = GazeTrackState::Tracking {
                    sample: filtered,
                    last_centers: prev_centers,
                };
            }
        }

        let centers = match self.track_state {
            GazeTrackState::Tracking {
                sample:
                    FilteredGaze {
                        direction,
                        diopters,
                        ..
                    },
                ..
            } => {
                let Some(centers) = self.gaze_centers(direction, diopters) else {
                    return;
                };
                if let GazeTrackState::Tracking {
                    ref mut last_centers,
                    ..
                } = self.track_state
                {
                    *last_centers = Some((timestamp, centers));
                }
                centers
            }
            GazeTrackState::Returning {
                started_at,
                from_centers,
            } => {
                // The held gaze expired: ease back to the configured centers instead of jumping
                // there, which shows as the sharp region snapping across the view.
                let progress = timestamp.saturating_sub(started_at).as_secs_f32()
                    / GAZE_LOSS_RETURN_DURATION.as_secs_f32();
                if progress >= 1.0 {
                    self.track_state = GazeTrackState::Static;
                    return;
                }
                self.static_blend(from_centers, progress)
            }
            GazeTrackState::Static => return,
        };
        self.center_history.push_back((timestamp, centers));
        while self.center_history.len() > CENTER_HISTORY_CAPACITY {
            self.center_history.pop_front();
        }
    }

    /// `from` centers moved `progress` (0 to 1) of the way to the configured ones, aligned.
    fn static_blend(&self, from: [[f32; 2]; 2], progress: f32) -> [[f32; 2]; 2] {
        let [edge_ratio_x, edge_ratio_y] = self.params.edge_ratio;
        let mut centers = from;
        for (eye, center) in centers.iter_mut().enumerate() {
            let target = self.params.center_shifts[eye];
            let x = center[0] + (target[0] - center[0]) * progress;
            let y = center[1] + (target[1] - center[1]) * progress;
            *center = [
                align_foveation_center_shift(x, self.edge_size.x, edge_ratio_x),
                align_foveation_center_shift(y, self.edge_size.y, edge_ratio_y),
            ];
        }
        centers
    }

    /// Aligned centers for a head-local gaze `direction` and vergence in `diopters`, with the
    /// right eye's X mirrored as packed. None until this client's view poses and FOV arrive.
    fn gaze_centers(&self, direction: Vec3, diopters: Option<f32>) -> Option<[[f32; 2]; 2]> {
        // Wait for this client's real eye poses and FOV, including after a reconnect.
        let view_params = self.view_params?;
        let center_size = Vec2::from_array(self.params.center_size);
        let [left_view, right_view] = view_params;
        // Each eye looks at the fixation point from its own position. Without a vergence distance
        // both look along the shared direction, as at infinity.
        let fixation_distance = diopters
            .filter(|diopters| *diopters > 1.0 / gaze::MAX_FIXATION_DISTANCE)
            .map(|diopters| 1.0 / diopters);
        let project = |direction: Vec3| {
            let [left, right] = fixation_distance.map_or([direction; 2], |distance| {
                gaze::fixation_directions(
                    direction,
                    distance,
                    view_params.map(|view| view.pose.position),
                )
            });
            Some([
                project_gaze(left, left_view, center_size)?,
                project_gaze(right, right_view, center_size)?,
            ])
        };
        let mut centers = project(direction)?;
        if centers
            .iter()
            .any(|center| center.abs().cmpgt(Vec2::ONE).any())
        {
            // Constrain the shared ray before projecting it again. Clamping each eye alone can
            // move their high-density regions to different visual directions at the FOV edges.
            let mut boundaries = [(Vec2::ZERO, 0.0); 8];
            // Work on the head-local z = -1 plane, correcting only X and Y.
            let ray = direction / -direction.z;
            for (boundaries, view) in boundaries.chunks_exact_mut(4).zip(view_params) {
                let lower = Vec2::new(view.fov.left.tan(), view.fov.down.tan());
                let upper = Vec2::new(view.fov.right.tan(), view.fov.up.tan());
                // Inset the FOV so the entire central region stays within the view.
                let margin = (upper - lower) * center_size * 0.5;
                let lower = lower + margin;
                let upper = upper - margin;

                for (boundary, normal) in boundaries.iter_mut().zip([
                    Vec3::new(1.0, 0.0, lower.x),
                    Vec3::new(-1.0, 0.0, -upper.x),
                    Vec3::new(0.0, 1.0, lower.y),
                    Vec3::new(0.0, -1.0, -upper.y),
                ]) {
                    let normal = view.pose.orientation * normal;
                    // normal.dot(ray + (dx, dy, 0)) >= 0 becomes normal.xy.dot(correction) >= offset.
                    // offset = -normal.dot(ray) is not a distance: the normal is not normalized.
                    *boundary = (normal.truncate(), -normal.dot(ray));
                }
            }

            let mut maybe_correction: Option<Vec2> = None;
            let mut consider_correction = |candidate: Vec2| {
                if candidate.is_finite()
                    && boundaries.iter().all(|(normal, offset)| {
                        normal.dot(candidate) + CENTER_BOUNDARY_EPSILON >= *offset
                    })
                    && maybe_correction.is_none_or(|previous| {
                        candidate.length_squared() < previous.length_squared()
                    })
                {
                    maybe_correction = Some(candidate);
                }
            };

            // The current ray is outside the feasible region. Its shortest 2D correction is a
            // projection onto a boundary or a boundary intersection, not a minimum-angle rotation.
            for (index, (normal, offset)) in boundaries.iter().enumerate() {
                if normal.length_squared() > f32::EPSILON {
                    consider_correction(*normal * (*offset / normal.length_squared()));
                }
                for (other_normal, other_offset) in boundaries.iter().skip(index + 1) {
                    let determinant = normal.perp_dot(*other_normal);
                    if determinant.abs() > f32::EPSILON {
                        consider_correction(Vec2::new(
                            (offset * other_normal.y - normal.y * other_offset) / determinant,
                            (normal.x * other_offset - offset * other_normal.x) / determinant,
                        ));
                    }
                }
            }

            // Fixed-size regions need not have a shared solution. If no correction is usable,
            // keep the original projections; alignment below clamps each eye independently.
            if let Some(correction) = maybe_correction {
                let corrected = ray + correction.extend(0.0);
                if let Some(corrected_centers) = project(corrected) {
                    centers = corrected_centers;
                }
            }
        }

        let [left, right] = centers;
        let [edge_ratio_x, edge_ratio_y] = self.params.edge_ratio;
        // Only the right eye's X coordinate is mirrored in the packed encoder texture.
        // Per-eye quantization and the reserved boundary step can shift centers away from the
        // shared direction even when a common correction was found above.
        let centers = [left, Vec2::new(-right.x, right.y)].map(|center| {
            [
                align_foveation_center_shift(center.x, self.edge_size.x, edge_ratio_x),
                align_foveation_center_shift(center.y, self.edge_size.y, edge_ratio_y),
            ]
        });
        Some(centers)
    }

    /// Aligned centers for the tracking timestamp, or for the latest one before it within
    /// `CENTER_LOOKUP_MAX_AGE`: a frame rendered for a stamp the filter skipped, such as a
    /// reordered packet, keeps the gaze instead of jumping to the configured centers.
    pub fn centers(&self, timestamp: Duration) -> Option<[[f32; 2]; 2]> {
        self.center_history
            .iter()
            .rev()
            .find(|(sample_timestamp, _)| {
                *sample_timestamp <= timestamp
                    && timestamp - *sample_timestamp <= CENTER_LOOKUP_MAX_AGE
            })
            .map(|(_, centers)| *centers)
    }
}

// Project one eye's head-local gaze direction; view orientation maps eye-local to head-local.
// Return center shifts, not UVs, before right-eye X mirroring, alignment, or clamping.
fn project_gaze(direction: Vec3, view: ViewParams, center_size: Vec2) -> Option<Vec2> {
    let direction = view.pose.orientation.inverse() * direction;
    if !direction.is_finite() || direction.z >= -f32::EPSILON {
        return None;
    }

    let lower = Vec2::new(view.fov.left.tan(), view.fov.down.tan());
    let upper = Vec2::new(view.fov.right.tan(), view.fov.up.tan());
    let span = upper - lower;
    if !span.is_finite() || span.cmple(Vec2::splat(f32::EPSILON)).any() {
        return None;
    }
    let tangent = direction.truncate() / -direction.z;
    // Image UVs have Y pointing down, opposite to eye-local Y.
    let uv = Vec2::new(
        (tangent.x - lower.x) / span.x,
        (upper.y - tangent.y) / span.y,
    );
    // center_size is a fraction of the view: shift = (uv - 0.5) * 2 / (1 - center_size).
    // On a movable axis, 0 centers the region and +/-1 touches a view edge; values may exceed this.
    let movable_fraction = Vec2::ONE - center_size;
    let center_shift = Vec2::new(
        if movable_fraction.x > f32::EPSILON {
            (uv.x - 0.5) * 2.0 / movable_fraction.x
        } else {
            0.0
        },
        if movable_fraction.y > f32::EPSILON {
            (uv.y - 0.5) * 2.0 / movable_fraction.y
        } else {
            0.0
        },
    );

    center_shift.is_finite().then_some(center_shift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::{Fov, Pose};

    const IPD: f32 = 0.064;
    const FRAME: Duration = Duration::from_micros(11_111);

    fn foveation() -> EyeTrackedFoveation {
        let mut foveation = EyeTrackedFoveation::new(
            BalvrFoveatedEncodingParams {
                center_size: [0.25, 0.25],
                edge_ratio: [1.0, 1.0],
                ..Default::default()
            },
            UVec2::splat(2000),
        );
        let fov = Fov {
            left: -0.87,
            right: 0.87,
            up: 0.87,
            down: -0.87,
        };
        foveation.view_params = Some([-1.0, 1.0].map(|side| ViewParams {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(side * IPD / 2.0, 0.0, 0.0),
            },
            fov,
        }));
        foveation
    }

    // Gaze turned right by `degrees`.
    fn sample(degrees: f32) -> EyeSample {
        EyeSample {
            gaze: Some(Quat::from_rotation_y(-degrees.to_radians())),
            openness: Some(1.0),
            fixation_distance: None,
        }
    }

    fn feed(foveation: &mut EyeTrackedFoveation, frame: u32, sample: EyeSample) -> [[f32; 2]; 2] {
        let timestamp = FRAME * frame;
        foveation.update(timestamp, sample, Quat::IDENTITY, Instant::now());
        foveation.centers(timestamp).unwrap()
    }

    #[test]
    fn saccade_lands_without_filter_lag() {
        let mut moved = foveation();
        feed(&mut moved, 1, sample(0.0));
        let landed = feed(&mut moved, 2, sample(10.0));

        let direct = feed(&mut foveation(), 2, sample(10.0));
        assert_eq!(landed, direct);
    }

    #[test]
    fn small_movements_are_smoothed() {
        let mut foveation = foveation();
        let start = feed(&mut foveation, 1, sample(0.0));
        let smoothed = feed(&mut foveation, 2, sample(2.0));
        let full = feed(&mut self::foveation(), 2, sample(2.0));
        assert!(start[0][0] < smoothed[0][0] && smoothed[0][0] < full[0][0]);
    }

    #[test]
    fn blink_holds_the_last_gaze() {
        let mut foveation = foveation();
        let open = feed(&mut foveation, 1, sample(0.0));
        let closed = feed(
            &mut foveation,
            2,
            EyeSample {
                openness: Some(0.1),
                ..sample(15.0)
            },
        );
        assert_eq!(closed, open);

        let reopened = feed(&mut foveation, 3, sample(15.0));
        assert_eq!(reopened, feed(&mut self::foveation(), 3, sample(15.0)));
    }

    #[test]
    fn turning_head_counter_rotates_the_gaze() {
        // The head is predicted to turn left by 5 degrees while the eyes hold on the world.
        let predicted = Quat::from_rotation_y(5.0_f32.to_radians());
        let mut foveation = foveation();
        foveation.update(FRAME, sample(0.0), predicted.inverse(), Instant::now());
        let corrected = foveation.centers(FRAME).unwrap();

        let direct = feed(&mut self::foveation(), 1, sample(5.0));
        for (corrected, direct) in corrected.iter().flatten().zip(direct.iter().flatten()) {
            assert!((corrected - direct).abs() < 0.01, "{corrected} vs {direct}");
        }
        assert!(corrected[0][0] > 0.05);
    }

    #[test]
    fn near_fixation_converges_each_eye() {
        let far = feed(&mut foveation(), 1, sample(0.0));
        let near = feed(
            &mut foveation(),
            1,
            EyeSample {
                fixation_distance: Some(0.3),
                ..sample(0.0)
            },
        );
        // The left eye turns right and the right eye turns left. The right eye's X is mirrored
        // in the packed frame, so both move toward +X.
        assert!(near[0][0] > far[0][0]);
        assert!(near[1][0] > far[1][0]);
        assert_eq!(near[0][1], far[0][1]);
    }

    #[test]
    fn lost_gaze_eases_back_to_the_configured_centers() {
        let mut foveation = foveation();
        let looking = feed(&mut foveation, 1, sample(15.0));
        let missing = EyeSample {
            gaze: None,
            ..sample(0.0)
        };
        // Held for the hold time: frame 91 is 999.99 ms after frame 1.
        assert_eq!(feed(&mut foveation, 91, missing), looking);

        // Then about halfway back to the configured centers (0 here), not snapped there.
        let partway = feed(&mut foveation, 91 + 23, missing);
        assert!(
            0.0 < partway[0][0] && partway[0][0] < looking[0][0],
            "{partway:?} vs {looking:?}"
        );

        // Back after the return time, when the encoder uses the configured centers itself.
        let back = FRAME * (91 + 60);
        foveation.update(back, missing, Quat::IDENTITY, Instant::now());
        assert_eq!(foveation.centers(back), None);
    }

    #[test]
    fn skipped_stamp_keeps_the_latest_centers() {
        let mut foveation = foveation();
        let looking = feed(&mut foveation, 1, sample(15.0));
        feed(&mut foveation, 3, sample(15.0));
        // A reordered packet is not filtered, but a frame rendered for it keeps the gaze.
        foveation.update(FRAME * 2, sample(0.0), Quat::IDENTITY, Instant::now());
        assert_eq!(foveation.centers(FRAME * 2), Some(looking));
        // Far past the last update there is nothing to reuse.
        assert_eq!(foveation.centers(FRAME * 30), None);
    }
}
