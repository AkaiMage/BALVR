//! Native Linux `GAZ2` v1 shared-memory gaze publisher for `dxvk-gaze-vrs`
//! (Dynamic Foveated Rendering via Vulkan `VK_KHR_fragment_shading_rate`).
//!
//! Matches the canonical 64-byte ABI from `ReinaS-64892/vrchat-dfr-linux` (`shared/gaze_shm.h`):
//! - 16 aligned 32-bit lock-free atomic words in `/dev/shm/vrchat_dfr_gaze` (overrideable via
//!   `BALVR_DFR_GAZE_FILE`).
//! - Word 0: magic `0x325a4147` (`GAZ2`)
//! - Word 1: version `1`
//! - Word 2: size `64`
//! - Word 3: sequence (odd during write, even when stable)
//! - Word 4: valid (`1` = valid gaze, `0` = invalid / heartbeat)
//! - Words 5..6: left / right U (`0.0..=1.0`, IEEE-754 float bits)
//! - Words 7..8: left / right V (`0.0..=1.0`, top = 0, IEEE-754 float bits)
//! - Word 9: BALVR extension flags (`bit 0` = Auto-DFR areas, `bit 1` = FFR curve, `bit 2` = saccade)
//! - Words 10..11: Auto-DFR `full_area`, `mid_area` (percentage `0..=100`, IEEE-754 float bits)
//! - Words 12..15: BALVR FFR `center_size[0..2]`, `edge_ratio[0..2]` (IEEE-754 float bits)

use balvr_common::{
    ViewParams,
    glam::{Quat, Vec3},
    info, warn,
};
use std::{
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const GAZE_MAGIC: u32 = 0x325a_4147; // "GAZ2"
const GAZE_VERSION: u32 = 1;
const GAZE_SHM_SIZE: usize = 64;
const DEFAULT_GAZE_PATH: &str = "/dev/shm/vrchat_dfr_gaze";
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(25);
const SAMPLE_STALE_TIMEOUT: Duration = Duration::from_millis(120);

const EXT_FLAG_AUTO_AREAS: u32 = 1 << 0;
const EXT_FLAG_FFR_CURVE: u32 = 1 << 1;
const EXT_FLAG_SACCADE: u32 = 1 << 2;

const AUTO_DFR_MIN_FULL: f32 = 12.0;
const AUTO_DFR_MAX_FULL: f32 = 28.0;
const AUTO_DFR_MIN_MID: f32 = 24.0;
const AUTO_DFR_MAX_MID: f32 = 46.0;
const AUTO_DFR_CHANGE_COOLDOWN: Duration = Duration::from_secs(1);
const SACCADE_UV_SPEED_THRESHOLD: f32 = 2.2; // ~220 deg/s in normalized eye UV space

#[derive(Clone, Copy, Debug)]
struct DfrExtPayload {
    flags: u32,
    full_area: f32,
    mid_area: f32,
    ffr_center: [f32; 2],
    ffr_edge: [f32; 2],
}

impl Default for DfrExtPayload {
    fn default() -> Self {
        Self {
            flags: 0,
            full_area: AUTO_DFR_MIN_FULL,
            mid_area: AUTO_DFR_MIN_MID,
            ffr_center: [0.0, 0.0],
            ffr_edge: [1.0, 1.0],
        }
    }
}

struct AutoDfrState {
    target_fps: f32,
    ema_load: f32,
    has_load: bool,
    full_area: f32,
    mid_area: f32,
    last_change: Instant,
    ffr_valid: bool,
    ffr_center: [f32; 2],
    ffr_edge: [f32; 2],
}

static AUTO_DFR_STATE: std::sync::LazyLock<balvr_common::parking_lot::Mutex<AutoDfrState>> =
    std::sync::LazyLock::new(|| {
        balvr_common::parking_lot::Mutex::new(AutoDfrState {
            target_fps: 90.0,
            ema_load: 1.0,
            has_load: false,
            full_area: AUTO_DFR_MIN_FULL,
            mid_area: AUTO_DFR_MIN_MID,
            last_change: Instant::now() - AUTO_DFR_CHANGE_COOLDOWN,
            ffr_valid: false,
            ffr_center: [0.0, 0.0],
            ffr_edge: [1.0, 1.0],
        })
    });

/// Records negotiated stream refresh rate and foveated-encoding curve so DXVK VRS
/// never shades finer than BALVR's `ffr.comp` compression envelope.
pub fn set_stream_params(fps: f32, ffr: Option<([f32; 2], [f32; 2])>) {
    let mut s = AUTO_DFR_STATE.lock();
    if fps.is_finite() && fps > 10.0 {
        s.target_fps = fps;
    }
    if let Some((center, edge)) = ffr {
        s.ffr_valid = edge[0] > 1.01 || edge[1] > 1.01;
        s.ffr_center = center;
        s.ffr_edge = edge;
    } else {
        s.ffr_valid = false;
        s.ffr_center = [0.0, 0.0];
        s.ffr_edge = [1.0, 1.0];
    }
}

/// Feeds per-frame `game_time_s` into the Dynamic Auto-DFR controller.
/// Smoothly expands the `1x1` fovea when under budget and tightens it when GPU-bound.
pub fn report_game_time(game_time_s: f32) {
    if !game_time_s.is_finite() || game_time_s <= 0.0 {
        return;
    }
    let mut s = AUTO_DFR_STATE.lock();
    let ratio = (game_time_s * s.target_fps).clamp(0.1, 4.0);
    if !s.has_load {
        s.ema_load = ratio;
        s.has_load = true;
    } else {
        s.ema_load = s.ema_load * 0.92 + ratio * 0.08;
    }

    let t = ((s.ema_load - 0.70) / (1.05 - 0.70)).clamp(0.0, 1.0);
    let quant = |v: f32| (v * 0.5).round() * 2.0;
    let new_full = quant(AUTO_DFR_MAX_FULL - t * (AUTO_DFR_MAX_FULL - AUTO_DFR_MIN_FULL));
    let new_mid = quant(AUTO_DFR_MAX_MID - t * (AUTO_DFR_MAX_MID - AUTO_DFR_MIN_MID));

    if (new_full != s.full_area || new_mid != s.mid_area)
        && s.last_change.elapsed() >= AUTO_DFR_CHANGE_COOLDOWN
    {
        s.full_area = new_full;
        s.mid_area = new_mid;
        s.last_change = Instant::now();
    }
}

fn snapshot_ext_payload(saccade: bool) -> DfrExtPayload {
    let s = AUTO_DFR_STATE.lock();
    let mut flags = 0u32;
    if s.has_load {
        flags |= EXT_FLAG_AUTO_AREAS;
    }
    if s.ffr_valid {
        flags |= EXT_FLAG_FFR_CURVE;
    }
    if saccade {
        flags |= EXT_FLAG_SACCADE;
    }
    DfrExtPayload {
        flags,
        full_area: s.full_area,
        mid_area: s.mid_area,
        ffr_center: s.ffr_center,
        ffr_edge: s.ffr_edge,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GazeUvSample {
    pub valid: bool,
    pub u: [f32; 2],
    pub v: [f32; 2],
}

impl Default for GazeUvSample {
    fn default() -> Self {
        Self {
            valid: false,
            u: [0.5, 0.5],
            v: [0.5, 0.5],
        }
    }
}

/// Projects a head-local gaze orientation (`-Z` forward, matching OpenXR/BALVR convention)
/// through each eye's pose and asymmetric FOV into `[0, 1]` UV coordinates (`top = 0`).
pub fn project_gaze_to_uv(
    gaze_orientation: Quat,
    views: &[ViewParams; 2],
    fixation_distance: Option<f32>,
) -> GazeUvSample {
    let mut out = GazeUvSample::default();
    let norm_sq = gaze_orientation.length_squared();
    if !norm_sq.is_finite() || (norm_sq - 1.0).abs() > 0.05 {
        return out;
    }
    let gaze_q = gaze_orientation.normalize();
    let direction = gaze_q * Vec3::NEG_Z;
    let dist = fixation_distance.filter(|&d| d.is_finite() && d > 0.05);

    for (eye, view) in views.iter().enumerate() {
        let eye_q = view.pose.orientation;
        let eye_norm = eye_q.length_squared();
        if !eye_norm.is_finite() || (eye_norm - 1.0).abs() > 0.05 || !view.pose.position.is_finite()
        {
            return GazeUvSample::default();
        }
        let mut d = direction;
        if let Some(distance) = dist {
            d = d * distance - view.pose.position;
        }
        d = eye_q.normalize().conjugate() * d;
        if !d.is_finite() || d.z >= -1e-5 {
            return GazeUvSample::default();
        }

        let fov = view.fov;
        const HALF_PI: f32 = std::f32::consts::FRAC_PI_2;
        if [fov.left, fov.right, fov.up, fov.down]
            .iter()
            .any(|&a| !a.is_finite() || a.abs() >= HALF_PI)
        {
            return GazeUvSample::default();
        }
        let left = fov.left.tan();
        let right = fov.right.tan();
        let up = fov.up.tan();
        let down = fov.down.tan();
        if (right - left) < 1e-5 || (up - down) < 1e-5 {
            return GazeUvSample::default();
        }

        let u = (d.x / -d.z - left) / (right - left);
        let v = (up - d.y / -d.z) / (up - down);
        if !u.is_finite() || !v.is_finite() {
            return GazeUvSample::default();
        }
        out.u[eye] = u.clamp(0.0, 1.0);
        out.v[eye] = v.clamp(0.0, 1.0);
    }

    out.valid = true;
    out
}

struct MappedGazeShm {
    fd: libc::c_int,
    ptr: *mut AtomicU32,
}

// SAFETY: Access to the 64-byte mmap is exclusively via 32-bit atomic loads/stores from a single
// writer protected by a Mutex inside `SharedState`, and the mapping outlives all accesses.
unsafe impl Send for MappedGazeShm {}

impl MappedGazeShm {
    fn open(path: &Path) -> Result<Self, String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "gaze shm path contains interior NUL".to_string())?;

        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(format!(
                "open({}) failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }

        let fail = |msg: String| -> Result<Self, String> {
            unsafe { libc::close(fd) };
            Err(msg)
        };

        // Exclusive non-blocking lock matching `openxr-gaze-bridge`'s single-writer contract.
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return fail(format!(
                "flock({}) failed (another gaze writer may be active): {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return fail(format!("fstat failed: {}", std::io::Error::last_os_error()));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return fail(format!("{} is not a regular file", path.display()));
        }
        if st.st_size != 0 && st.st_size != GAZE_SHM_SIZE as libc::off_t {
            return fail(format!(
                "{} has unexpected size {} (expected 0 or {GAZE_SHM_SIZE})",
                path.display(),
                st.st_size
            ));
        }
        if st.st_size == 0 && unsafe { libc::ftruncate(fd, GAZE_SHM_SIZE as libc::off_t) } != 0 {
            return fail(format!(
                "ftruncate failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                GAZE_SHM_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return fail(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }

        let shm = Self {
            fd,
            ptr: mapped.cast::<AtomicU32>(),
        };
        // Repair any odd sequence left by a previously killed writer and publish initial invalid state.
        shm.write_sample(GazeUvSample::default(), DfrExtPayload::default());
        Ok(shm)
    }

    fn words(&self) -> &[AtomicU32; 16] {
        // SAFETY: `self.ptr` is a valid 64-byte page-aligned mmap alive until `Drop`.
        unsafe { &*self.ptr.cast::<[AtomicU32; 16]>() }
    }

    fn write_sample(&self, sample: GazeUvSample, ext: DfrExtPayload) {
        let w = self.words();
        let seq = w[3].load(Ordering::SeqCst).wrapping_add(1) | 1;
        w[3].store(seq, Ordering::SeqCst);
        w[0].store(GAZE_MAGIC, Ordering::SeqCst);
        w[1].store(GAZE_VERSION, Ordering::SeqCst);
        w[2].store(GAZE_SHM_SIZE as u32, Ordering::SeqCst);
        w[4].store(u32::from(sample.valid), Ordering::SeqCst);
        w[5].store(sample.u[0].to_bits(), Ordering::SeqCst);
        w[6].store(sample.u[1].to_bits(), Ordering::SeqCst);
        w[7].store(sample.v[0].to_bits(), Ordering::SeqCst);
        w[8].store(sample.v[1].to_bits(), Ordering::SeqCst);
        w[9].store(ext.flags, Ordering::SeqCst);
        w[10].store(ext.full_area.to_bits(), Ordering::SeqCst);
        w[11].store(ext.mid_area.to_bits(), Ordering::SeqCst);
        w[12].store(ext.ffr_center[0].to_bits(), Ordering::SeqCst);
        w[13].store(ext.ffr_center[1].to_bits(), Ordering::SeqCst);
        w[14].store(ext.ffr_edge[0].to_bits(), Ordering::SeqCst);
        w[15].store(ext.ffr_edge[1].to_bits(), Ordering::SeqCst);
        w[3].store(seq.wrapping_add(1), Ordering::SeqCst);
    }
}

impl Drop for MappedGazeShm {
    fn drop(&mut self) {
        self.write_sample(GazeUvSample::default(), DfrExtPayload::default());
        unsafe {
            libc::munmap(self.ptr.cast::<libc::c_void>(), GAZE_SHM_SIZE);
            libc::close(self.fd);
        }
    }
}

struct SharedState {
    shm: MappedGazeShm,
    last_sample: GazeUvSample,
    last_update: Instant,
}

pub struct LinuxDfrGazePublisher {
    state: Arc<balvr_common::parking_lot::Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    heartbeat: Option<JoinHandle<()>>,
}

impl LinuxDfrGazePublisher {
    pub fn start() -> Option<Self> {
        let path = std::env::var_os("BALVR_DFR_GAZE_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_GAZE_PATH));

        let shm = match MappedGazeShm::open(&path) {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Linux DFR gaze publisher could not open {}: {e}",
                    path.display()
                );
                return None;
            }
        };

        info!("Linux DFR gaze publisher active at {}", path.display());

        let state = Arc::new(balvr_common::parking_lot::Mutex::new(SharedState {
            shm,
            last_sample: GazeUvSample::default(),
            last_update: Instant::now(),
        }));
        let stop = Arc::new(AtomicBool::new(false));

        // Heartbeat thread keeps the GAZ2 sequence advancing every 25 ms so DXVK's 100 ms
        // Freshness check stays live even if tracking packets pause briefly, and invalidates
        // gaze automatically if no new sample arrives within 120 ms.
        let heartbeat = thread::Builder::new()
            .name("balvr-dfr-gaze".into())
            .spawn({
                let state = Arc::clone(&state);
                let stop = Arc::clone(&stop);
                move || {
                    while !stop.load(Ordering::Acquire) {
                        thread::sleep(HEARTBEAT_INTERVAL);
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let mut guard = state.lock();
                        if guard.last_update.elapsed() >= SAMPLE_STALE_TIMEOUT {
                            guard.last_sample = GazeUvSample::default();
                        }
                        let sample = guard.last_sample;
                        let ext = snapshot_ext_payload(false);
                        guard.shm.write_sample(sample, ext);
                    }
                }
            })
            .ok();

        Some(Self {
            state,
            stop,
            heartbeat,
        })
    }

    pub fn publish(
        &self,
        gaze_orientation: Option<Quat>,
        views: Option<&[ViewParams; 2]>,
        fixation_distance: Option<f32>,
    ) {
        let sample = match (gaze_orientation, views) {
            (Some(q), Some(v)) => project_gaze_to_uv(q, v, fixation_distance),
            _ => GazeUvSample::default(),
        };
        let now = Instant::now();
        let mut guard = self.state.lock();
        let dt = now.duration_since(guard.last_update).as_secs_f32();
        let is_saccade = if sample.valid && guard.last_sample.valid && dt > 0.001 && dt < 0.08 {
            let du = (sample.u[0] - guard.last_sample.u[0])
                .abs()
                .max((sample.u[1] - guard.last_sample.u[1]).abs());
            let dv = (sample.v[0] - guard.last_sample.v[0])
                .abs()
                .max((sample.v[1] - guard.last_sample.v[1]).abs());
            du.hypot(dv) / dt > SACCADE_UV_SPEED_THRESHOLD
        } else {
            false
        };
        guard.last_sample = sample;
        guard.last_update = now;
        let ext = snapshot_ext_payload(is_saccade);
        guard.shm.write_sample(sample, ext);
    }
}

impl Drop for LinuxDfrGazePublisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.heartbeat.take() {
            let _ = h.join();
        }
        // `MappedGazeShm::drop` writes an invalid heartbeat before unmapping.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::{Fov, Pose};

    fn symmetric_views() -> [ViewParams; 2] {
        let fov = Fov {
            left: -std::f32::consts::FRAC_PI_4,
            right: std::f32::consts::FRAC_PI_4,
            up: std::f32::consts::FRAC_PI_4,
            down: -std::f32::consts::FRAC_PI_4,
        };
        [
            ViewParams {
                pose: Pose {
                    orientation: Quat::IDENTITY,
                    position: Vec3::new(-0.032, 0.0, 0.0),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::IDENTITY,
                    position: Vec3::new(0.032, 0.0, 0.0),
                },
                fov,
            },
        ]
    }

    #[test]
    fn center_gaze_projects_to_center_uv() {
        let s = project_gaze_to_uv(Quat::IDENTITY, &symmetric_views(), None);
        assert!(s.valid);
        assert!((s.u[0] - 0.5).abs() < 1e-5);
        assert!((s.v[0] - 0.5).abs() < 1e-5);
        assert!((s.u[1] - 0.5).abs() < 1e-5);
        assert!((s.v[1] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn upward_gaze_projects_toward_top_zero() {
        let look_up = Quat::from_rotation_x(0.3);
        let s = project_gaze_to_uv(look_up, &symmetric_views(), None);
        assert!(s.valid);
        assert!(s.v[0] < 0.5);
        assert!(s.v[1] < 0.5);
    }

    #[test]
    fn gaze_shm_publish_matches_gaz2_abi() {
        let path = std::env::temp_dir().join(format!("balvr_test_gaze_{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let shm = MappedGazeShm::open(&path).expect("open shm");
            let sample = GazeUvSample {
                valid: true,
                u: [0.4, 0.6],
                v: [0.3, 0.7],
            };
            shm.write_sample(sample, DfrExtPayload::default());
            let w = shm.words();
            assert_eq!(w[0].load(Ordering::SeqCst), GAZE_MAGIC);
            assert_eq!(w[1].load(Ordering::SeqCst), GAZE_VERSION);
            assert_eq!(w[2].load(Ordering::SeqCst), 64);
            assert_eq!(w[3].load(Ordering::SeqCst) & 1, 0);
            assert_eq!(w[4].load(Ordering::SeqCst), 1);
            assert!((f32::from_bits(w[5].load(Ordering::SeqCst)) - 0.4).abs() < 1e-6);
            assert!((f32::from_bits(w[6].load(Ordering::SeqCst)) - 0.6).abs() < 1e-6);
            assert!((f32::from_bits(w[7].load(Ordering::SeqCst)) - 0.3).abs() < 1e-6);
            assert!((f32::from_bits(w[8].load(Ordering::SeqCst)) - 0.7).abs() < 1e-6);
        }
        let _ = std::fs::remove_file(&path);
    }
}
