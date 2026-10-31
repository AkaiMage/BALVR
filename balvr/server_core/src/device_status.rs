//! Live headset state for the dashboard: connected peripherals ([`DeviceStatus`]) and the
//! parameters of the running stream ([`StreamInfo`]).

use crate::tracking;
use balvr_common::{HAND_LEFT_ID, HAND_RIGHT_ID};
use balvr_events::{
    BatteryState, BodyTrackerRole, DeviceStatus, EventType, FaceTrackingSource, HandInput,
    StreamInfo,
};
use balvr_packets::{FaceExpressions, TrackingData};
use std::time::{Duration, Instant};

/// How long a change in tracked peripherals must hold before it is published. Tracking drops out
/// for single frames all the time (a hand leaving the cameras' view, a controller waking up);
/// this keeps the dashboard from flickering and bounds tracking-driven events to 2 per second.
const PRESENCE_DEBOUNCE: Duration = Duration::from_millis(500);

/// Every motion tracker role, in `BodyTrackerRole` order.
const BODY_TRACKER_ROLES: [BodyTrackerRole; 3] = [
    BodyTrackerRole::Hips,
    BodyTrackerRole::LeftFoot,
    BodyTrackerRole::RightFoot,
];

/// The tracking-derived part of [`DeviceStatus`]. Copyable so the per-packet path never allocates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackedPresence {
    pub left_hand: HandInput,
    pub right_hand: HandInput,
    /// Indexed by `BodyTrackerRole as usize`.
    pub motion_trackers: [bool; 3],
    pub body_tracking: bool,
    pub eye_tracking: bool,
    pub face_tracking: Option<FaceTrackingSource>,
}

impl TrackedPresence {
    /// Reads what the headset tracks from one raw tracking packet, before the server adds
    /// body trackers derived from other devices or replaces the eye gaze with OSC input.
    pub fn from_tracking(tracking: &TrackingData) -> Self {
        let mut left_controller = false;
        let mut right_controller = false;
        let mut motion_trackers = [false; 3];
        for (id, _) in &tracking.device_motions {
            if *id == *HAND_LEFT_ID {
                left_controller = true;
            } else if *id == *HAND_RIGHT_ID {
                right_controller = true;
            } else if let Some(role) = tracking::bd_motion_tracker_role(*id) {
                motion_trackers[role as usize] = true;
            }
        }

        let face = &tracking.face;

        Self {
            left_hand: hand_input(left_controller, tracking.hand_skeletons[0].is_some()),
            right_hand: hand_input(right_controller, tracking.hand_skeletons[1].is_some()),
            motion_trackers,
            body_tracking: tracking.body.is_some(),
            eye_tracking: face.eyes_combined.is_some()
                || face.eyes_social.iter().any(Option::is_some),
            face_tracking: face.face_expressions.as_ref().and_then(
                |expressions| match expressions {
                    FaceExpressions::Fb(_) => Some(FaceTrackingSource::Fb),
                    FaceExpressions::Bd(_) => Some(FaceTrackingSource::Bd),
                    FaceExpressions::Htc { eye, lip } => {
                        (eye.is_some() || lip.is_some()).then_some(FaceTrackingSource::Htc)
                    }
                    FaceExpressions::Pico(_) => Some(FaceTrackingSource::Pico),
                },
            ),
        }
    }

    fn motion_tracker_roles(&self) -> Vec<BodyTrackerRole> {
        BODY_TRACKER_ROLES
            .into_iter()
            .filter(|role| self.motion_trackers[*role as usize])
            .collect()
    }
}

/// The client sends the hand-slot controller pose (`HAND_*_ID`) only while a controller is held:
/// without multimodal input it is omitted whenever the hand skeleton is tracked, and with
/// multimodal input the grip action is inactive for free hands. A skeleton next to a controller
/// pose therefore means a hand holding the controller.
fn hand_input(controller: bool, skeleton: bool) -> HandInput {
    if controller {
        HandInput::Controller
    } else if skeleton {
        HandInput::HandTracking
    } else {
        HandInput::None
    }
}

/// Publishes a [`TrackedPresence`] only once it has held for [`PRESENCE_DEBOUNCE`].
pub struct PresenceDebouncer {
    published: TrackedPresence,
    candidate: Option<(TrackedPresence, Instant)>,
}

impl PresenceDebouncer {
    pub fn new() -> Self {
        Self {
            published: TrackedPresence::default(),
            candidate: None,
        }
    }

    /// Returns the presence to publish, if it changed and held long enough.
    pub fn update(&mut self, presence: TrackedPresence, now: Instant) -> Option<TrackedPresence> {
        if presence == self.published {
            self.candidate = None;
            return None;
        }

        match self.candidate {
            Some((candidate, since)) if candidate == presence => {
                if now.saturating_duration_since(since) >= PRESENCE_DEBOUNCE {
                    self.published = presence;
                    self.candidate = None;

                    Some(presence)
                } else {
                    None
                }
            }
            _ => {
                self.candidate = Some((presence, now));

                None
            }
        }
    }
}

/// Last state sent to the dashboard. Every change is sent as an event; a dashboard that connects
/// later gets the current state from [`Self::snapshot`].
#[derive(Default)]
pub struct DashboardStatus {
    device_status: DeviceStatus,
    stream_info: Option<StreamInfo>,
}

impl DashboardStatus {
    pub fn report_battery(&mut self, device_id: u64, battery: BatteryState) {
        let changed = {
            let slot = if device_id == *balvr_common::HEAD_ID {
                &mut self.device_status.hmd_battery
            } else if device_id == *balvr_common::HAND_LEFT_ID {
                &mut self.device_status.left_battery
            } else if device_id == *balvr_common::HAND_RIGHT_ID {
                &mut self.device_status.right_battery
            } else {
                return;
            };
            if *slot == Some(battery) {
                false
            } else {
                *slot = Some(battery);
                true
            }
        };
        if changed {
            self.send_device_status();
        }
    }

    pub fn report_tracked_presence(&mut self, presence: TrackedPresence) {
        let status = &mut self.device_status;
        let motion_trackers_changed = BODY_TRACKER_ROLES.into_iter().any(|role| {
            status.motion_trackers.contains(&role) != presence.motion_trackers[role as usize]
        });

        if status.left_hand == presence.left_hand
            && status.right_hand == presence.right_hand
            && !motion_trackers_changed
            && status.body_tracking == presence.body_tracking
            && status.eye_tracking == presence.eye_tracking
            && status.face_tracking == presence.face_tracking
        {
            return;
        }

        status.left_hand = presence.left_hand;
        status.right_hand = presence.right_hand;
        if motion_trackers_changed {
            status.motion_trackers = presence.motion_tracker_roles();
        }
        status.body_tracking = presence.body_tracking;
        status.eye_tracking = presence.eye_tracking;
        status.face_tracking = presence.face_tracking;

        self.send_device_status();
    }

    pub fn report_stream_started(&mut self, info: StreamInfo) {
        balvr_events::send_event(EventType::StreamInfo(info.clone()));
        self.stream_info = Some(info);
    }

    /// The running stream moved to a new refresh rate.
    pub fn report_refresh_rate(&mut self, fps: f32) {
        if let Some(info) = &mut self.stream_info
            && info.fps != fps
        {
            info.fps = fps;
            balvr_events::send_event(EventType::StreamInfo(info.clone()));
        }
    }

    /// The headset disconnected: nothing is connected anymore and no stream is running.
    pub fn report_disconnected(&mut self) {
        self.stream_info = None;
        self.device_status = DeviceStatus::default();
        self.send_device_status();
    }

    /// Events that bring a newly connected dashboard up to date.
    pub fn snapshot(&self) -> Vec<EventType> {
        let mut events = vec![EventType::DeviceStatus(self.device_status.clone())];
        if let Some(info) = &self.stream_info {
            events.push(EventType::StreamInfo(info.clone()));
        }

        events
    }

    fn send_device_status(&self) {
        balvr_events::send_event(EventType::DeviceStatus(self.device_status.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::{
        BodySkeleton, BodySkeletonBd, DETACHED_CONTROLLER_LEFT_ID, DeviceMotion,
        GENERIC_TRACKER_1_ID, GENERIC_TRACKER_3_ID, HEAD_ID, Pose, glam::Quat,
    };
    use balvr_packets::FaceData;

    fn packet(device_ids: &[u64], hand_skeletons: [bool; 2]) -> TrackingData {
        TrackingData {
            poll_timestamp: Duration::ZERO,
            device_motions: device_ids
                .iter()
                .map(|id| (*id, DeviceMotion::default()))
                .collect(),
            hand_skeletons: hand_skeletons.map(|tracked| tracked.then(|| [Pose::default(); 26])),
            face: FaceData::default(),
            body: None,
        }
    }

    #[test]
    fn held_controller_wins_over_hand_skeleton() {
        // Multimodal input: a hand holding a controller reports both.
        let presence = TrackedPresence::from_tracking(&packet(
            &[*HEAD_ID, *HAND_LEFT_ID, *HAND_RIGHT_ID],
            [true, false],
        ));

        assert_eq!(presence.left_hand, HandInput::Controller);
        assert_eq!(presence.right_hand, HandInput::Controller);
    }

    #[test]
    fn hand_skeleton_without_controller_is_hand_tracking() {
        // A detached (put down) controller does not occupy the hand slot.
        let presence = TrackedPresence::from_tracking(&packet(
            &[*HEAD_ID, *DETACHED_CONTROLLER_LEFT_ID],
            [true, false],
        ));

        assert_eq!(presence.left_hand, HandInput::HandTracking);
        assert_eq!(presence.right_hand, HandInput::None);
    }

    #[test]
    fn motion_trackers_map_to_body_roles() {
        let presence = TrackedPresence::from_tracking(&packet(
            &[*HEAD_ID, *GENERIC_TRACKER_3_ID, *GENERIC_TRACKER_1_ID],
            [false, false],
        ));

        assert_eq!(
            presence.motion_tracker_roles(),
            [BodyTrackerRole::Hips, BodyTrackerRole::RightFoot]
        );

        let derived = tracking::get_default_body_trackers_from_motion_trackers_bd(&[
            (*GENERIC_TRACKER_1_ID, DeviceMotion::default()),
            (*GENERIC_TRACKER_3_ID, DeviceMotion::default()),
        ]);
        assert_eq!(
            derived.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [
                *balvr_common::BODY_HIPS_ID,
                *balvr_common::BODY_RIGHT_FOOT_ID
            ]
        );
    }

    #[test]
    fn face_body_and_eyes() {
        let mut data = packet(&[*HEAD_ID], [false, false]);
        assert_eq!(
            TrackedPresence::from_tracking(&data),
            TrackedPresence::default()
        );

        data.face.face_expressions = Some(FaceExpressions::Pico(vec![0.0; 52]));
        data.face.eyes_social = [None, Some(Quat::IDENTITY)];
        data.body = Some(BodySkeleton::Bd(Box::new(BodySkeletonBd([None; 24]))));
        let presence = TrackedPresence::from_tracking(&data);
        assert_eq!(presence.face_tracking, Some(FaceTrackingSource::Pico));
        assert!(presence.eye_tracking);
        assert!(presence.body_tracking);

        data.face.face_expressions = Some(FaceExpressions::Htc {
            eye: None,
            lip: None,
        });
        assert_eq!(TrackedPresence::from_tracking(&data).face_tracking, None);

        data.face.face_expressions = Some(FaceExpressions::Fb(vec![0.0; 70]));
        assert_eq!(
            TrackedPresence::from_tracking(&data).face_tracking,
            Some(FaceTrackingSource::Fb)
        );
    }

    #[test]
    fn presence_changes_publish_once_stable() {
        let start = Instant::now();
        let mut debouncer = PresenceDebouncer::new();
        let hands = TrackedPresence {
            left_hand: HandInput::HandTracking,
            ..Default::default()
        };

        assert_eq!(debouncer.update(hands, start), None);
        // A one-frame dropout restarts the wait.
        assert_eq!(
            debouncer.update(
                TrackedPresence::default(),
                start + Duration::from_millis(300)
            ),
            None
        );
        assert_eq!(
            debouncer.update(hands, start + Duration::from_millis(400)),
            None
        );
        assert_eq!(
            debouncer.update(hands, start + Duration::from_millis(800)),
            None
        );
        assert_eq!(
            debouncer.update(hands, start + Duration::from_millis(900)),
            Some(hands)
        );
        assert_eq!(
            debouncer.update(hands, start + Duration::from_secs(2)),
            None
        );
    }
}
