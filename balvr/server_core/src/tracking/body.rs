use balvr_common::{
    BODY_CHEST_ID, BODY_HIPS_ID, BODY_LEFT_ELBOW_ID, BODY_LEFT_FOOT_ID, BODY_LEFT_KNEE_ID,
    BODY_RIGHT_ELBOW_ID, BODY_RIGHT_FOOT_ID, BODY_RIGHT_KNEE_ID, BodySkeleton,
    DETACHED_CONTROLLER_LEFT_ID, DETACHED_CONTROLLER_RIGHT_ID, DeviceMotion, GENERIC_TRACKER_1_ID,
    GENERIC_TRACKER_2_ID, GENERIC_TRACKER_3_ID, HEAD_ID, anyhow::Result, glam::Vec3,
};
use balvr_session::BodyTrackingSinkConfig;
use rosc::{OscMessage, OscPacket, OscType};
use std::{collections::HashMap, net::UdpSocket, sync::LazyLock};

const CHEST_FB: usize = 5;
const HIPS_FB: usize = 1;
const LEFT_ARM_LOWER_FB: usize = 11;
const RIGHT_ARM_LOWER_FB: usize = 16;
const LEFT_LOWER_LEG_META: usize = 1;
const LEFT_FOOT_BALL_META: usize = 6;
const RIGHT_LOWER_LEG_META: usize = 8;
const RIGHT_FOOT_BALL_META: usize = 13;
const PELVIS_BD: usize = 0;
const LEFT_KNEE_BD: usize = 4;
const RIGHT_KNEE_BD: usize = 5;
const SPINE3_BD: usize = 9;
const LEFT_FOOT_BD: usize = 10;
const RIGHT_FOOT_BD: usize = 11;
const LEFT_ELBOW_BD: usize = 18;
const RIGHT_ELBOW_BD: usize = 19;

static BODY_TRACKER_OSC_PATH_MAP: LazyLock<HashMap<u64, &'static str>> = LazyLock::new(|| {
    HashMap::from([
        (*HEAD_ID, "/tracking/trackers/head/position"),
        (*BODY_CHEST_ID, "/tracking/trackers/1/position"),
        (*BODY_HIPS_ID, "/tracking/trackers/2/position"),
        (*BODY_LEFT_ELBOW_ID, "/tracking/trackers/3/position"),
        (*BODY_RIGHT_ELBOW_ID, "/tracking/trackers/4/position"),
        (*BODY_LEFT_KNEE_ID, "/tracking/trackers/5/position"),
        (*BODY_LEFT_FOOT_ID, "/tracking/trackers/6/position"),
        (*BODY_RIGHT_KNEE_ID, "/tracking/trackers/7/position"),
        (*BODY_RIGHT_FOOT_ID, "/tracking/trackers/8/position"),
    ])
});

pub struct BodyTrackingSink {
    config: BodyTrackingSinkConfig,
    socket: Option<UdpSocket>,
}

impl BodyTrackingSink {
    pub fn new(config: BodyTrackingSinkConfig, local_osc_port: u16) -> Result<Self> {
        match config {
            BodyTrackingSinkConfig::VrchatBodyOsc { port } => {
                // FaceTrackingSink may already hold `local_osc_port`; fall back to an ephemeral
                // local port so both OSC sinks can run together without EADDRINUSE.
                let socket = UdpSocket::bind(format!("127.0.0.1:{local_osc_port}"))
                    .or_else(|_| UdpSocket::bind("127.0.0.1:0"))?;
                socket.connect(format!("127.0.0.1:{port}"))?;

                Ok(Self {
                    config,
                    socket: Some(socket),
                })
            }
            BodyTrackingSinkConfig::FakeViveTracker => Ok(Self {
                config,
                socket: None,
            }),
        }
    }

    fn send_osc_message(&self, path: &str, args: Vec<OscType>) {
        if let Some(socket) = &self.socket {
            socket
                .send(
                    &rosc::encoder::encode(&OscPacket::Message(OscMessage {
                        addr: path.into(),
                        args,
                    }))
                    .unwrap(),
                )
                .ok();
        }
    }

    pub fn needs_motions(&self) -> bool {
        !matches!(self.config, BodyTrackingSinkConfig::FakeViveTracker)
    }

    pub fn send_tracking(&self, device_motions: &[(u64, DeviceMotion)]) {
        match self.config {
            BodyTrackingSinkConfig::VrchatBodyOsc { .. } => {
                for (id, motion) in device_motions {
                    if let Some(&path) = BODY_TRACKER_OSC_PATH_MAP.get(id) {
                        // Only do position because rotation isn't quite right
                        let position = motion.pose.position;
                        self.send_osc_message(
                            path,
                            vec![
                                OscType::Float(position.x),
                                OscType::Float(position.y),
                                OscType::Float(-position.z),
                            ],
                        );
                    }
                }
            }
            BodyTrackingSinkConfig::FakeViveTracker => {}
        }
    }
}

pub fn append_default_body_trackers_from_detached_controllers(
    device_motions: &mut Vec<(u64, DeviceMotion)>,
) {
    let orig_len = device_motions.len();
    for i in 0..orig_len {
        let (id, motion) = device_motions[i];
        if id == *DETACHED_CONTROLLER_LEFT_ID {
            device_motions.push((*BODY_LEFT_ELBOW_ID, motion));
        } else if id == *DETACHED_CONTROLLER_RIGHT_ID {
            device_motions.push((*BODY_RIGHT_ELBOW_ID, motion));
        }
    }
}

/// Body part a BD motion tracker in object tracking stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyTrackerRole {
    Hips,
    LeftFoot,
    RightFoot,
}

/// Default body part of each BD motion tracker.
// TODO: make this customizable
static BD_MOTION_TRACKER_ROLES: LazyLock<[(u64, BodyTrackerRole); 3]> = LazyLock::new(|| {
    [
        (*GENERIC_TRACKER_1_ID, BodyTrackerRole::Hips),
        (*GENERIC_TRACKER_2_ID, BodyTrackerRole::LeftFoot),
        (*GENERIC_TRACKER_3_ID, BodyTrackerRole::RightFoot),
    ]
});

/// Body part the BD motion tracker with this device ID stands for.
pub fn bd_motion_tracker_role(device_id: u64) -> Option<BodyTrackerRole> {
    BD_MOTION_TRACKER_ROLES
        .iter()
        .find(|(id, _)| *id == device_id)
        .map(|(_, role)| *role)
}

fn body_tracker_id(role: BodyTrackerRole) -> u64 {
    match role {
        BodyTrackerRole::Hips => *BODY_HIPS_ID,
        BodyTrackerRole::LeftFoot => *BODY_LEFT_FOOT_ID,
        BodyTrackerRole::RightFoot => *BODY_RIGHT_FOOT_ID,
    }
}

pub fn append_default_body_trackers_from_motion_trackers_bd(
    device_motions: &mut Vec<(u64, DeviceMotion)>,
) {
    let orig_len = device_motions.len();
    for i in 0..orig_len {
        let (id, motion) = device_motions[i];
        if let Some(role) = bd_motion_tracker_role(id) {
            device_motions.push((body_tracker_id(role), motion));
        }
    }
}

#[cfg(test)]
pub fn get_default_body_trackers_from_motion_trackers_bd(
    device_motions: &[(u64, DeviceMotion)],
) -> Vec<(u64, DeviceMotion)> {
    device_motions
        .iter()
        .filter_map(|(id, motion)| Some((body_tracker_id(bd_motion_tracker_role(*id)?), *motion)))
        .collect()
}

// Obtain predefined joints as trackers
// TODO: make this customizable
pub fn append_default_trackers(skeleton: &BodySkeleton, out: &mut Vec<(u64, DeviceMotion)>) {
    let mut push_pose = |id: u64, pose: Option<balvr_common::Pose>| {
        if let Some(pose) = pose {
            out.push((
                id,
                DeviceMotion {
                    pose,
                    linear_velocity: Vec3::ZERO,
                    angular_velocity: Vec3::ZERO,
                },
            ));
        }
    };

    match skeleton {
        BodySkeleton::Fb(skeleton) => {
            push_pose(*BODY_CHEST_ID, skeleton.upper_body[CHEST_FB]);
            push_pose(*BODY_HIPS_ID, skeleton.upper_body[HIPS_FB]);
            push_pose(*BODY_LEFT_ELBOW_ID, skeleton.upper_body[LEFT_ARM_LOWER_FB]);
            push_pose(
                *BODY_RIGHT_ELBOW_ID,
                skeleton.upper_body[RIGHT_ARM_LOWER_FB],
            );

            if let Some(lower_body) = skeleton.lower_body {
                push_pose(*BODY_LEFT_KNEE_ID, lower_body[LEFT_LOWER_LEG_META]);
                push_pose(*BODY_LEFT_FOOT_ID, lower_body[LEFT_FOOT_BALL_META]);
                push_pose(*BODY_RIGHT_KNEE_ID, lower_body[RIGHT_LOWER_LEG_META]);
                push_pose(*BODY_RIGHT_FOOT_ID, lower_body[RIGHT_FOOT_BALL_META]);
            }
        }
        BodySkeleton::Bd(skeleton) => {
            push_pose(*BODY_HIPS_ID, skeleton.0[PELVIS_BD]);
            push_pose(*BODY_CHEST_ID, skeleton.0[SPINE3_BD]);
            push_pose(*BODY_LEFT_ELBOW_ID, skeleton.0[LEFT_ELBOW_BD]);
            push_pose(*BODY_RIGHT_ELBOW_ID, skeleton.0[RIGHT_ELBOW_BD]);
            push_pose(*BODY_LEFT_KNEE_ID, skeleton.0[LEFT_KNEE_BD]);
            push_pose(*BODY_LEFT_FOOT_ID, skeleton.0[LEFT_FOOT_BD]);
            push_pose(*BODY_RIGHT_KNEE_ID, skeleton.0[RIGHT_KNEE_BD]);
            push_pose(*BODY_RIGHT_FOOT_ID, skeleton.0[RIGHT_FOOT_BD]);
        }
    }
}
