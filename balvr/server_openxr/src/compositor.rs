use crate::{
    compositor_encoder::{self, FfiEyeView, FfiProjectionLayer, FfiQuadLayer},
    encoder_ffi, session_link, settings_bridge,
};
use balvr_common::{DeviceMotion, Pose, ViewParams, error, info, openxr_session, warn};
use balvr_filesystem as afs;
use balvr_xr_runtime::protocol::{
    self, CONTROLLERS, CONTROLLERS_RESULT, EyeViews, HAPTICS, HAPTICS_ACK, HELLO, HELLO_ACK,
    HelloAck, IMAGES_RELEASED, IMAGES_SHARED, IMAGES_SHARED_ACK, PoseMsg, REQUEST_REFRESH_RATE,
    REQUEST_REFRESH_RATE_ACK, SHUTDOWN, SUBMIT, SUBMIT_ACK, SharedImageHandle, WAIT_FRAME,
    WAIT_FRAME_RESULT,
};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_ALREADY_EXISTS,
            ERROR_PIPE_CONNECTED, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId,
                PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::{
                CreateMutexW, GetCurrentProcess, GetCurrentProcessId, OpenProcess,
                OpenProcessToken, PROCESS_DUP_HANDLE,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

struct GameClient;

impl Drop for GameClient {
    fn drop(&mut self) {
        let mut lc = LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
        *lc = match *lc {
            CompositorLifecycle::PreWarming { clients } if clients > 1 => {
                CompositorLifecycle::PreWarming {
                    clients: clients - 1,
                }
            }
            CompositorLifecycle::PreWarming { .. } => CompositorLifecycle::Draining {
                since: Instant::now(),
                was_presenting: false,
            },
            CompositorLifecycle::Presenting { clients } if clients > 1 => {
                CompositorLifecycle::Presenting {
                    clients: clients - 1,
                }
            }
            CompositorLifecycle::Presenting { .. } => CompositorLifecycle::Draining {
                since: Instant::now(),
                was_presenting: true,
            },
            other => other,
        };
    }
}

struct SharedState {
    luid: u64,
    refresh_hz: f32,
    offered_refresh_rates: Vec<f32>,
    eye_w: u32,
    eye_h: u32,
    game_eye_gaze: bool,
    photon_ns: u64,
    next_vsync_ns: u64,
    snapshot_at: Option<Instant>,
    views: EyeViews,
}

struct Hands {
    left: Option<DeviceMotion>,
    right: Option<DeviceMotion>,
    left_aim: Option<DeviceMotion>,
    right_aim: Option<DeviceMotion>,
    left_skeleton: Option<[Pose; 26]>,
    right_skeleton: Option<[Pose; 26]>,
    gaze: Option<Pose>,
    buttons: Vec<(u64, f32)>,
}

// Poses the game has been shown, oldest first. A submitted frame is stamped with the
// sample it rendered, which is older than the sample that arrives while the GPU is busy.
struct TrackingSample {
    stamp: Duration,
    head: Pose,
    local: [ViewParams; 2],
}

static POSE_QUEUE: LazyLock<Mutex<VecDeque<TrackingSample>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(360)));

// SteamVR stays running for the whole session. This state machine tracks the game's pipe clients
// so we can give the headset back when the last one leaves, instead of exiting SteamVR.
// Lock order: `LIFECYCLE` is always a leaf lock (never held across `ENCODER` or pipe I/O).
#[derive(Clone, Copy)]
enum CompositorLifecycle {
    AwaitingFirstClient,
    PreWarming {
        clients: usize,
    },
    Presenting {
        clients: usize,
    },
    Draining {
        since: Instant,
        was_presenting: bool,
    },
    HandingBack,
}

static LIFECYCLE: Mutex<CompositorLifecycle> = Mutex::new(CompositorLifecycle::AwaitingFirstClient);
static SESSION_INIT: Mutex<()> = Mutex::new(());

fn hand_headset_to_steamvr() -> bool {
    let _init = SESSION_INIT
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    {
        let mut lc = LIFECYCLE.lock().unwrap_or_else(|error| error.into_inner());
        match *lc {
            CompositorLifecycle::HandingBack => return true,
            CompositorLifecycle::Draining { since, .. }
                if since.elapsed() >= Duration::from_secs(3) =>
            {
                *lc = CompositorLifecycle::HandingBack;
            }
            _ => return false,
        }
    }
    {
        let _encoder = ENCODER.lock().unwrap_or_else(|error| error.into_inner());
        compositor_encoder::stop_encoder();
    }
    set_session_active(false);
    eprintln!("BALVR OpenXR: game left, SteamVR is the headset session again");
    std::process::exit(0);
}

fn watch_for_game_exit() {
    thread::spawn(|| {
        loop {
            thread::sleep(Duration::from_millis(200));
            let state = *LIFECYCLE.lock().unwrap_or_else(|error| error.into_inner());
            match state {
                CompositorLifecycle::HandingBack => break,
                // Beat Saber opens the runtime twice at startup. Wait so a reconnect is not
                // treated as the game quitting.
                CompositorLifecycle::Draining { since, .. }
                    if since.elapsed() >= Duration::from_secs(3) =>
                {
                    let _ = hand_headset_to_steamvr();
                }
                _ => {}
            }
        }
    });
}

static HANDS: LazyLock<Mutex<Hands>> = LazyLock::new(|| {
    Mutex::new(Hands {
        left: None,
        right: None,
        left_aim: None,
        right_aim: None,
        left_skeleton: None,
        right_skeleton: None,
        gaze: None,
        buttons: Vec::new(),
    })
});

pub fn run() {
    // Held for the life of this process so a second compositor cannot start and contend for the
    // single-instance driver session pipe.
    let _alive_mutex = unsafe {
        let name: Vec<u16> = "Local\\BALVROpenXRCompositorAlive\0"
            .encode_utf16()
            .collect();
        let handle = CreateMutexW(None, true, PCWSTR(name.as_ptr()));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(handle) = handle {
                CloseHandle(handle).ok();
            }
            eprintln!("BALVR OpenXR: compositor already running, exiting duplicate instance");
            return;
        }
        handle
            .ok()
            .map(|handle| OwnedHandle::from_raw_handle(handle.0))
    };
    let exe = std::env::current_exe().unwrap_or_default();
    let layout = afs::filesystem_layout_from_dashboard_exe(&exe)
        .unwrap_or_else(|| afs::Layout::new(exe.parent().unwrap_or(std::path::Path::new("."))));
    balvr_server_core::initialize_environment(layout.clone());
    let log_to_disk = balvr_server_core::settings().extra.logging.log_to_disk;
    balvr_server_core::init_logging(
        log_to_disk.then(|| layout.session_log()),
        Some(layout.crash_log()),
    );
    encoder_ffi::prepare_native(
        &layout.session().to_string_lossy(),
        &layout.openvr_driver_root_dir.to_string_lossy(),
    );

    let initial = compositor_encoder::make_settings(None);
    let (eye_w, eye_h, refresh_hz) = compositor_encoder::eye_size(&initial);
    let luid = compositor_encoder::prepare_device(&initial).unwrap_or(0);
    let state = Arc::new(Mutex::new(SharedState {
        luid,
        refresh_hz,
        offered_refresh_rates: balvr_server_core::offered_refresh_rates(),
        eye_w,
        eye_h,
        game_eye_gaze: balvr_server_core::with_settings(|settings| {
            settings.headset.eye_tracking.game_eye_gaze
        }),
        photon_ns: 20_000_000,
        next_vsync_ns: 0,
        snapshot_at: None,
        views: eye_views(
            Pose::IDENTITY,
            [0.0; 3],
            [0.0; 3],
            [ViewParams::DUMMY; 2],
            0,
        ),
    }));
    info!("BALVR OpenXR compositor listening");
    eprintln!(
        "BALVR OpenXR compositor ready (pid {}, luid {luid:#x}, {eye_w}x{eye_h} @ {refresh_hz}Hz)",
        unsafe { GetCurrentProcessId() }
    );
    // Frames go to the driver's headset session. This process does not open a second one.
    watch_for_game_exit();

    // SteamVR and the game each open the runtime. One client's xrDestroyInstance must not
    // close the pipe for the next xrCreateInstance. The process exits only after every client
    // has been gone for a few seconds, which is what lets SteamVR draw again.
    loop {
        match accept_client() {
            Ok(file) => {
                let state = Arc::clone(&state);
                thread::spawn(move || {
                    if let Err(error) = serve_connected(file, &state) {
                        if matches!(
                            error.kind(),
                            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
                        ) {
                            info!("OpenXR pipe client disconnected");
                        } else {
                            warn!("OpenXR pipe client ended: {error}");
                        }
                    }
                });
            }
            Err(error) => {
                error!("OpenXR pipe error: {error}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn begin_openxr_session(state: &Mutex<SharedState>) {
    // Pre-warm the OpenXR encoder while the game loads, but keep SteamVR streaming until the
    // game actually submits its first frame (so the headset never stalls during loading).
    if let Some(snapshot) = session_link::snapshot() {
        apply_snapshot(state, &snapshot);
    }
    eprintln!("BALVR OpenXR: client connected, pre-warming encoder while SteamVR stays active");
}

/// What the running encoder was built for. The encoder copies the refresh rate, resolution, and
/// picture format when it starts, so a change to any of these needs a rebuild.
#[derive(Clone, Copy, PartialEq, Debug)]
struct EncoderKey {
    eye_w: u32,
    eye_h: u32,
    emulated_w: u32,
    emulated_h: u32,
    refresh_hz: i32,
    codec: i32,
    h264_profile: i32,
    use_10bit: bool,
    enable_hdr: bool,
    encoding_gamma_bits: u32,
    // A new client's decoder may accept a different level or bitrate.
    decoder_max_level: u32,
    decoder_high_tier: bool,
    decoder_max_bitrate: u64,
    // FFR copies these when it starts. The client unwarps with the newly negotiated ones.
    foveated: Option<balvr_common::BalvrFoveatedEncodingParams>,
    /// The inset encoder starts beside the eye encoders, so a new size needs new ones.
    foveal_inset_size: u32,
    /// Live dashboard encoder/pipeline settings hash (AMF/NVENC presets, grain filter, color
    /// correction enable, etc.).
    settings_hash: u64,
}

enum EncoderLifecycle {
    Stopped,
    Active(EncoderKey),
    FailedBackoff { key: EncoderKey, failed_at: Instant },
}

impl EncoderLifecycle {
    fn should_skip(&self, key: EncoderKey, now: Instant) -> bool {
        match *self {
            Self::Active(active_key) => active_key == key,
            Self::FailedBackoff {
                key: failed_key,
                failed_at,
            } => {
                failed_key == key
                    && now.saturating_duration_since(failed_at) < ENCODER_RETRY_BACKOFF
            }
            Self::Stopped => false,
        }
    }
}

const ENCODER_RETRY_BACKOFF: Duration = Duration::from_secs(2);

static STARTED_ENCODER: Mutex<EncoderLifecycle> = Mutex::new(EncoderLifecycle::Stopped);

/// Last non-zero `settings_hash` observed from `vrserver`, so we reload `session.json` once per
/// dashboard edit.
static LAST_SETTINGS_HASH: AtomicU64 = AtomicU64::new(0);

fn sync_live_settings(settings_hash: u64) {
    if settings_hash == 0 {
        return;
    }
    let previous = LAST_SETTINGS_HASH.swap(settings_hash, Ordering::AcqRel);
    if previous != settings_hash {
        balvr_server_core::reload_session_from_disk();
    }
}

fn ensure_encoder(
    state: &Mutex<SharedState>,
    snapshot: &balvr_common::openxr_session::SessionSnapshot,
) {
    if snapshot.eye_w == 0 || snapshot.eye_h == 0 {
        return;
    }
    let emulated_w = if snapshot.emulated_w > 0 {
        snapshot.emulated_w
    } else {
        snapshot.eye_w
    };
    let emulated_h = if snapshot.emulated_h > 0 {
        snapshot.emulated_h
    } else {
        snapshot.eye_h
    };
    let encoding_gamma = if snapshot.encoding_gamma.is_finite() && snapshot.encoding_gamma >= 0.05 {
        snapshot.encoding_gamma
    } else {
        1.0
    };
    let decoder_limits = snapshot.decoder_limits;
    let foveal_inset = snapshot.foveal_inset;
    let key = EncoderKey {
        eye_w: snapshot.eye_w,
        eye_h: snapshot.eye_h,
        emulated_w,
        emulated_h,
        refresh_hz: snapshot.refresh_hz.max(1.0) as i32,
        codec: snapshot.codec,
        h264_profile: snapshot.h264_profile,
        use_10bit: snapshot.use_10bit,
        enable_hdr: snapshot.enable_hdr,
        encoding_gamma_bits: encoding_gamma.to_bits(),
        decoder_max_level: decoder_limits.map_or(0, |l| l.max_level),
        decoder_high_tier: decoder_limits.is_some_and(|l| l.high_tier),
        decoder_max_bitrate: decoder_limits.map_or(0, |l| l.max_bitrate),
        foveated: snapshot.foveated,
        foveal_inset_size: foveal_inset.map_or(0, |i| i.size),
        settings_hash: snapshot.settings_hash,
    };
    // Held across the restart so concurrent pipe clients cannot start two encoders.
    let mut lifecycle = STARTED_ENCODER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if lifecycle.should_skip(key, Instant::now()) {
        return;
    }
    if let EncoderLifecycle::Active(previous) = *lifecycle {
        info!("OpenXR encoder restarting for new stream parameters: {previous:?} -> {key:?}");
    }
    let mut settings = compositor_encoder::make_settings(None);
    settings.m_renderWidth = snapshot.eye_w * 2;
    settings.m_renderHeight = snapshot.eye_h;
    settings.m_recommendedTargetWidth = (emulated_w * 2) as i32;
    settings.m_recommendedTargetHeight = emulated_h as i32;
    settings.m_refreshRate = key.refresh_hz;
    settings.m_codec = snapshot.codec;
    settings.m_h264Profile = snapshot.h264_profile;
    settings.m_use10bitEncoder = snapshot.use_10bit;
    settings.m_enableHdr = snapshot.enable_hdr;
    settings.m_decoderMaxLevel = key.decoder_max_level;
    settings.m_decoderHighTier = key.decoder_high_tier;
    settings.m_decoderMaxBitrate = key.decoder_max_bitrate;
    settings.m_encodingGamma = f64::from(encoding_gamma);
    settings.m_enableFoveatedEncoding = snapshot.foveated.is_some();
    if let Some(params) = snapshot.foveated {
        settings.m_foveatedEncoding = settings_bridge::bindings::FfiFoveatedEncodingParams {
            encodedViewResolution: params.encoded_view_resolution,
            viewRatio: params.view_ratio,
            centerSize: params.center_size,
            centerShifts: params.center_shifts,
            edgeRatio: params.edge_ratio,
        };
    }
    // The headset pastes these squares over the eye pictures; 0 starts no inset encoder.
    settings.m_fovealInsetSize = key.foveal_inset_size;
    settings.m_fovealInsetBitrateMbps =
        u32::try_from(foveal_inset.map_or(0, |i| i.bitrate_bps) / 1_000_000).unwrap_or(u32::MAX);
    let _encoder = ENCODER.lock().unwrap_or_else(|error| error.into_inner());
    *lifecycle = EncoderLifecycle::Stopped;
    if let Some(luid) = compositor_encoder::start_encoder(&settings) {
        *lifecycle = EncoderLifecycle::Active(key);
        if let Ok(mut shared) = state.lock() {
            shared.luid = luid;
        }
        let encoded = snapshot
            .foveated
            .map(|params| params.encoded_view_resolution)
            .unwrap_or([snapshot.eye_w, snapshot.eye_h]);
        info!(
            "OpenXR encoder started {}x{} codec {} foveated {} foveal inset {}",
            encoded[0] * 2,
            encoded[1],
            snapshot.codec,
            snapshot.foveated.is_some(),
            key.foveal_inset_size
        );
    } else {
        *lifecycle = EncoderLifecycle::FailedBackoff {
            key,
            failed_at: Instant::now(),
        };
        error!("OpenXR encoder failed to start");
    }
    encoder_ffi::request_idr();
}

fn apply_snapshot(
    state: &Mutex<SharedState>,
    snapshot: &balvr_common::openxr_session::SessionSnapshot,
) {
    sync_live_settings(snapshot.settings_hash);
    compositor_encoder::remember_color_correction(snapshot.color_correction);
    compositor_encoder::remember_vr_occlusion_quads(&snapshot.vr_occlusion_quads);
    compositor_encoder::remember_vr_pc_overlay_quads(&snapshot.vr_pc_overlay_quads);
    ensure_encoder(state, snapshot);
    let stamp = Duration::from_nanos(snapshot.stamp_ns);
    let views = eye_views(
        snapshot.head,
        snapshot.head_linear_velocity,
        snapshot.head_angular_velocity,
        snapshot.views,
        snapshot.stamp_ns,
    );
    if let Some(centers) = snapshot.foveation_centers {
        compositor_encoder::remember_eye_tracked_centers(snapshot.stamp_ns, centers);
    }
    compositor_encoder::remember_foveal_inset_bitrate(
        snapshot.foveal_inset.map_or(0, |f| f.bitrate_bps),
    );
    if snapshot.bitrate_bps > 0 {
        compositor_encoder::remember_dynamic_params(snapshot.bitrate_bps, snapshot.framerate);
    }
    if let Ok(mut queue) = POSE_QUEUE.lock() {
        if let Some(back) = queue.back_mut().filter(|sample| sample.stamp == stamp) {
            back.head = snapshot.head;
            back.local = snapshot.views;
        } else {
            if queue.len() == 360 {
                queue.pop_front();
            }
            queue.push_back(TrackingSample {
                stamp,
                head: snapshot.head,
                local: snapshot.views,
            });
        }
    }
    if let Ok(mut hands) = HANDS.lock() {
        hands.left = snapshot.left_hand;
        hands.right = snapshot.right_hand;
        hands.left_aim = snapshot.left_hand_aim;
        hands.right_aim = snapshot.right_hand_aim;
        hands.left_skeleton = snapshot.left_hand_skeleton;
        hands.right_skeleton = snapshot.right_hand_skeleton;
        hands.gaze = snapshot.eye_gaze;
        hands.buttons.clone_from(&snapshot.buttons);
    }
    if let Ok(mut shared) = state.lock() {
        shared.views = views;
        shared.game_eye_gaze = snapshot.game_eye_gaze;
        shared.next_vsync_ns = snapshot.next_vsync_ns;
        shared.snapshot_at = Some(Instant::now());
        if snapshot.refresh_hz > 1.0 {
            shared.refresh_hz = snapshot.refresh_hz;
        }
        if !snapshot.offered_refresh_rates.is_empty()
            && shared.offered_refresh_rates != snapshot.offered_refresh_rates
        {
            shared
                .offered_refresh_rates
                .clone_from(&snapshot.offered_refresh_rates);
        }
        if snapshot.eye_w > 0 && snapshot.eye_h > 0 {
            shared.eye_w = snapshot.eye_w;
            shared.eye_h = snapshot.eye_h;
        }
        if snapshot.photon_ns > 0 {
            shared.photon_ns = snapshot.photon_ns;
        }
    }
    if snapshot.request_idr {
        encoder_ffi::request_idr();
    }
}
static ENCODER: Mutex<()> = Mutex::new(());

fn current_user_security_descriptor() -> io::Result<PSECURITY_DESCRIPTOR> {
    #[repr(C)]
    struct TokenUserBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(io::Error::other)?;
    let mut user = TokenUserBuffer {
        user: TOKEN_USER::default(),
        sid: [0; SECURITY_MAX_SID_SIZE as usize],
    };
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some((&raw mut user).cast()),
            size_of::<TokenUserBuffer>() as u32,
            &mut 0,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    result.map_err(io::Error::other)?;

    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.user.User.Sid, &mut sid) }.map_err(io::Error::other)?;
    let sid_string = unsafe { sid.to_string() };
    let _ = unsafe { LocalFree(Some(HLOCAL(sid.0.cast()))) };
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;{})", sid_string.map_err(io::Error::other)?)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(io::Error::other)?;
    Ok(descriptor)
}

fn accept_client() -> io::Result<File> {
    let name: Vec<u16> = protocol::PIPE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let descriptor = current_user_security_descriptor()?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            16,
            64 * 1024,
            64 * 1024,
            0,
            Some(&raw const security),
        )
    };
    let error = (handle == INVALID_HANDLE_VALUE).then(|| unsafe { GetLastError() });
    let _ = unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    if let Some(code) = error {
        return Err(io::Error::from_raw_os_error(code.0 as i32));
    }

    // ERROR_PIPE_CONNECTED means the client connected before ConnectNamedPipe returned.
    if let Err(error) = unsafe { ConnectNamedPipe(handle, None) }
        && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
    {
        unsafe { CloseHandle(handle).ok() };
        return Err(io::Error::other(error.to_string()));
    }

    // `HANDLE` is Copy and does not close on drop. `File` owns the kernel handle.
    Ok(unsafe { File::from_raw_handle(handle.0 as *mut _) })
}

struct DuplicatedImage {
    texture: OwnedHandle,
    fence: Option<OwnedHandle>,
}

#[derive(Default)]
struct ClientImages(HashMap<u64, DuplicatedImage>);

impl ClientImages {
    fn register(&mut self, file: &File, handles: &[SharedImageHandle]) -> io::Result<()> {
        let mut pid = 0;
        unsafe { GetNamedPipeClientProcessId(HANDLE(file.as_raw_handle()), &mut pid) }
            .map_err(io::Error::other)?;
        let process =
            unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }.map_err(|error| {
                io::Error::other(format!(
                    "OpenProcess({pid}) failed (ensure game and compositor run at the same privilege level): {error}"
                ))
            })?;
        let _owned_process = unsafe { OwnedHandle::from_raw_handle(process.0) };
        let dup_one = |raw: u64| -> io::Result<OwnedHandle> {
            let mut duplicate = HANDLE::default();
            unsafe {
                DuplicateHandle(
                    process,
                    HANDLE(raw as usize as *mut _),
                    GetCurrentProcess(),
                    &mut duplicate,
                    0,
                    false,
                    DUPLICATE_SAME_ACCESS,
                )
            }
            .map_err(io::Error::other)?;
            Ok(unsafe { OwnedHandle::from_raw_handle(duplicate.0) })
        };
        for &entry in handles {
            // Only duplicate handles from the process on this pipe, never interpret an
            // incoming value as a compositor handle.
            if entry.texture == 0
                || entry.texture > i32::MAX as u64
                || entry.fence > i32::MAX as u64
                || self.0.contains_key(&entry.texture)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid shared image handle",
                ));
            }
            let texture = dup_one(entry.texture)?;
            let fence = if entry.fence != 0 {
                Some(dup_one(entry.fence)?)
            } else {
                None
            };
            self.0
                .insert(entry.texture, DuplicatedImage { texture, fence });
        }
        Ok(())
    }

    fn lookup(&self, handle: u64) -> Option<(u64, u64)> {
        self.0.get(&handle).map(|dup| {
            (
                dup.texture.as_raw_handle() as usize as u64,
                dup.fence
                    .as_ref()
                    .map_or(0, |f| f.as_raw_handle() as usize as u64),
            )
        })
    }

    fn release(&mut self, handles: &[SharedImageHandle]) {
        let _encoder = ENCODER.lock().unwrap_or_else(|error| error.into_inner());
        for &entry in handles {
            if let Some(dup) = self.0.remove(&entry.texture) {
                let tex = dup.texture.as_raw_handle() as usize as u64;
                let fence = dup
                    .fence
                    .as_ref()
                    .map_or(0, |f| f.as_raw_handle() as usize as u64);
                unsafe {
                    compositor_encoder::balvr_openxr_release_image(tex, fence);
                }
            }
        }
    }
}

impl Drop for ClientImages {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let _encoder = ENCODER.lock().unwrap_or_else(|error| error.into_inner());
            for dup in self.0.values() {
                let tex = dup.texture.as_raw_handle() as usize as u64;
                let fence = dup
                    .fence
                    .as_ref()
                    .map_or(0, |f| f.as_raw_handle() as usize as u64);
                unsafe {
                    compositor_encoder::balvr_openxr_release_image(tex, fence);
                }
            }
        }
    }
}

struct ActiveGamePidGuard(u32);

impl Drop for ActiveGamePidGuard {
    fn drop(&mut self) {
        balvr_server_core::game_window::clear_active_game_pid(self.0);
    }
}

fn serve_connected(mut file: File, state: &Mutex<SharedState>) -> io::Result<()> {
    let mut payload = Vec::new();
    let mut send_buf = Vec::new();
    let mut ffi_projections = Vec::new();
    let mut ffi_quads = Vec::new();
    let mut images = ClientImages::default();
    let mut client = None;
    let mut _game_pid_guard: Option<ActiveGamePidGuard> = None;
    loop {
        let tag = protocol::read_packet(&mut file, &mut payload)?;
        if client.is_none() && tag != HELLO {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing OpenXR hello",
            ));
        }
        match tag {
            HELLO => {
                let version = protocol::decode_hello(&payload)?;
                if client.is_some() || version != protocol::PROTOCOL_VERSION {
                    return Err(io::Error::other("protocol mismatch"));
                }
                let mut client_pid = 0u32;
                if unsafe {
                    GetNamedPipeClientProcessId(HANDLE(file.as_raw_handle()), &mut client_pid)
                }
                .is_ok()
                    && client_pid != 0
                {
                    balvr_server_core::game_window::set_active_game_pid(Some(client_pid));
                    _game_pid_guard = Some(ActiveGamePidGuard(client_pid));
                }
                let ack = {
                    let _init = SESSION_INIT
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let is_first_active_client = {
                        let mut lc = LIFECYCLE.lock().unwrap_or_else(|error| error.into_inner());
                        match *lc {
                            CompositorLifecycle::HandingBack => {
                                return Err(io::Error::other("compositor shutting down"));
                            }
                            CompositorLifecycle::AwaitingFirstClient => {
                                *lc = CompositorLifecycle::PreWarming { clients: 1 };
                                true
                            }
                            CompositorLifecycle::Draining { was_presenting, .. } => {
                                *lc = if was_presenting {
                                    CompositorLifecycle::Presenting { clients: 1 }
                                } else {
                                    CompositorLifecycle::PreWarming { clients: 1 }
                                };
                                true
                            }
                            CompositorLifecycle::PreWarming { clients } => {
                                *lc = CompositorLifecycle::PreWarming {
                                    clients: clients + 1,
                                };
                                false
                            }
                            CompositorLifecycle::Presenting { clients } => {
                                *lc = CompositorLifecycle::Presenting {
                                    clients: clients + 1,
                                };
                                false
                            }
                        }
                    };
                    client = Some(GameClient);
                    if is_first_active_client {
                        begin_openxr_session(state);
                    }
                    let snapshot = state.lock().unwrap_or_else(|error| error.into_inner());
                    HelloAck {
                        version: protocol::PROTOCOL_VERSION,
                        adapter_luid: snapshot.luid,
                        refresh_hz: snapshot.refresh_hz,
                        eye_w: snapshot.eye_w,
                        eye_h: snapshot.eye_h,
                        eye_gaze: snapshot.game_eye_gaze,
                        face_tracking: true,
                        body_tracking: true,
                        passthrough: true,
                        offered_refresh_rates: snapshot.offered_refresh_rates.clone(),
                    }
                };
                protocol::write_packet(&mut file, HELLO_ACK, &protocol::encode_hello_ack(&ack))?;
                info!("OpenXR pipe client connected");
            }
            WAIT_FRAME => {
                if let Some(snapshot) = session_link::snapshot() {
                    apply_snapshot(state, &snapshot);
                }
                let result = {
                    let shared = state.lock().unwrap_or_else(|error| error.into_inner());
                    let period_ns = (1_000_000_000.0 / shared.refresh_hz.max(1.0)) as u64;
                    let elapsed_ns = shared
                        .snapshot_at
                        .map_or(0, |at| at.elapsed().as_nanos().min(u64::MAX as u128) as u64);
                    let next_vsync_ns =
                        project_next_vsync_ns(shared.next_vsync_ns, elapsed_ns, period_ns);
                    protocol::WaitFrameResult {
                        period_ns: period_ns.min(i64::MAX as u64) as i64,
                        latency_ns: shared.photon_ns.min(i64::MAX as u64) as i64,
                        next_vsync_ns,
                        should_render: true,
                        views: shared.views,
                    }
                };
                protocol::encode_wait_frame_result_into(result, &mut send_buf);
                protocol::write_packet(&mut file, WAIT_FRAME_RESULT, &send_buf)?;
            }
            IMAGES_SHARED => {
                let handles = protocol::decode_handles(&payload)?;
                images.register(&file, &handles)?;
                protocol::write_packet(&mut file, IMAGES_SHARED_ACK, &[])?;
            }
            IMAGES_RELEASED => {
                let handles = protocol::decode_handles(&payload)?;
                images.release(&handles);
            }
            SUBMIT => {
                let submit = protocol::decode_submit(&payload)?;
                ffi_projections.clear();
                let mut missing = false;
                for layer in &submit.projections {
                    let (Some((left, left_fence)), Some((right, right_fence))) = (
                        images.lookup(layer.left_handle),
                        images.lookup(layer.right_handle),
                    ) else {
                        missing = true;
                        break;
                    };
                    ffi_projections.push(FfiProjectionLayer {
                        left_handle: left,
                        right_handle: right,
                        left_fence_handle: left_fence,
                        left_fence_wait: layer.left_fence_wait,
                        left_fence_signal: layer.left_fence_signal,
                        right_fence_handle: right_fence,
                        right_fence_wait: layer.right_fence_wait,
                        right_fence_signal: layer.right_fence_signal,
                        left_slice: layer.left_slice,
                        right_slice: layer.right_slice,
                        left_bounds: layer.left_bounds,
                        right_bounds: layer.right_bounds,
                        layer_flags: layer.layer_flags,
                    });
                }
                ffi_quads.clear();
                if !missing {
                    for quad in &submit.quads {
                        let Some((handle, fence_handle)) = images.lookup(quad.handle) else {
                            missing = true;
                            break;
                        };
                        ffi_quads.push(FfiQuadLayer {
                            handle,
                            fence_handle,
                            fence_wait: quad.fence_wait,
                            fence_signal: quad.fence_signal,
                            slice: quad.slice,
                            bounds: quad.bounds,
                            position: [
                                quad.pose_in_head.px,
                                quad.pose_in_head.py,
                                quad.pose_in_head.pz,
                            ],
                            orientation: [
                                quad.pose_in_head.qx,
                                quad.pose_in_head.qy,
                                quad.pose_in_head.qz,
                                quad.pose_in_head.qw,
                            ],
                            size: quad.size,
                            eye_visibility: quad.eye_visibility,
                            layer_flags: quad.layer_flags,
                        });
                    }
                }
                if missing || (ffi_projections.is_empty() && ffi_quads.is_empty()) {
                    protocol::write_packet(&mut file, SUBMIT_ACK, &[0])?;
                    continue;
                }
                let timestamp_ns = submit.time_ns.max(0) as u64;
                let requested = Duration::from_nanos(timestamp_ns);
                #[cfg(debug_assertions)]
                let mut pose_queue_hit = true;
                let (head, local) = {
                    let queue = POSE_QUEUE.lock().unwrap_or_else(|error| error.into_inner());
                    queue
                        .iter()
                        .rev()
                        .find(|sample| sample.stamp == requested)
                        .map(|sample| (sample.head, sample.local))
                        .unwrap_or_else(|| {
                            #[cfg(debug_assertions)]
                            {
                                pose_queue_hit = false;
                            }
                            (
                                pose_from_msg(submit.pose),
                                queue
                                    .back()
                                    .map_or([ViewParams::DUMMY; 2], |sample| sample.local),
                            )
                        })
                };
                #[cfg(debug_assertions)]
                {
                    use balvr_common::glam::EulerRot;

                    static LAST_SUBMIT: Mutex<Option<(u64, Pose, [ViewParams; 2])>> =
                        Mutex::new(None);
                    let mut last = LAST_SUBMIT
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if !pose_queue_hit {
                        warn!(
                            "[JUMP-DIAG] compositor SUBMIT: POSE_QUEUE miss for ts={timestamp_ns}"
                        );
                    }
                    if let Some((prev_ts, prev_head, prev_local)) = *last {
                        if timestamp_ns <= prev_ts {
                            warn!(
                                "[JUMP-DIAG] compositor SUBMIT: non-monotonic ts={timestamp_ns} <= prev={prev_ts}"
                            );
                        }
                        let dt_ms = timestamp_ns.saturating_sub(prev_ts) as f64 / 1e6;
                        let jump_deg = prev_head
                            .orientation
                            .angle_between(head.orientation)
                            .to_degrees();
                        if jump_deg > 4.5 && dt_ms < 25.0 {
                            let dq =
                                (prev_head.orientation.inverse() * head.orientation).normalize();
                            let (yaw, pitch, roll) = dq.to_euler(EulerRot::YXZ);
                            warn!(
                                "[JUMP-DIAG] compositor SUBMIT: head jump {:.2} deg (pitch={:+.2} yaw={:+.2} roll={:+.2}) dt={:.2}ms ts={}",
                                jump_deg,
                                pitch.to_degrees(),
                                yaw.to_degrees(),
                                roll.to_degrees(),
                                dt_ms,
                                timestamp_ns,
                            );
                        }
                        if prev_local[0].fov != local[0].fov || prev_local[1].fov != local[1].fov {
                            warn!(
                                "[JUMP-DIAG] compositor SUBMIT: local FOV changed L={:?}->{:?} R={:?}->{:?}",
                                prev_local[0].fov, local[0].fov, prev_local[1].fov, local[1].fov
                            );
                        }
                    }
                    *last = Some((timestamp_ns, head, local));
                }
                compositor_encoder::remember_views(
                    requested,
                    local.map(|view| ViewParams {
                        pose: head * view.pose,
                        fov: view.fov,
                    }),
                );
                let ffi_eyes: [FfiEyeView; 2] = local.map(|view| FfiEyeView {
                    position: view.pose.position.to_array(),
                    orientation: view.pose.orientation.to_array(),
                    fov: [view.fov.left, view.fov.right, view.fov.up, view.fov.down],
                });
                let _encoder = ENCODER.lock().unwrap_or_else(|error| error.into_inner());
                let first_frame = {
                    let mut lc = LIFECYCLE.lock().unwrap_or_else(|error| error.into_inner());
                    match *lc {
                        CompositorLifecycle::PreWarming { clients } => {
                            *lc = CompositorLifecycle::Presenting { clients };
                            true
                        }
                        CompositorLifecycle::Draining {
                            since,
                            was_presenting: false,
                        } => {
                            *lc = CompositorLifecycle::Draining {
                                since,
                                was_presenting: true,
                            };
                            true
                        }
                        _ => false,
                    }
                };
                if first_frame {
                    set_session_active(true);
                    encoder_ffi::request_idr();
                    eprintln!("BALVR OpenXR: first frame received, taking over from SteamVR");
                }
                let ok = unsafe {
                    compositor_encoder::balvr_openxr_encoder_submit_layers(
                        ffi_projections.as_ptr(),
                        ffi_projections.len() as u32,
                        ffi_quads.as_ptr(),
                        ffi_quads.len() as u32,
                        ffi_eyes.as_ptr(),
                        timestamp_ns,
                        timestamp_ns,
                    )
                };
                if ok {
                    static LOGGED_FRAME: AtomicBool = AtomicBool::new(false);
                    if !LOGGED_FRAME.swap(true, Ordering::Relaxed) {
                        let (ls, rs) = ffi_projections
                            .first()
                            .map_or((0, 0), |l| (l.left_slice, l.right_slice));
                        eprintln!(
                            "BALVR OpenXR: accepted frame slices {ls}/{rs} layers {}/{} stamp {timestamp_ns}",
                            ffi_projections.len(),
                            ffi_quads.len(),
                        );
                    }
                }
                protocol::write_packet(&mut file, SUBMIT_ACK, &[u8::from(ok)])?;
            }
            CONTROLLERS => {
                // `xrSyncActions` usually follows `xrWaitFrame` within fractions of a millisecond;
                // reuse that snapshot instead of doing a second driver pipe round trip.
                let fresh_snapshot = state
                    .lock()
                    .ok()
                    .and_then(|shared| shared.snapshot_at)
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(1));
                let mut clear_gaze = false;
                if !fresh_snapshot {
                    if let Some(snapshot) = session_link::snapshot() {
                        apply_snapshot(state, &snapshot);
                    } else {
                        clear_gaze = true;
                    }
                }
                let mut hands = HANDS.lock().unwrap_or_else(|error| error.into_inner());
                // The last pose of a hand is still a place to draw it. A gaze from a session that
                // is gone is not where the eyes look.
                if clear_gaze {
                    hands.gaze = None;
                }
                let unpack = |motion: Option<DeviceMotion>| {
                    motion.map_or((PoseMsg::INVALID, [0.0; 3], [0.0; 3]), |motion| {
                        (
                            pose_msg(motion.pose),
                            motion.linear_velocity.to_array(),
                            motion.angular_velocity.to_array(),
                        )
                    })
                };
                let (left, left_linear_vel, left_angular_vel) = unpack(hands.left);
                let (right, right_linear_vel, right_angular_vel) = unpack(hands.right);
                let (left_aim, left_aim_linear_vel, left_aim_angular_vel) = unpack(hands.left_aim);
                let (right_aim, right_aim_linear_vel, right_aim_angular_vel) =
                    unpack(hands.right_aim);
                let (snapshot_age_ns, latency_ns) = state.lock().map_or((0, 0), |shared| {
                    let age = shared
                        .snapshot_at
                        .map_or(0, |at| u64::try_from(at.elapsed().as_nanos()).unwrap_or(0));
                    (age, shared.photon_ns)
                });
                let msg = protocol::ControllersMsg {
                    left,
                    left_linear_vel,
                    left_angular_vel,
                    right,
                    right_linear_vel,
                    right_angular_vel,
                    left_aim,
                    left_aim_linear_vel,
                    left_aim_angular_vel,
                    right_aim,
                    right_aim_linear_vel,
                    right_aim_angular_vel,
                    left_skeleton: hands.left_skeleton.map(|s| s.map(pose_msg)),
                    right_skeleton: hands.right_skeleton.map(|s| s.map(pose_msg)),
                    gaze: hands.gaze.map_or(PoseMsg::INVALID, pose_msg),
                    eyes_social: [
                        hands.gaze.map_or(PoseMsg::INVALID, pose_msg),
                        hands.gaze.map_or(PoseMsg::INVALID, pose_msg),
                    ],
                    face_fb: None,
                    face_arkit52: None,
                    face_htc_eye: None,
                    face_htc_lip: None,
                    body_joints: None,
                    body_confidence: 0.0,
                    trackers: Vec::new(),
                    play_area_bounds: None,
                    user_present: true,
                    recenter_epoch: 0,
                    buttons: hands.buttons.clone(),
                    snapshot_age_ns,
                    latency_ns,
                };
                drop(hands);
                protocol::encode_controllers_into(&msg, &mut send_buf);
                protocol::write_packet(&mut file, CONTROLLERS_RESULT, &send_buf)?;
            }
            HAPTICS => {
                let haptic = protocol::decode_haptics(&payload)?;
                send_haptics(
                    haptic.hand,
                    haptic.duration_ns.max(0) as u64,
                    haptic.frequency,
                    haptic.amplitude,
                );
                protocol::write_packet(&mut file, HAPTICS_ACK, &[1])?;
            }
            REQUEST_REFRESH_RATE => {
                let ok = if payload.len() >= 4 {
                    let rate = f32::from_le_bytes(payload[..4].try_into().unwrap());
                    if rate.is_finite() && rate > 1.0 {
                        session_link::rpc(
                            openxr_session::PacketTag::RefreshRate,
                            &rate.to_le_bytes(),
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                protocol::write_packet(&mut file, REQUEST_REFRESH_RATE_ACK, &[u8::from(ok)])?;
            }
            SHUTDOWN => break,
            _ => return Err(io::Error::other(format!("unknown ipc tag {tag}"))),
        }
    }
    Ok(())
}

fn eye_views(
    head: Pose,
    head_linear_vel: [f32; 3],
    head_angular_vel: [f32; 3],
    local: [ViewParams; 2],
    stamp_ns: u64,
) -> EyeViews {
    EyeViews {
        head: pose_msg(head),
        head_linear_vel,
        head_angular_vel,
        stamp_ns,
        eyes: local.map(|view| pose_msg(view.pose)),
        fov: local.map(|view| [view.fov.left, view.fov.right, view.fov.up, view.fov.down]),
    }
}

fn pose_msg(pose: Pose) -> PoseMsg {
    PoseMsg {
        valid: true,
        px: pose.position.x,
        py: pose.position.y,
        pz: pose.position.z,
        qx: pose.orientation.x,
        qy: pose.orientation.y,
        qz: pose.orientation.z,
        qw: pose.orientation.w,
    }
}

fn pose_from_msg(pose: PoseMsg) -> Pose {
    Pose {
        position: balvr_common::glam::Vec3::new(pose.px, pose.py, pose.pz),
        orientation: balvr_common::glam::Quat::from_xyzw(pose.qx, pose.qy, pose.qz, pose.qw),
    }
}

fn set_session_active(active: bool) {
    session_link::set_active(active);
}

fn send_haptics(hand: u8, duration_ns: u64, frequency: f32, amplitude: f32) {
    let mut payload = [0u8; 17];
    payload[0] = hand;
    payload[1..9].copy_from_slice(&duration_ns.to_le_bytes());
    payload[9..13].copy_from_slice(&frequency.to_le_bytes());
    payload[13..17].copy_from_slice(&amplitude.to_le_bytes());
    session_link::rpc(openxr_session::PacketTag::Haptics, &payload);
}

/// Projects a cached `next_vsync_ns` offset forward by `elapsed_ns`, wrapping modulo `period_ns`
/// when a snapshot ages past its VSync tick instead of clamping to `0` and dropping out of
/// closed-loop VSync steering.
fn project_next_vsync_ns(next_vsync_ns: u64, elapsed_ns: u64, period_ns: u64) -> i64 {
    if next_vsync_ns == 0 || period_ns == 0 {
        return 0;
    }
    let remaining = if elapsed_ns < next_vsync_ns {
        next_vsync_ns - elapsed_ns
    } else {
        let past = elapsed_ns - next_vsync_ns;
        period_ns - (past % period_ns)
    };
    remaining.min(i64::MAX as u64) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> EncoderKey {
        EncoderKey {
            eye_w: 1440,
            eye_h: 1584,
            emulated_w: 1440,
            emulated_h: 1584,
            refresh_hz: 90,
            codec: 1,
            h264_profile: 0,
            use_10bit: false,
            enable_hdr: false,
            encoding_gamma_bits: 1.0f32.to_bits(),
            decoder_max_level: 61,
            decoder_high_tier: true,
            decoder_max_bitrate: 0,
            foveated: None,
            foveal_inset_size: 0,
            settings_hash: 1,
        }
    }

    #[test]
    fn encoder_lifecycle_backs_off_failed_key_but_retries_new_key_immediately() {
        let now = Instant::now();
        let key = sample_key();
        let lifecycle = EncoderLifecycle::FailedBackoff {
            key,
            failed_at: now,
        };
        assert!(lifecycle.should_skip(key, now + Duration::from_millis(500)));
        assert!(!lifecycle.should_skip(key, now + ENCODER_RETRY_BACKOFF));

        let mut hdr_key = key;
        hdr_key.enable_hdr = true;
        assert!(!lifecycle.should_skip(hdr_key, now + Duration::from_millis(10)));

        let mut ten_bit_key = key;
        ten_bit_key.use_10bit = true;
        assert!(!lifecycle.should_skip(ten_bit_key, now + Duration::from_millis(10)));

        let mut preset_key = key;
        preset_key.settings_hash = 2;
        assert!(!lifecycle.should_skip(preset_key, now + Duration::from_millis(10)));
    }

    #[test]
    fn project_next_vsync_wraps_modulo_period_instead_of_clamping_to_zero() {
        let period = 11_111_111u64;
        assert_eq!(project_next_vsync_ns(0, 1_000_000, period), 0);
        assert_eq!(project_next_vsync_ns(5_000_000, 0, 0), 0);
        // Fresh snapshot before VSync tick.
        assert_eq!(
            project_next_vsync_ns(5_000_000, 2_000_000, period),
            3_000_000
        );
        // Exact boundary lands on the following tick, never 0.
        assert_eq!(
            project_next_vsync_ns(5_000_000, 5_000_000, period),
            period as i64
        );
        // Aged past VSync tick wraps cleanly onto the same phase grid.
        assert_eq!(
            project_next_vsync_ns(5_000_000, 6_000_000, period),
            (period - 1_000_000) as i64
        );
        assert_eq!(
            project_next_vsync_ns(5_000_000, 5_000_000 + 2 * period + 3_000_000, period),
            (period - 3_000_000) as i64
        );
    }
}
