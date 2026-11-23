use crate::extra_extensions::get_instance_proc;
use balvr_common::{glam::Vec3, info};
use openxr::{self as xr, sys};
use std::sync::atomic::{AtomicBool, Ordering};

// Private Pico 4 Pro / Enterprise eye API, next to xrStartEyeTrackingPICO. The per-eye calls need
// the `pvr.app.et_tob_advance` manifest flag. Neither is in XR_EXT_eye_gaze_interaction, which only
// has the combined gaze, nor in the official XR_PICO_eye_tracker, which only has openness.
const EYE_POSE_GAZE_POSITION_VALID: u32 = 0x0000_0080;
const EYE_POSE_GAZE_DIRECTION_VALID: u32 = 0x0000_0100;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EyePosePICO {
    gaze_position: sys::Vector3f,
    gaze_direction: sys::Vector3f,
    flags: u32,
}

// The layout above matches Pico OS 5.13.8's runtime, which writes 28 bytes per eye. Spare room
// keeps a larger struct in another runtime version from writing past the buffer; the values are
// still checked before use.
#[repr(C)]
#[derive(Default)]
struct EyePoseBuffer {
    pose: EyePosePICO,
    _spare: [u64; 16],
}

type StartEyeTrackingPICO = unsafe extern "system" fn(sys::Session) -> sys::Result;
// Returns the latest sample and writes its time through the second argument. It takes no time to
// sample at: passing one as a value makes the runtime write through it and crash.
type GetPerEyePosePICO = unsafe extern "system" fn(
    sys::Session,
    *mut sys::Time,
    *mut EyePosePICO,
    *mut EyePosePICO,
) -> sys::Result;
type GetEyeOpennessPICO =
    unsafe extern "system" fn(sys::Session, *mut f32, *mut f32) -> sys::Result;

// Pico OS 5.13.8's runtime writes the two diameters, then each pupil's position in the eye image.
#[repr(C)]
#[derive(Default)]
struct EyePupilInfoPICO {
    left_diameter: f32,
    right_diameter: f32,
    left_position: [f32; 2],
    right_position: [f32; 2],
}

#[repr(C)]
#[derive(Default)]
struct EyePupilInfoBuffer {
    info: EyePupilInfoPICO,
    _spare: [u64; 8],
}

type GetEyePupilInfoPICO =
    unsafe extern "system" fn(sys::Session, *mut EyePupilInfoPICO) -> sys::Result;

/// One eye's gaze ray in the runtime's own head frame, whose axes are not documented.
#[derive(Clone, Copy)]
pub struct PicoEyeRay {
    pub origin: Option<Vec3>,
    pub direction: Vec3,
}

pub struct EyeTrackerPico {
    session: xr::Session<xr::AnyGraphics>,
    get_per_eye_pose: Option<GetPerEyePosePICO>,
    get_eye_openness: Option<GetEyeOpennessPICO>,
    get_eye_pupil_info: Option<GetEyePupilInfoPICO>,
    logged_first_pose: AtomicBool,
    logged_first_pupil: AtomicBool,
}

impl EyeTrackerPico {
    pub fn new<G>(session: xr::Session<G>) -> xr::Result<Self> {
        session
            .instance()
            .exts()
            .ext_eye_gaze_interaction
            .ok_or(sys::Result::ERROR_EXTENSION_NOT_PRESENT)?;

        let start_eye_tracking: StartEyeTrackingPICO =
            get_instance_proc(&session, "xrStartEyeTrackingPICO")?;
        let get_per_eye_pose = get_instance_proc(&session, "xrGetPerEyePosePICO").ok();
        let get_eye_openness = get_instance_proc(&session, "xrGetEyeOpennessPICO").ok();
        let get_eye_pupil_info = get_instance_proc(&session, "xrGetEyePupilInfoPICO").ok();
        if get_per_eye_pose.is_none() && get_eye_openness.is_none() && get_eye_pupil_info.is_none()
        {
            return Err(sys::Result::ERROR_EXTENSION_NOT_PRESENT);
        }

        // Face tracking starts the eye tracker too, but only with full face tracking selected.
        unsafe { super::xr_res(start_eye_tracking(session.as_raw()))? };

        Ok(Self {
            session: session.into_any_graphics(),
            get_per_eye_pose,
            get_eye_openness,
            get_eye_pupil_info,
            logged_first_pose: AtomicBool::new(false),
            logged_first_pupil: AtomicBool::new(false),
        })
    }

    /// The latest left and right gaze rays. None unless both directions are valid.
    pub fn per_eye_rays(&self) -> xr::Result<Option<[PicoEyeRay; 2]>> {
        let Some(get_per_eye_pose) = self.get_per_eye_pose else {
            return Ok(None);
        };
        let mut time = sys::Time::from_nanos(0);
        let mut left = EyePoseBuffer::default();
        let mut right = EyePoseBuffer::default();
        unsafe {
            super::xr_res(get_per_eye_pose(
                self.session.as_raw(),
                &mut time,
                &mut left.pose,
                &mut right.pose,
            ))?;
        }

        // The flag bits and frame are reverse engineered: one line shows what the runtime sends,
        // logged at the first sample with a direction in it, whatever its flags say.
        let has_direction =
            |pose: &EyePosePICO| crate::from_xr_vec3(pose.gaze_direction).length_squared() > 0.25;
        if !self.logged_first_pose.load(Ordering::Relaxed)
            && (has_direction(&left.pose) || has_direction(&right.pose))
            && !self.logged_first_pose.swap(true, Ordering::Relaxed)
        {
            let describe = |pose: &EyePosePICO| {
                let p = pose.gaze_position;
                let d = pose.gaze_direction;
                format!(
                    "flags {:#x} position ({:.3} {:.3} {:.3}) direction ({:.3} {:.3} {:.3})",
                    pose.flags, p.x, p.y, p.z, d.x, d.y, d.z
                )
            };
            info!(
                "First Pico per-eye gaze: left {}, right {}",
                describe(&left.pose),
                describe(&right.pose)
            );
        }

        let ray = |pose: EyePosePICO| {
            (pose.flags & EYE_POSE_GAZE_DIRECTION_VALID != 0).then(|| PicoEyeRay {
                origin: (pose.flags & EYE_POSE_GAZE_POSITION_VALID != 0)
                    .then(|| crate::from_xr_vec3(pose.gaze_position)),
                direction: crate::from_xr_vec3(pose.gaze_direction),
            })
        };

        Ok(ray(left.pose).zip(ray(right.pose)).map(|(l, r)| [l, r]))
    }

    /// Left and right openness, 0 closed to 1 open. None for a value outside that range.
    pub fn openness(&self) -> xr::Result<[Option<f32>; 2]> {
        let Some(get_eye_openness) = self.get_eye_openness else {
            return Ok([None; 2]);
        };
        let mut left = f32::NAN;
        let mut right = f32::NAN;
        unsafe {
            super::xr_res(get_eye_openness(
                self.session.as_raw(),
                &mut left,
                &mut right,
            ))?;
        }

        Ok([left, right].map(|value| (0.0..=1.0).contains(&value).then_some(value)))
    }

    /// Left and right pupil size in the runtime's unit, not millimeters: Pico OS 5.13.8 reported
    /// 26 and 33 in a bright scene. None while there is no reading.
    pub fn pupil_sizes(&self) -> xr::Result<[Option<f32>; 2]> {
        let Some(get_eye_pupil_info) = self.get_eye_pupil_info else {
            return Ok([None; 2]);
        };
        let mut buffer = EyePupilInfoBuffer::default();
        unsafe {
            super::xr_res(get_eye_pupil_info(self.session.as_raw(), &mut buffer.info))?;
        }
        let info = &buffer.info;

        // Neither unit nor scale is documented: one line shows the first reading.
        if !self.logged_first_pupil.load(Ordering::Relaxed)
            && (info.left_diameter != 0.0 || info.right_diameter != 0.0)
            && !self.logged_first_pupil.swap(true, Ordering::Relaxed)
        {
            info!(
                "First Pico pupil reading: diameters {:.3} {:.3}, positions {:?} {:?}",
                info.left_diameter, info.right_diameter, info.left_position, info.right_position
            );
        }

        Ok([info.left_diameter, info.right_diameter]
            .map(|value| (value.is_finite() && value > 0.0).then_some(value)))
    }
}
