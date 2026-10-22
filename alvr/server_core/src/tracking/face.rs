use alvr_common::{anyhow::Result, glam::EulerRot};
use alvr_packets::{FaceData, FaceExpressions};
use alvr_session::FaceTrackingSocialPresenceSinkConfig;
use rosc::{OscMessage, OscPacket, OscType};
use std::{f32::consts::PI, net::UdpSocket};

const RAD_TO_DEG: f32 = 180.0 / PI;

const VRCFT_PORT: u16 = 0xA1F7;

// https://creators.vrchat.com/avatars/face-tracking/osc
const VRCHAT_FACE_OSC_PATH: &str = "/tracking/face/v1";
const VRCHAT_FACE_KEY_COUNT: usize = 102;

// XR_BD_facial_simulation weight indices (XrFaceExpressionBD)
const BD_FACE_EXPRESSION_COUNT: usize = 52;
mod bd {
    pub const BROW_DROP_L: usize = 0;
    pub const BROW_DROP_R: usize = 1;
    pub const BROW_INNER_UPWARDS: usize = 2;
    pub const BROW_OUTER_UPWARDS_L: usize = 3;
    pub const BROW_OUTER_UPWARDS_R: usize = 4;
    pub const EYE_BLINK_L: usize = 5;
    pub const EYE_LOOK_DROP_L: usize = 6;
    pub const EYE_LOOK_IN_L: usize = 7;
    pub const EYE_LOOK_OUT_L: usize = 8;
    pub const EYE_LOOK_UPWARDS_L: usize = 9;
    pub const EYE_LOOK_SQUINT_L: usize = 10;
    pub const EYE_LOOK_WIDE_L: usize = 11;
    pub const EYE_BLINK_R: usize = 12;
    pub const EYE_LOOK_DROP_R: usize = 13;
    pub const EYE_LOOK_IN_R: usize = 14;
    pub const EYE_LOOK_OUT_R: usize = 15;
    pub const EYE_LOOK_UPWARDS_R: usize = 16;
    pub const EYE_LOOK_SQUINT_R: usize = 17;
    pub const EYE_LOOK_WIDE_R: usize = 18;
    pub const NOSE_SNEER_L: usize = 19;
    pub const NOSE_SNEER_R: usize = 20;
    pub const CHEEK_PUFF: usize = 21;
    pub const CHEEK_SQUINT_L: usize = 22;
    pub const CHEEK_SQUINT_R: usize = 23;
    pub const MOUTH_CLOSE: usize = 24;
    pub const MOUTH_FUNNEL: usize = 25;
    pub const MOUTH_PUCKER: usize = 26;
    pub const MOUTH_L: usize = 27;
    pub const MOUTH_R: usize = 28;
    pub const MOUTH_SMILE_L: usize = 29;
    pub const MOUTH_SMILE_R: usize = 30;
    pub const MOUTH_FROWN_L: usize = 31;
    pub const MOUTH_FROWN_R: usize = 32;
    pub const MOUTH_DIMPLE_L: usize = 33;
    pub const MOUTH_DIMPLE_R: usize = 34;
    pub const MOUTH_STRETCH_L: usize = 35;
    pub const MOUTH_STRETCH_R: usize = 36;
    pub const MOUTH_ROLL_LOWER: usize = 37;
    pub const MOUTH_ROLL_UPPER: usize = 38;
    pub const MOUTH_SHRUG_LOWER: usize = 39;
    pub const MOUTH_SHRUG_UPPER: usize = 40;
    pub const MOUTH_PRESS_L: usize = 41;
    pub const MOUTH_PRESS_R: usize = 42;
    pub const MOUTH_LOWER_DROP_L: usize = 43;
    pub const MOUTH_LOWER_DROP_R: usize = 44;
    pub const MOUTH_UPPER_UPWARDS_L: usize = 45;
    pub const MOUTH_UPPER_UPWARDS_R: usize = 46;
    pub const JAW_FORWARD: usize = 47;
    pub const JAW_L: usize = 48;
    pub const JAW_R: usize = 49;
    pub const JAW_OPEN: usize = 50;
    pub const TONGUE_OUT: usize = 51;
}

// Maps BD (ARKit-like) weights to VRChat's Unified Expressions key order. Keys the BD runtime
// does not provide stay at 0, as required by the OSC payload format.
fn bd_to_unified_expressions(w: &[f32; BD_FACE_EXPRESSION_COUNT]) -> [f32; VRCHAT_FACE_KEY_COUNT] {
    use bd::*;

    let eye_closed = |blink: usize, squint: usize| w[blink] + w[blink] * w[squint];
    let upper_lip_up_r = (w[MOUTH_UPPER_UPWARDS_R] - w[NOSE_SNEER_R]).max(0.0);
    let upper_lip_up_l = (w[MOUTH_UPPER_UPWARDS_L] - w[NOSE_SNEER_L]).max(0.0);

    let mut ue = [0.0; VRCHAT_FACE_KEY_COUNT];
    ue[0] = w[EYE_LOOK_OUT_R]; // EyeLookOutRight
    ue[1] = w[EYE_LOOK_IN_R]; // EyeLookInRight
    ue[2] = w[EYE_LOOK_UPWARDS_R]; // EyeLookUpRight
    ue[3] = w[EYE_LOOK_DROP_R]; // EyeLookDownRight
    ue[4] = w[EYE_LOOK_OUT_L]; // EyeLookOutLeft
    ue[5] = w[EYE_LOOK_IN_L]; // EyeLookInLeft
    ue[6] = w[EYE_LOOK_UPWARDS_L]; // EyeLookUpLeft
    ue[7] = w[EYE_LOOK_DROP_L]; // EyeLookDownLeft
    ue[8] = eye_closed(EYE_BLINK_R, EYE_LOOK_SQUINT_R); // EyeClosedRight
    ue[9] = eye_closed(EYE_BLINK_L, EYE_LOOK_SQUINT_L); // EyeClosedLeft
    ue[14] = w[EYE_LOOK_SQUINT_R]; // EyeSquintRight
    ue[15] = w[EYE_LOOK_SQUINT_L]; // EyeSquintLeft
    ue[16] = w[EYE_LOOK_WIDE_R]; // EyeWideRight
    ue[17] = w[EYE_LOOK_WIDE_L]; // EyeWideLeft
    ue[18] = w[BROW_DROP_R]; // BrowPinchRight
    ue[19] = w[BROW_DROP_L]; // BrowPinchLeft
    ue[20] = w[BROW_DROP_R]; // BrowLowererRight
    ue[21] = w[BROW_DROP_L]; // BrowLowererLeft
    ue[22] = w[BROW_INNER_UPWARDS]; // BrowInnerUpRight
    ue[23] = w[BROW_INNER_UPWARDS]; // BrowInnerUpLeft
    ue[24] = w[BROW_OUTER_UPWARDS_R]; // BrowOuterUpRight
    ue[25] = w[BROW_OUTER_UPWARDS_L]; // BrowOuterUpLeft
    ue[30] = w[CHEEK_SQUINT_R]; // CheekSquintRight
    ue[31] = w[CHEEK_SQUINT_L]; // CheekSquintLeft
    ue[32] = w[CHEEK_PUFF]; // CheekPuffRight
    ue[33] = w[CHEEK_PUFF]; // CheekPuffLeft
    ue[36] = w[JAW_OPEN]; // JawOpen
    ue[37] = w[JAW_R]; // JawRight
    ue[38] = w[JAW_L]; // JawLeft
    ue[39] = w[JAW_FORWARD]; // JawForward
    ue[43] = w[MOUTH_CLOSE]; // MouthClosed
    ue[44] = w[MOUTH_ROLL_UPPER]; // LipSuckUpperRight
    ue[45] = w[MOUTH_ROLL_UPPER]; // LipSuckUpperLeft
    ue[46] = w[MOUTH_ROLL_LOWER]; // LipSuckLowerRight
    ue[47] = w[MOUTH_ROLL_LOWER]; // LipSuckLowerLeft
    ue[50] = w[MOUTH_FUNNEL]; // LipFunnelUpperRight
    ue[51] = w[MOUTH_FUNNEL]; // LipFunnelUpperLeft
    ue[52] = w[MOUTH_FUNNEL]; // LipFunnelLowerRight
    ue[53] = w[MOUTH_FUNNEL]; // LipFunnelLowerLeft
    ue[54] = w[MOUTH_PUCKER]; // LipPuckerUpperRight
    ue[55] = w[MOUTH_PUCKER]; // LipPuckerUpperLeft
    ue[56] = w[MOUTH_PUCKER]; // LipPuckerLowerRight
    ue[57] = w[MOUTH_PUCKER]; // LipPuckerLowerLeft
    ue[58] = upper_lip_up_r; // MouthUpperUpRight
    ue[59] = upper_lip_up_l; // MouthUpperUpLeft
    ue[60] = upper_lip_up_r; // MouthUpperDeepenRight
    ue[61] = upper_lip_up_l; // MouthUpperDeepenLeft
    ue[62] = w[NOSE_SNEER_R]; // NoseSneerRight
    ue[63] = w[NOSE_SNEER_L]; // NoseSneerLeft
    ue[64] = w[MOUTH_LOWER_DROP_R]; // MouthLowerDownRight
    ue[65] = w[MOUTH_LOWER_DROP_L]; // MouthLowerDownLeft
    ue[66] = w[MOUTH_R]; // MouthUpperRight
    ue[67] = w[MOUTH_L]; // MouthUpperLeft
    ue[68] = w[MOUTH_R]; // MouthLowerRight
    ue[69] = w[MOUTH_L]; // MouthLowerLeft
    ue[70] = w[MOUTH_SMILE_R]; // MouthCornerPullRight
    ue[71] = w[MOUTH_SMILE_L]; // MouthCornerPullLeft
    ue[72] = w[MOUTH_SMILE_R]; // MouthCornerSlantRight
    ue[73] = w[MOUTH_SMILE_L]; // MouthCornerSlantLeft
    ue[74] = w[MOUTH_FROWN_R]; // MouthFrownRight
    ue[75] = w[MOUTH_FROWN_L]; // MouthFrownLeft
    ue[76] = w[MOUTH_STRETCH_R]; // MouthStretchRight
    ue[77] = w[MOUTH_STRETCH_L]; // MouthStretchLeft
    ue[78] = w[MOUTH_DIMPLE_R]; // MouthDimpleRight
    ue[79] = w[MOUTH_DIMPLE_L]; // MouthDimpleLeft
    ue[80] = w[MOUTH_SHRUG_UPPER]; // MouthRaiserUpper
    ue[81] = w[MOUTH_SHRUG_LOWER]; // MouthRaiserLower
    ue[82] = w[MOUTH_PRESS_R]; // MouthPressRight
    ue[83] = w[MOUTH_PRESS_L]; // MouthPressLeft
    ue[86] = w[TONGUE_OUT]; // TongueOut

    ue
}

// VRChat decodes each byte as byte / 255.
fn encode_vrchat_face_payload(keys: &[f32; VRCHAT_FACE_KEY_COUNT]) -> Vec<u8> {
    keys.iter()
        .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect()
}

pub struct FaceTrackingSink {
    config: FaceTrackingSocialPresenceSinkConfig,
    socket: UdpSocket,
    packet_buffer: Vec<u8>,
}

impl FaceTrackingSink {
    pub fn new(config: FaceTrackingSocialPresenceSinkConfig, local_osc_port: u16) -> Result<Self> {
        let port = match config {
            FaceTrackingSocialPresenceSinkConfig::VrchatOsc { port } => port,
            FaceTrackingSocialPresenceSinkConfig::VrcFaceTracking => VRCFT_PORT,
        };

        let socket = UdpSocket::bind(format!("127.0.0.1:{local_osc_port}"))?;
        socket.connect(format!("127.0.0.1:{port}"))?;

        Ok(Self {
            config,
            socket,
            packet_buffer: vec![],
        })
    }

    fn send_osc_message(&self, path: &str, args: Vec<OscType>) {
        self.socket
            .send(
                &rosc::encoder::encode(&OscPacket::Message(OscMessage {
                    addr: path.into(),
                    args,
                }))
                .unwrap(),
            )
            .ok();
    }

    fn append_packet_vrcft(&mut self, prefix: [u8; 8], data: &[f32]) {
        self.packet_buffer.extend(prefix);

        for val in data {
            self.packet_buffer.extend(val.to_le_bytes());
        }
    }

    pub fn send_tracking(&mut self, face_data: &FaceData) {
        match self.config {
            FaceTrackingSocialPresenceSinkConfig::VrchatOsc { .. } => {
                if let [Some(left), Some(right)] = face_data.eyes_social {
                    let (left_pitch, left_yaw, _) = left.to_euler(EulerRot::XYZ);
                    let (right_pitch, right_yaw, _) = right.to_euler(EulerRot::XYZ);

                    self.send_osc_message(
                        "/tracking/eye/LeftRightPitchYaw",
                        vec![
                            OscType::Float(-left_pitch * RAD_TO_DEG),
                            OscType::Float(-left_yaw * RAD_TO_DEG),
                            OscType::Float(-right_pitch * RAD_TO_DEG),
                            OscType::Float(-right_yaw * RAD_TO_DEG),
                        ],
                    );
                } else if let Some(quat) = face_data.eyes_combined {
                    let (pitch, yaw, _) = quat.to_euler(EulerRot::XYZ);

                    self.send_osc_message(
                        "/tracking/eye/CenterPitchYaw",
                        vec![
                            OscType::Float(-pitch * RAD_TO_DEG),
                            OscType::Float(-yaw * RAD_TO_DEG),
                        ],
                    );
                }

                let (left_eye_blink, right_eye_blink) = match &face_data.face_expressions {
                    Some(FaceExpressions::Fb(items)) => (Some(items[12]), Some(items[13])),
                    Some(FaceExpressions::Bd(items)) => {
                        (Some(items[bd::EYE_BLINK_L]), Some(items[bd::EYE_BLINK_R]))
                    }
                    Some(FaceExpressions::Htc { eye, .. }) => {
                        (eye.as_ref().map(|v| v[0]), eye.as_ref().map(|v| v[2]))
                    }
                    _ => (None, None),
                };

                if let (Some(left), Some(right)) = (left_eye_blink, right_eye_blink) {
                    self.send_osc_message(
                        "/tracking/eye/EyesClosedAmount",
                        vec![OscType::Float((left + right) / 2.0)],
                    );
                } else if let Some(blink) = left_eye_blink.or(right_eye_blink) {
                    self.send_osc_message(
                        "/tracking/eye/EyesClosedAmount",
                        vec![OscType::Float(blink)],
                    );
                }

                if let Some(FaceExpressions::Bd(items)) = &face_data.face_expressions
                    && let Ok(weights) = <&[f32; BD_FACE_EXPRESSION_COUNT]>::try_from(&items[..])
                {
                    let keys = bd_to_unified_expressions(weights);
                    self.send_osc_message(
                        VRCHAT_FACE_OSC_PATH,
                        vec![OscType::Blob(encode_vrchat_face_payload(&keys))],
                    );
                }
            }
            FaceTrackingSocialPresenceSinkConfig::VrcFaceTracking => {
                self.packet_buffer.clear();

                if let [Some(left_quat), Some(right_quat)] = face_data.eyes_social {
                    let mut vec = left_quat.to_array().to_vec();
                    vec.extend_from_slice(&right_quat.to_array());
                    self.append_packet_vrcft(*b"EyesQuat", &vec);
                } else if let Some(quat) = face_data.eyes_combined {
                    self.append_packet_vrcft(*b"CombQuat", &quat.to_array());
                }

                match &face_data.face_expressions {
                    Some(FaceExpressions::Fb(items)) => {
                        self.append_packet_vrcft(*b"Face2Fb\0", items);
                    }
                    Some(FaceExpressions::Bd(items)) => {
                        self.append_packet_vrcft(*b"FacePico", items);
                    }
                    Some(FaceExpressions::Htc { eye, lip }) => {
                        if let Some(arr) = eye {
                            self.append_packet_vrcft(*b"EyesHtc\0", arr);
                        }

                        if let Some(arr) = lip {
                            self.append_packet_vrcft(*b"LipHtc\0\0", arr);
                        }
                    }
                    None => (),
                }

                self.socket.send(&self.packet_buffer).ok();
            }
        }
    }
}
