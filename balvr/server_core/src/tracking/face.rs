use balvr_common::{anyhow::Result, gaze, glam::EulerRot};
use balvr_packets::{FaceData, FaceExpressions};
use balvr_session::FaceTrackingSocialPresenceSinkConfig;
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

// xrGetFaceTrackingDataPICO blendshape indices (Pico 4 Pro / Enterprise).
mod pico {
    pub const EYE_LOOK_DOWN_L: usize = 0;
    pub const NOSE_SNEER_L: usize = 1;
    pub const EYE_LOOK_IN_L: usize = 2;
    pub const BROW_INNER_UP: usize = 3;
    pub const BROW_DOWN_R: usize = 4;
    pub const MOUTH_CLOSE: usize = 5;
    pub const MOUTH_LOWER_DOWN_R: usize = 6;
    pub const JAW_OPEN: usize = 7;
    pub const MOUTH_UPPER_UP_R: usize = 8;
    pub const MOUTH_SHRUG_UPPER: usize = 9;
    pub const MOUTH_FUNNEL: usize = 10;
    pub const EYE_LOOK_IN_R: usize = 11;
    pub const EYE_LOOK_DOWN_R: usize = 12;
    pub const NOSE_SNEER_R: usize = 13;
    pub const MOUTH_ROLL_UPPER: usize = 14;
    pub const JAW_RIGHT: usize = 15;
    pub const BROW_DOWN_L: usize = 16;
    pub const MOUTH_SHRUG_LOWER: usize = 17;
    pub const MOUTH_ROLL_LOWER: usize = 18;
    pub const MOUTH_SMILE_L: usize = 19;
    pub const MOUTH_PRESS_L: usize = 20;
    pub const MOUTH_SMILE_R: usize = 21;
    pub const MOUTH_PRESS_R: usize = 22;
    pub const MOUTH_DIMPLE_R: usize = 23;
    pub const MOUTH_LEFT: usize = 24;
    pub const JAW_FORWARD: usize = 25;
    pub const EYE_SQUINT_L: usize = 26;
    pub const MOUTH_FROWN_L: usize = 27;
    pub const EYE_BLINK_L: usize = 28;
    pub const CHEEK_SQUINT_L: usize = 29;
    pub const BROW_OUTER_UP_L: usize = 30;
    pub const EYE_LOOK_UP_L: usize = 31;
    pub const JAW_LEFT: usize = 32;
    pub const MOUTH_STRETCH_L: usize = 33;
    pub const MOUTH_PUCKER: usize = 34;
    pub const EYE_LOOK_UP_R: usize = 35;
    pub const BROW_OUTER_UP_R: usize = 36;
    pub const CHEEK_SQUINT_R: usize = 37;
    pub const EYE_BLINK_R: usize = 38;
    pub const MOUTH_UPPER_UP_L: usize = 39;
    pub const MOUTH_FROWN_R: usize = 40;
    pub const EYE_SQUINT_R: usize = 41;
    pub const MOUTH_STRETCH_R: usize = 42;
    pub const CHEEK_PUFF: usize = 43;
    pub const EYE_LOOK_OUT_L: usize = 44;
    pub const EYE_LOOK_OUT_R: usize = 45;
    pub const EYE_WIDE_R: usize = 46;
    pub const EYE_WIDE_L: usize = 47;
    pub const MOUTH_RIGHT: usize = 48;
    pub const MOUTH_DIMPLE_L: usize = 49;
    pub const MOUTH_LOWER_DOWN_L: usize = 50;
    pub const TONGUE_OUT: usize = 51;
}

fn pico_to_bd(weights: &[f32; BD_FACE_EXPRESSION_COUNT]) -> [f32; BD_FACE_EXPRESSION_COUNT] {
    use bd::*;

    let mut w = [0.0; BD_FACE_EXPRESSION_COUNT];
    w[BROW_DROP_L] = weights[pico::BROW_DOWN_L];
    w[BROW_DROP_R] = weights[pico::BROW_DOWN_R];
    w[BROW_INNER_UPWARDS] = weights[pico::BROW_INNER_UP];
    w[BROW_OUTER_UPWARDS_L] = weights[pico::BROW_OUTER_UP_L];
    w[BROW_OUTER_UPWARDS_R] = weights[pico::BROW_OUTER_UP_R];
    w[EYE_BLINK_L] = weights[pico::EYE_BLINK_L];
    w[EYE_LOOK_DROP_L] = weights[pico::EYE_LOOK_DOWN_L];
    w[EYE_LOOK_IN_L] = weights[pico::EYE_LOOK_IN_L];
    w[EYE_LOOK_OUT_L] = weights[pico::EYE_LOOK_OUT_L];
    w[EYE_LOOK_UPWARDS_L] = weights[pico::EYE_LOOK_UP_L];
    w[EYE_LOOK_SQUINT_L] = weights[pico::EYE_SQUINT_L];
    w[EYE_LOOK_WIDE_L] = weights[pico::EYE_WIDE_L];
    w[EYE_BLINK_R] = weights[pico::EYE_BLINK_R];
    w[EYE_LOOK_DROP_R] = weights[pico::EYE_LOOK_DOWN_R];
    w[EYE_LOOK_IN_R] = weights[pico::EYE_LOOK_IN_R];
    w[EYE_LOOK_OUT_R] = weights[pico::EYE_LOOK_OUT_R];
    w[EYE_LOOK_UPWARDS_R] = weights[pico::EYE_LOOK_UP_R];
    w[EYE_LOOK_SQUINT_R] = weights[pico::EYE_SQUINT_R];
    w[EYE_LOOK_WIDE_R] = weights[pico::EYE_WIDE_R];
    w[NOSE_SNEER_L] = weights[pico::NOSE_SNEER_L];
    w[NOSE_SNEER_R] = weights[pico::NOSE_SNEER_R];
    w[CHEEK_PUFF] = weights[pico::CHEEK_PUFF];
    w[CHEEK_SQUINT_L] = weights[pico::CHEEK_SQUINT_L];
    w[CHEEK_SQUINT_R] = weights[pico::CHEEK_SQUINT_R];
    w[MOUTH_CLOSE] = weights[pico::MOUTH_CLOSE];
    w[MOUTH_FUNNEL] = weights[pico::MOUTH_FUNNEL];
    w[MOUTH_PUCKER] = weights[pico::MOUTH_PUCKER];
    w[MOUTH_L] = weights[pico::MOUTH_LEFT];
    w[MOUTH_R] = weights[pico::MOUTH_RIGHT];
    w[MOUTH_SMILE_L] = weights[pico::MOUTH_SMILE_L];
    w[MOUTH_SMILE_R] = weights[pico::MOUTH_SMILE_R];
    w[MOUTH_FROWN_L] = weights[pico::MOUTH_FROWN_L];
    w[MOUTH_FROWN_R] = weights[pico::MOUTH_FROWN_R];
    w[MOUTH_DIMPLE_L] = weights[pico::MOUTH_DIMPLE_L];
    w[MOUTH_DIMPLE_R] = weights[pico::MOUTH_DIMPLE_R];
    w[MOUTH_STRETCH_L] = weights[pico::MOUTH_STRETCH_L];
    w[MOUTH_STRETCH_R] = weights[pico::MOUTH_STRETCH_R];
    w[MOUTH_ROLL_LOWER] = weights[pico::MOUTH_ROLL_LOWER];
    w[MOUTH_ROLL_UPPER] = weights[pico::MOUTH_ROLL_UPPER];
    w[MOUTH_SHRUG_LOWER] = weights[pico::MOUTH_SHRUG_LOWER];
    w[MOUTH_SHRUG_UPPER] = weights[pico::MOUTH_SHRUG_UPPER];
    w[MOUTH_PRESS_L] = weights[pico::MOUTH_PRESS_L];
    w[MOUTH_PRESS_R] = weights[pico::MOUTH_PRESS_R];
    w[MOUTH_LOWER_DROP_L] = weights[pico::MOUTH_LOWER_DOWN_L];
    w[MOUTH_LOWER_DROP_R] = weights[pico::MOUTH_LOWER_DOWN_R];
    w[MOUTH_UPPER_UPWARDS_L] = weights[pico::MOUTH_UPPER_UP_L];
    w[MOUTH_UPPER_UPWARDS_R] = weights[pico::MOUTH_UPPER_UP_R];
    w[JAW_FORWARD] = weights[pico::JAW_FORWARD];
    w[JAW_L] = weights[pico::JAW_LEFT];
    w[JAW_R] = weights[pico::JAW_RIGHT];
    w[JAW_OPEN] = weights[pico::JAW_OPEN];
    w[TONGUE_OUT] = weights[pico::TONGUE_OUT];
    w
}

fn weights_52(items: &[f32]) -> Option<&[f32; BD_FACE_EXPRESSION_COUNT]> {
    <&[f32; BD_FACE_EXPRESSION_COUNT]>::try_from(items).ok()
}

/// BD-ordered weights for the VRChat `/tracking/face/v1` blob.
fn face_bd_weights(
    face_expressions: &Option<FaceExpressions>,
) -> Option<[f32; BD_FACE_EXPRESSION_COUNT]> {
    match face_expressions {
        Some(FaceExpressions::Bd(items)) => weights_52(items).copied(),
        Some(FaceExpressions::Pico(items)) => weights_52(items).map(pico_to_bd),
        _ => None,
    }
}

/// Left and right blink weights from the face expressions, 0 open to 1 closed.
fn eye_blinks(face_expressions: &Option<FaceExpressions>) -> [Option<f32>; 2] {
    if let Some(weights) = face_bd_weights(face_expressions) {
        return [
            Some(weights[bd::EYE_BLINK_L]),
            Some(weights[bd::EYE_BLINK_R]),
        ];
    }
    match face_expressions {
        Some(FaceExpressions::Fb(items)) => [items.get(12).copied(), items.get(13).copied()],
        Some(FaceExpressions::Htc { eye: Some(eye), .. }) => {
            [eye.first().copied(), eye.get(2).copied()]
        }
        _ => [None; 2],
    }
}

/// How open the more open eye is, 0 closed to 1 open: the eye tracker's own openness, else the
/// face expressions' blink weights. The gaze still follows one open eye in a wink.
pub fn eye_openness(face_data: &FaceData) -> Option<f32> {
    let more_open = |values: [Option<f32>; 2]| values.into_iter().flatten().reduce(f32::max);
    more_open(face_data.eye_openness).or_else(|| {
        more_open(eye_blinks(&face_data.face_expressions).map(|blink| blink.map(|b| 1.0 - b)))
    })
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

// A range narrower than this fraction of its largest size has not seen the light change yet, so a
// position in it would be measurement noise.
const MIN_PUPIL_RANGE_FRACTION: f32 = 0.15;

/// The smallest and largest pupil size one eye has shown while open. The runtime's unit is not
/// millimeters and not documented, so a size only means something as a position in this range,
/// as VRCFaceTracking normalizes pupil size too.
#[derive(Default, Clone, Copy)]
struct PupilRange {
    seen: Option<(f32, f32)>,
}

impl PupilRange {
    /// Dilation weight from -1 (smallest seen) to 1 (largest seen). 0 without a reading, while
    /// the eye is closed, and while the range is still too narrow. A closed eye does not widen
    /// the range: the eyelid cuts off the pupil the camera measures.
    fn weight(&mut self, size: Option<f32>, open: bool) -> f32 {
        let Some(size) = size.filter(|size| size.is_finite() && *size > 0.0) else {
            return 0.0;
        };
        if !open {
            return 0.0;
        }
        let (min, max) = self
            .seen
            .map_or((size, size), |(min, max)| (min.min(size), max.max(size)));
        self.seen = Some((min, max));

        let range = max - min;
        if range < max * MIN_PUPIL_RANGE_FRACTION {
            return 0.0;
        }
        ((size - min) / range * 2.0 - 1.0).clamp(-1.0, 1.0)
    }
}

// Unified Expressions EyeDilation and EyeConstrict are opposing weights from one -1 to 1 value
// per eye, as VRCFaceTracking writes them into the same payload.
fn set_pupil_keys(keys: &mut [f32; VRCHAT_FACE_KEY_COUNT], [left, right]: [f32; 2]) {
    keys[10] = right.max(0.0); // EyeDilationRight
    keys[11] = left.max(0.0); // EyeDilationLeft
    keys[12] = (-right).max(0.0); // EyeConstrictRight
    keys[13] = (-left).max(0.0); // EyeConstrictLeft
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
    pupil_ranges: [PupilRange; 2],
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
            pupil_ranges: [PupilRange::default(); 2],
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

                let [left_eye_blink, right_eye_blink] =
                    match eye_blinks(&face_data.face_expressions) {
                        [None, None] => face_data.eye_openness.map(|open| open.map(|o| 1.0 - o)),
                        blinks => blinks,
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

                // Learned on every sample, also those without face weights to send.
                let open = face_data
                    .eye_openness
                    .map(|openness| openness.is_none_or(|o| o >= gaze::BLINK_OPENNESS));
                let pupils = [0, 1]
                    .map(|eye| self.pupil_ranges[eye].weight(face_data.pupil_size[eye], open[eye]));

                if let Some(weights) = &face_bd_weights(&face_data.face_expressions) {
                    let mut keys = bd_to_unified_expressions(weights);
                    set_pupil_keys(&mut keys, pupils);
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
                    Some(FaceExpressions::Pico(items)) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pico_jaw_open_fills_vrchat_face_blob() {
        let mut pico = [0.0; BD_FACE_EXPRESSION_COUNT];
        pico[pico::JAW_OPEN] = 1.0;

        let keys = bd_to_unified_expressions(&pico_to_bd(&pico));
        let blob = encode_vrchat_face_payload(&keys);

        assert_eq!(blob.len(), VRCHAT_FACE_KEY_COUNT);
        assert_eq!(blob[36], 255);
        assert!(
            blob.iter()
                .enumerate()
                .all(|(i, byte)| i == 36 || *byte == 0)
        );
    }

    #[test]
    fn pico_blinks_fill_eye_closed_keys() {
        let mut pico = [0.0; BD_FACE_EXPRESSION_COUNT];
        pico[pico::EYE_BLINK_L] = 1.0;
        pico[pico::EYE_BLINK_R] = 1.0;

        let keys = bd_to_unified_expressions(&pico_to_bd(&pico));

        assert_eq!(keys[8], 1.0);
        assert_eq!(keys[9], 1.0);
    }

    #[test]
    fn pupil_weights_fill_dilation_and_constriction_keys() {
        let mut keys = [0.0; VRCHAT_FACE_KEY_COUNT];
        // Left pupil half dilated, right pupil half constricted.
        set_pupil_keys(&mut keys, [0.5, -0.5]);
        let blob = encode_vrchat_face_payload(&keys);
        assert_eq!(blob[10], 0); // EyeDilationRight
        assert_eq!(blob[11], 128); // EyeDilationLeft
        assert_eq!(blob[12], 128); // EyeConstrictRight
        assert_eq!(blob[13], 0); // EyeConstrictLeft
    }

    #[test]
    fn pupil_size_is_a_position_in_the_range_seen() {
        let mut range = PupilRange::default();
        // Pico's sizes are not millimeters. A range too narrow to mean anything stays neutral.
        assert_eq!(range.weight(Some(30.0), true), 0.0);
        assert_eq!(range.weight(Some(31.0), true), 0.0);

        assert_eq!(range.weight(Some(20.0), true), -1.0);
        assert_eq!(range.weight(Some(40.0), true), 1.0);
        assert_eq!(range.weight(Some(30.0), true), 0.0);

        // A closed eye or a missing reading is neutral and leaves the range alone.
        assert_eq!(range.weight(Some(80.0), false), 0.0);
        assert_eq!(range.weight(None, true), 0.0);
        assert_eq!(range.weight(Some(40.0), true), 1.0);
    }
}
