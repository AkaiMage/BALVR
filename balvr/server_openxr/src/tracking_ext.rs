//! Face, facial, social eye, body tracking, and Vive tracker extension helpers:
//! - `XR_FB_face_tracking2`
//! - `XR_HTC_facial_tracking`
//! - `XR_FB_eye_tracking_social`
//! - `XR_FB_body_tracking` & `XR_META_body_tracking_full_body`
//! - `XR_HTCX_vive_tracker_interaction`

use crate::{protocol::PoseMsg, xr_api as xr};

/// Face expression snapshot streamed from the compositor to the OpenXR runtime.
#[derive(Clone, Debug, Default)]
pub struct FaceExpressionsMsg {
    /// 70 `XR_FB_face_tracking2` expression weights when available.
    pub fb: Option<Vec<f32>>,
    /// 52 ARKit/BD/Pico expression weights when available.
    pub arkit52: Option<Vec<f32>>,
    /// 14 `XR_HTC_facial_tracking` eye weights when available.
    pub htc_eye: Option<Vec<f32>>,
    /// 37 `XR_HTC_facial_tracking` lip weights when available.
    pub htc_lip: Option<Vec<f32>>,
}

impl FaceExpressionsMsg {
    #[allow(dead_code)]
    pub fn has_any(&self) -> bool {
        self.fb.is_some()
            || self.arkit52.is_some()
            || self.htc_eye.is_some()
            || self.htc_lip.is_some()
    }

    /// Produces 70 `XR_FB_face_tracking2` weights from either native FB70 weights or an
    /// ARKit-52 (BD/Pico) fallback mapping.
    pub fn to_fb70(&self) -> Option<[f32; xr::FACE_EXPRESSION2_COUNT_FB]> {
        if let Some(fb) = &self.fb {
            let mut out = [0.0f32; xr::FACE_EXPRESSION2_COUNT_FB];
            let n = fb.len().min(out.len());
            out[..n].copy_from_slice(&fb[..n]);
            return Some(out);
        }
        if let Some(ak) = &self.arkit52 {
            if ak.len() < 52 {
                return None;
            }
            let mut out = [0.0f32; xr::FACE_EXPRESSION2_COUNT_FB];
            // Standard ARKit-52 -> Meta/FB FaceTracking2 (70) mapping for common blendshapes:
            // ARKit order: 0=eyeBlinkLeft, 1=eyeLookDownLeft, 2=eyeLookInLeft, 3=eyeLookOutLeft,
            // 4=eyeLookUpLeft, 5=eyeSquintLeft, 6=eyeWideLeft, 7=eyeBlinkRight, 8=eyeLookDownRight,
            // 9=eyeLookInRight, 10=eyeLookOutRight, 11=eyeLookUpRight, 12=eyeSquintRight,
            // 13=eyeWideRight, 14=jawForward, 15=jawLeft, 16=jawRight, 17=jawOpen, 18=mouthClose,
            // 19=mouthFunnel, 20=mouthPucker, 21=mouthLeft, 22=mouthRight, 23=mouthSmileLeft,
            // 24=mouthSmileRight, 25=mouthFrownLeft, 26=mouthFrownRight, 27=mouthDimpleLeft,
            // 28=mouthDimpleRight, 29=mouthStretchLeft, 30=mouthStretchRight, 31=mouthRollLower,
            // 32=mouthRollUpper, 33=mouthShrugLower, 34=mouthShrugUpper, 35=mouthPressLeft,
            // 36=mouthPressRight, 37=mouthLowerDownLeft, 38=mouthLowerDownRight,
            // 39=mouthUpperUpLeft, 40=mouthUpperUpRight, 41=browDownLeft, 42=browDownRight,
            // 43=browInnerUp, 44=browOuterUpLeft, 45=browOuterUpRight, 46=cheekPuff,
            // 47=cheekSquintLeft, 48=cheekSquintRight, 49=noseSneerLeft, 50=noseSneerRight,
            // 51=tongueOut
            out[0] = ak[41]; // BROW_LOWERER_L
            out[1] = ak[42]; // BROW_LOWERER_R
            out[2] = ak[46]; // CHEEK_PUFF_L
            out[3] = ak[46]; // CHEEK_PUFF_R
            out[4] = ak[47]; // CHEEK_RAISER_L
            out[5] = ak[48]; // CHEEK_RAISER_R
            out[12] = ak[0]; // EYES_CLOSED_L
            out[13] = ak[7]; // EYES_CLOSED_R
            out[14] = ak[1]; // EYES_LOOK_DOWN_L
            out[15] = ak[8]; // EYES_LOOK_DOWN_R
            out[16] = ak[3]; // EYES_LOOK_LEFT_L
            out[17] = ak[9]; // EYES_LOOK_LEFT_R
            out[18] = ak[2]; // EYES_LOOK_RIGHT_L
            out[19] = ak[10]; // EYES_LOOK_RIGHT_R
            out[20] = ak[4]; // EYES_LOOK_UP_L
            out[21] = ak[11]; // EYES_LOOK_UP_R
            out[22] = ak[43]; // INNER_BROW_RAISER_L
            out[23] = ak[43]; // INNER_BROW_RAISER_R
            out[24] = ak[17]; // JAW_DROP
            out[25] = ak[15]; // JAW_SIDEWAYS_LEFT
            out[26] = ak[16]; // JAW_SIDEWAYS_RIGHT
            out[27] = ak[14]; // JAW_THRUST
            out[28] = ak[5]; // LID_TIGHTENER_L
            out[29] = ak[12]; // LID_TIGHTENER_R
            out[30] = ak[25]; // LIP_CORNER_DEPRESSOR_L
            out[31] = ak[26]; // LIP_CORNER_DEPRESSOR_R
            out[32] = ak[23]; // LIP_CORNER_PULLER_L
            out[33] = ak[24]; // LIP_CORNER_PULLER_R
            out[34] = ak[19]; // LIP_FUNNELER_LB
            out[35] = ak[19]; // LIP_FUNNELER_LT
            out[36] = ak[19]; // LIP_FUNNELER_RB
            out[37] = ak[19]; // LIP_FUNNELER_RT
            out[38] = ak[35]; // LIP_PRESSOR_L
            out[39] = ak[36]; // LIP_PRESSOR_R
            out[40] = ak[20]; // LIP_PUCKER_L
            out[41] = ak[20]; // LIP_PUCKER_R
            out[42] = ak[29]; // LIP_STRETCHER_L
            out[43] = ak[30]; // LIP_STRETCHER_R
            out[44] = ak[31]; // LIP_SUCK_LB
            out[45] = ak[32]; // LIP_SUCK_LT
            out[46] = ak[31]; // LIP_SUCK_RB
            out[47] = ak[32]; // LIP_SUCK_RT
            out[51] = ak[18]; // LIPS_TOWARD
            out[52] = ak[37]; // LOWER_LIP_DEPRESSOR_L
            out[53] = ak[38]; // LOWER_LIP_DEPRESSOR_R
            out[54] = ak[21]; // MOUTH_LEFT
            out[55] = ak[22]; // MOUTH_RIGHT
            out[56] = ak[49]; // NOSE_WRINKLER_L
            out[57] = ak[50]; // NOSE_WRINKLER_R
            out[58] = ak[44]; // OUTER_BROW_RAISER_L
            out[59] = ak[45]; // OUTER_BROW_RAISER_R
            out[60] = ak[6]; // UPPER_LID_RAISER_L
            out[61] = ak[13]; // UPPER_LID_RAISER_R
            out[62] = ak[39]; // UPPER_LIP_RAISER_L
            out[63] = ak[40]; // UPPER_LIP_RAISER_R
            out[64] = ak[51]; // TONGUE_OUT
            return Some(out);
        }
        None
    }

    /// Produces 14 `XR_HTC_facial_tracking` eye weights.
    pub fn to_htc_eye(&self) -> Option<[f32; xr::FACIAL_EXPRESSION_EYE_COUNT_HTC]> {
        if let Some(eye) = &self.htc_eye {
            let mut out = [0.0f32; xr::FACIAL_EXPRESSION_EYE_COUNT_HTC];
            let n = eye.len().min(out.len());
            out[..n].copy_from_slice(&eye[..n]);
            return Some(out);
        }
        if let Some(fb) = self.to_fb70() {
            let mut out = [0.0f32; xr::FACIAL_EXPRESSION_EYE_COUNT_HTC];
            out[0] = fb[12]; // EYE_LEFT_BLINK
            out[1] = fb[60]; // EYE_LEFT_WIDE
            out[2] = fb[13]; // EYE_RIGHT_BLINK
            out[3] = fb[61]; // EYE_RIGHT_WIDE
            out[4] = fb[28]; // EYE_LEFT_SQUEEZE
            out[5] = fb[15]; // EYE_LEFT_DOWN
            out[6] = fb[16]; // EYE_LEFT_OUT
            out[7] = fb[18]; // EYE_LEFT_IN
            out[8] = fb[20]; // EYE_LEFT_UP
            out[9] = fb[29]; // EYE_RIGHT_SQUEEZE
            out[10] = fb[15]; // EYE_RIGHT_DOWN
            out[11] = fb[19]; // EYE_RIGHT_OUT
            out[12] = fb[17]; // EYE_RIGHT_IN
            out[13] = fb[21]; // EYE_RIGHT_UP
            return Some(out);
        }
        None
    }

    /// Produces 37 `XR_HTC_facial_tracking` lip weights.
    pub fn to_htc_lip(&self) -> Option<[f32; xr::FACIAL_EXPRESSION_LIP_COUNT_HTC]> {
        if let Some(lip) = &self.htc_lip {
            let mut out = [0.0f32; xr::FACIAL_EXPRESSION_LIP_COUNT_HTC];
            let n = lip.len().min(out.len());
            out[..n].copy_from_slice(&lip[..n]);
            return Some(out);
        }
        if let Some(fb) = self.to_fb70() {
            let mut out = [0.0f32; xr::FACIAL_EXPRESSION_LIP_COUNT_HTC];
            out[0] = fb[26]; // JAW_RIGHT
            out[1] = fb[25]; // JAW_LEFT
            out[2] = fb[27]; // JAW_FORWARD
            out[3] = fb[24]; // JAW_OPEN
            out[4] = fb[40]; // MOUTH_APE_SHAPE / PUCKER
            out[5] = fb[55]; // MOUTH_UPPER_RIGHT
            out[6] = fb[54]; // MOUTH_UPPER_LEFT
            out[7] = fb[55]; // MOUTH_LOWER_RIGHT
            out[8] = fb[54]; // MOUTH_LOWER_LEFT
            out[15] = fb[2]; // CHEEK_PUFF_RIGHT
            out[16] = fb[3]; // CHEEK_PUFF_LEFT
            out[25] = fb[33]; // MOUTH_SMILE_RIGHT
            out[26] = fb[32]; // MOUTH_SMILE_LEFT
            out[27] = fb[31]; // MOUTH_SAD_RIGHT
            out[28] = fb[30]; // MOUTH_SAD_LEFT
            out[31] = fb[64]; // TONGUE_LONGSTEP1
            return Some(out);
        }
        None
    }
}

/// Body skeleton snapshot streamed from the compositor (`XR_FB_body_tracking` /
/// `XR_META_body_tracking_full_body`).
#[derive(Clone, Debug)]
pub struct BodySkeletonMsg {
    pub joints: Vec<PoseMsg>,
    pub confidence: f32,
}

/// A tracked Vive / virtual body tracker exposed via `XR_HTCX_vive_tracker_interaction`.
#[derive(Clone, Debug)]
pub struct ViveTrackerRec {
    pub persistent_path: String,
    pub role_path: String,
    pub pose: PoseMsg,
    pub linear_vel: [f32; 3],
    pub angular_vel: [f32; 3],
}

/// Maps a BALVR/SteamVR tracker role name (or index) to a standard `XR_HTCX_vive_tracker_interaction`
/// role path.
pub fn vive_tracker_role_path(role_id: u64) -> &'static str {
    let h = balvr_common::hash_string;
    if role_id == h("/user/waist") || role_id == h("/user/body/waist") {
        "/user/vive_tracker_htcx/role/waist"
    } else if role_id == h("/user/chest") || role_id == h("/user/body/chest") {
        "/user/vive_tracker_htcx/role/chest"
    } else if role_id == h("/user/foot/left") || role_id == h("/user/body/left_foot") {
        "/user/vive_tracker_htcx/role/left_foot"
    } else if role_id == h("/user/foot/right") || role_id == h("/user/body/right_foot") {
        "/user/vive_tracker_htcx/role/right_foot"
    } else if role_id == h("/user/knee/left") || role_id == h("/user/body/left_knee") {
        "/user/vive_tracker_htcx/role/left_knee"
    } else if role_id == h("/user/knee/right") || role_id == h("/user/body/right_knee") {
        "/user/vive_tracker_htcx/role/right_knee"
    } else if role_id == h("/user/elbow/left") || role_id == h("/user/body/left_elbow") {
        "/user/vive_tracker_htcx/role/left_elbow"
    } else if role_id == h("/user/elbow/right") || role_id == h("/user/body/right_elbow") {
        "/user/vive_tracker_htcx/role/right_elbow"
    } else if role_id == h("/user/shoulder/left") || role_id == h("/user/body/left_shoulder") {
        "/user/vive_tracker_htcx/role/left_shoulder"
    } else if role_id == h("/user/shoulder/right") || role_id == h("/user/body/right_shoulder") {
        "/user/vive_tracker_htcx/role/right_shoulder"
    } else {
        "/user/vive_tracker_htcx/role/handheld_object"
    }
}
