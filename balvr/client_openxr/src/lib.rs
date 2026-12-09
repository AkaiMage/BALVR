mod c_api;
mod capture_button;
mod desktop_hands;
mod desktop_keyboard;
mod desktop_panel;
mod desktop_stream;
mod extra_extensions;
mod frame_pairing;
mod graphics;
mod interaction;
mod lobby;
mod passthrough;
mod passthrough_shapes;
mod pc_launcher;
mod pico_color;
mod quick_menu;
mod stream;
mod toast_banner;
mod wrist_watch;

use crate::{
    desktop_stream::{DesktopFrame, DesktopStreamContext},
    graphics::ProjectionLayerBuilder,
    stream::ParsedStreamConfig,
};
use balvr_client_core::{ClientCapabilities, ClientCoreContext, ClientCoreEvent};
use balvr_common::{
    Fov, HAND_LEFT_ID, HAND_RIGHT_ID, Pose, debug, error,
    glam::{Quat, UVec2, Vec3},
    info,
    parking_lot::RwLock,
    warn,
};
use balvr_graphics::GraphicsContext;
use balvr_packets::{ClientStreamConfig, DesktopPlayerState, DesktopShowSource, DesktopStreams};
use balvr_session::{BodyTrackingBDConfig, BodyTrackingSourcesConfig, CodecType, PerformanceLevel};
use balvr_system_info::Platform;
use extra_extensions::{
    BD_MOTION_TRACKING_EXTENSION_NAME, META_BODY_TRACKING_FIDELITY_EXTENSION_NAME,
    PICO_CONFIGURATION_EXTENSION_NAME,
};
use interaction::{InteractionContext, InteractionSourcesConfig};
use lobby::Lobby;
use openxr as xr;
use passthrough::PassthroughLayer;
use std::{
    ffi::CStr,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use stream::StreamContext;

/// How long a stream that wants passthrough waits before asking again after a failed creation.
const PASSTHROUGH_RETRY: Duration = Duration::from_secs(1);

/// RAII wrapper for a restartable background thread paired with its stop flag.
/// A thread that exceeds the join timeout keeps its own old `Arc<RelaxedAtomic>` (already `false`),
/// so restarting never accidentally re-enables a detached thread.
pub(crate) struct ManagedThread {
    name: &'static str,
    running: Arc<balvr_common::RelaxedAtomic>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ManagedThread {
    pub(crate) fn new(name: &'static str) -> Self {
        Self {
            name,
            running: Arc::new(balvr_common::RelaxedAtomic::new(false)),
            handle: None,
        }
    }

    pub(crate) fn stop(&mut self) {
        self.running.set(false);
        if let Some(handle) = self.handle.take() {
            balvr_common::join_or_detach(handle, Duration::from_millis(500), self.name);
        }
    }

    pub(crate) fn restart(
        &mut self,
        f: impl FnOnce(Arc<balvr_common::RelaxedAtomic>) + Send + 'static,
    ) {
        self.stop();
        let running = Arc::new(balvr_common::RelaxedAtomic::new(true));
        self.running = Arc::clone(&running);
        self.handle = Some(thread::spawn(move || f(running)));
    }
}

impl Drop for ManagedThread {
    fn drop(&mut self) {
        self.stop();
    }
}
/// A gap this long between frames can make Pico tear its passthrough down.
const PASSTHROUGH_STALL: Duration = Duration::from_millis(500);
/// Frames to wait after a stall before creating the passthrough layer again.
const PASSTHROUGH_RECREATE_FRAMES: u32 = 3;

fn from_xr_vec3(v: xr::Vector3f) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

fn to_xr_vec3(v: Vec3) -> xr::Vector3f {
    xr::Vector3f {
        x: v.x,
        y: v.y,
        z: v.z,
    }
}

fn from_xr_quat(q: xr::Quaternionf) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

fn to_xr_quat(q: Quat) -> xr::Quaternionf {
    xr::Quaternionf {
        x: q.x,
        y: q.y,
        z: q.z,
        w: q.w,
    }
}

fn from_xr_pose(p: xr::Posef) -> Pose {
    Pose {
        orientation: from_xr_quat(p.orientation),
        position: from_xr_vec3(p.position),
    }
}

fn to_xr_pose(p: Pose) -> xr::Posef {
    xr::Posef {
        orientation: to_xr_quat(p.orientation),
        position: to_xr_vec3(p.position),
    }
}

fn from_xr_fov(f: xr::Fovf) -> Fov {
    Fov {
        left: f.angle_left,
        right: f.angle_right,
        up: f.angle_up,
        down: f.angle_down,
    }
}

fn to_xr_fov(f: Fov) -> xr::Fovf {
    xr::Fovf {
        angle_left: f.left,
        angle_right: f.right,
        angle_up: f.up,
        angle_down: f.down,
    }
}

fn from_xr_time(timestamp: xr::Time) -> Duration {
    Duration::from_nanos(timestamp.as_nanos() as _)
}

fn to_xr_time(timestamp: Duration) -> xr::Time {
    xr::Time::from_nanos(timestamp.as_nanos() as _)
}

fn to_perf_settings_level(level: PerformanceLevel) -> xr::PerfSettingsLevelEXT {
    match level {
        PerformanceLevel::PowerSavings => xr::PerfSettingsLevelEXT::POWER_SAVINGS,
        PerformanceLevel::SustainedLow => xr::PerfSettingsLevelEXT::SUSTAINED_LOW,
        PerformanceLevel::SustainedHigh => xr::PerfSettingsLevelEXT::SUSTAINED_HIGH,
        PerformanceLevel::Boost => xr::PerfSettingsLevelEXT::BOOST,
    }
}

fn set_performance_level(
    xr_instance: &xr::Instance,
    xr_session: &xr::Session<xr::Vulkan>,
    domain: xr::PerfSettingsDomainEXT,
    level: PerformanceLevel,
) {
    if let Some(performance_settings) = xr_instance.exts().ext_performance_settings {
        unsafe {
            (performance_settings.perf_settings_set_performance_level)(
                xr_session.as_raw(),
                domain,
                to_perf_settings_level(level),
            );
        }
    }
}

/// Use the frame timestamp only when it round-trips to a positive XrTime near
/// the runtime's predicted display time. Otherwise the runtime's own time is
/// the one it will accept.
fn composition_time(presentation: Duration, predicted: xr::Time) -> xr::Time {
    let predicted_ns = predicted.as_nanos();
    let Ok(presentation_ns) = i64::try_from(presentation.as_nanos()) else {
        return predicted;
    };
    if predicted_ns > 0
        && presentation_ns > 0
        && (presentation_ns - predicted_ns).abs() <= 500_000_000
    {
        xr::Time::from_nanos(presentation_ns)
    } else {
        predicted
    }
}

fn submit_frame(
    frame_stream: &mut xr::FrameStream<xr::Vulkan>,
    display_time: xr::Time,
    predicted_time: xr::Time,
    layers: &[&xr::CompositionLayerBase<xr::Vulkan>],
    allow_empty_retry: bool,
) {
    let display_time = if display_time.as_nanos() > 0 {
        display_time
    } else {
        predicted_time
    };
    if let Err(error) = frame_stream.end(display_time, xr::EnvironmentBlendMode::OPAQUE, layers) {
        error!("End frame failed: {error}, time: {display_time:?}");
        let retry_time = if predicted_time.as_nanos() > 0 {
            predicted_time
        } else {
            display_time
        };
        // Same layers, at the runtime's predicted time. An empty retry is a
        // black frame, so it is only the last attempt.
        if let Err(error) = frame_stream.end(retry_time, xr::EnvironmentBlendMode::OPAQUE, layers) {
            error!("End frame retry failed: {error}, time: {retry_time:?}");
            if allow_empty_retry
                && let Err(error) =
                    frame_stream.end(retry_time, xr::EnvironmentBlendMode::OPAQUE, &[])
            {
                error!("End frame with no layers failed: {error}");
            }
        }
    }
}

/// OpenXR session run/pause lifecycle inside the render loop.
#[derive(Clone, Copy)]
enum SessionState {
    WaitingReady,
    Running,
    Paused { stopped_at: Instant },
    PausedIdle,
}

impl SessionState {
    fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// Desktop stream events that arrived before a `DesktopStreamContext` (either Desktop mode or the
/// in-VR desktop overlay) existed to receive them.
#[derive(Default)]
struct PendingDesktopEvents {
    streams: Option<DesktopStreams>,
    shows: Vec<DesktopShowSource>,
    player_states: Option<Vec<DesktopPlayerState>>,
    decoder_configs: Vec<(u8, CodecType, Vec<u8>)>,
}

impl PendingDesktopEvents {
    fn clear(&mut self) {
        self.streams = None;
        self.shows.clear();
        self.player_states = None;
        self.decoder_configs.clear();
    }

    fn push_decoder_config(&mut self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        self.decoder_configs
            .retain(|(pending, _, _)| *pending != stream);
        self.decoder_configs.push((stream, codec, config_nal));
    }

    fn drain_into(&mut self, desktop: &mut DesktopStreamContext) {
        if let Some(streams) = self.streams.take() {
            desktop.set_streams(streams);
        }
        for show in self.shows.drain(..) {
            desktop.show_source(show);
        }
        if let Some(states) = self.player_states.take() {
            desktop.set_player_states(states);
        }
        for (stream, codec, config_nal) in self.decoder_configs.drain(..) {
            desktop.maybe_initialize_decoder(stream, codec, config_nal);
        }
    }
}

const VR_OVERLAY_INIT_RETRY: Duration = Duration::from_secs(2);
const VR_OVERLAY_MAX_INIT_ATTEMPTS: u8 = 5;
const VR_OVERLAY_REFRESH_RATE_HZ: f32 = 60.0;

/// Explicit lifecycle for the lazy in-VR desktop overlay host so init failures back off
/// instead of retrying Vulkan/OpenXR allocations every display frame.
enum VrOverlayState {
    Uninitialized,
    Ready(Box<DesktopStreamContext>),
    RetryBackoff { retry_at: Instant, attempts: u8 },
    Unavailable,
}

impl VrOverlayState {
    fn as_ref(&self) -> Option<&DesktopStreamContext> {
        match self {
            Self::Ready(ctx) => Some(ctx),
            Self::Uninitialized | Self::RetryBackoff { .. } | Self::Unavailable => None,
        }
    }

    fn as_mut(&mut self) -> Option<&mut DesktopStreamContext> {
        match self {
            Self::Ready(ctx) => Some(ctx),
            Self::Uninitialized | Self::RetryBackoff { .. } | Self::Unavailable => None,
        }
    }

    fn ensure_initialized(
        &mut self,
        now: Instant,
        force: bool,
        create: impl FnOnce() -> balvr_common::anyhow::Result<DesktopStreamContext>,
    ) -> Option<&mut DesktopStreamContext> {
        match *self {
            Self::Ready(_) => return self.as_mut(),
            Self::Unavailable => return None,
            Self::RetryBackoff { retry_at, .. } if !force && now < retry_at => return None,
            Self::Uninitialized | Self::RetryBackoff { .. } => {}
        }
        let next_attempts = match *self {
            Self::RetryBackoff { attempts, .. } => attempts.saturating_add(1),
            _ => 1,
        };
        match create() {
            Ok(ctx) => {
                *self = Self::Ready(Box::new(ctx));
                self.as_mut()
            }
            Err(error) => {
                if next_attempts >= VR_OVERLAY_MAX_INIT_ATTEMPTS {
                    error!(
                        "Failed to initialize VR overlay host after {next_attempts} attempts; disabling for this session: {error:#}"
                    );
                    *self = Self::Unavailable;
                } else {
                    error!(
                        "Failed to initialize VR overlay host (attempt {next_attempts}/{VR_OVERLAY_MAX_INIT_ATTEMPTS}): {error:#}"
                    );
                    *self = Self::RetryBackoff {
                        retry_at: now + VR_OVERLAY_INIT_RETRY,
                        attempts: next_attempts,
                    };
                }
                None
            }
        }
    }
}

/// The running stream: a VR game view (with its optional in-VR desktop overlay) or a desktop session.
enum ActiveStream {
    Vr {
        stream: StreamContext,
        overlay: VrOverlayState,
    },
    Desktop(DesktopStreamContext),
}

impl ActiveStream {
    fn update_reference_space(&mut self) {
        match self {
            Self::Vr { stream, .. } => stream.update_reference_space(),
            Self::Desktop(desktop) => desktop.update_reference_space(),
        }
    }

    fn set_refresh_rate(&mut self, refresh_rate: f32) {
        match self {
            Self::Vr { stream, .. } => stream.set_refresh_rate(refresh_rate),
            Self::Desktop(desktop) => desktop.set_refresh_rate(refresh_rate),
        }
    }

    /// Desktop panels float in the room, which the passthrough layer shows around them
    /// (unless Desktop Dark Room is active with both flashlights off).
    fn wants_passthrough_layer(&self) -> bool {
        match self {
            Self::Vr { stream, overlay } => {
                stream.wants_passthrough_layer()
                    || overlay
                        .as_ref()
                        .is_some_and(DesktopStreamContext::has_active_passthrough_cutout)
            }
            Self::Desktop(desktop) => desktop.wants_passthrough_layer(),
        }
    }

    fn desktop_host(&self) -> Option<&DesktopStreamContext> {
        match self {
            Self::Vr { overlay, .. } => overlay.as_ref(),
            Self::Desktop(desktop) => Some(desktop),
        }
    }

    fn desktop_host_mut(&mut self) -> Option<&mut DesktopStreamContext> {
        match self {
            Self::Vr { overlay, .. } => overlay.as_mut(),
            Self::Desktop(desktop) => Some(desktop),
        }
    }
}

/// The layers one frame submits after the passthrough layer.
enum FrameLayers<'a, 'b> {
    Projection(
        ProjectionLayerBuilder<'a>,
        Option<[xr::CompositionLayerQuad<'a, xr::Vulkan>; 2]>,
        Option<DesktopFrame<'b>>,
    ),
    Desktop(DesktopFrame<'a>),
}

/// Explicit lifecycle for the OpenXR passthrough layer, including unsupported runtimes,
/// stall-recovery recreation, owned stall timestamps, and retry backoff.
enum PassthroughState<'a> {
    Unsupported,
    Off,
    RetryBackoff {
        retry_at: Instant,
    },
    Active {
        layer: PassthroughLayer<'a>,
        last_frame_began: Option<Instant>,
    },
    PendingRecreate {
        layer: PassthroughLayer<'a>,
        frames_left: u32,
    },
}

impl<'a> PassthroughState<'a> {
    fn new(xr_session: &xr::Session<xr::Vulkan>) -> Self {
        if PassthroughLayer::supported(xr_session) {
            Self::Off
        } else {
            Self::Unsupported
        }
    }

    fn on_session_stop(&mut self) {
        if !matches!(*self, Self::Unsupported) {
            *self = Self::Off;
        }
    }

    fn clear(&mut self) {
        self.on_session_stop();
    }

    fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. } | Self::PendingRecreate { .. })
    }

    fn layer(&self) -> Option<&xr::CompositionLayerBase<'a, xr::Vulkan>> {
        match self {
            Self::Active { layer, .. } | Self::PendingRecreate { layer, .. } => Some(layer),
            Self::Unsupported | Self::Off | Self::RetryBackoff { .. } => None,
        }
    }

    fn try_create(
        &mut self,
        xr_session: &'a xr::Session<xr::Vulkan>,
        platform: Platform,
        now: Instant,
    ) {
        if matches!(*self, Self::Unsupported) {
            return;
        }
        // Drop any old layer first: runtimes keep one passthrough at a time.
        *self = Self::Off;
        *self = match create_passthrough_layer(xr_session, platform) {
            Some(layer) => Self::Active {
                layer,
                last_frame_began: None,
            },
            None => Self::RetryBackoff {
                retry_at: now + PASSTHROUGH_RETRY,
            },
        };
    }

    fn sync(&mut self, xr_session: &'a xr::Session<xr::Vulkan>, platform: Platform, want: bool) {
        if matches!(*self, Self::Unsupported) {
            return;
        }
        if !want {
            *self = Self::Off;
            return;
        }
        let now = Instant::now();
        match *self {
            Self::Off => self.try_create(xr_session, platform, now),
            Self::RetryBackoff { retry_at } if now >= retry_at => {
                self.try_create(xr_session, platform, now);
            }
            Self::RetryBackoff { .. }
            | Self::Active { .. }
            | Self::PendingRecreate { .. }
            | Self::Unsupported => {}
        }
    }

    fn recreate_if_active(&mut self, xr_session: &'a xr::Session<xr::Vulkan>, platform: Platform) {
        if self.is_active() {
            self.try_create(xr_session, platform, Instant::now());
        }
    }

    fn on_frame_begin(
        &mut self,
        xr_session: &'a xr::Session<xr::Vulkan>,
        platform: Platform,
        now: Instant,
        want: bool,
    ) {
        if matches!(*self, Self::Unsupported) {
            return;
        }
        if !want {
            *self = Self::Off;
            return;
        }
        match self {
            Self::Off => self.try_create(xr_session, platform, now),
            Self::RetryBackoff { retry_at } => {
                if now >= *retry_at {
                    self.try_create(xr_session, platform, now);
                }
            }
            Self::Active {
                last_frame_began, ..
            } => {
                if let Some(last) = *last_frame_began
                    && now.saturating_duration_since(last) > PASSTHROUGH_STALL
                {
                    warn!(
                        "No frame for {} ms; recreating the passthrough layer",
                        now.saturating_duration_since(last).as_millis()
                    );
                    if let Self::Active { layer, .. } = std::mem::replace(self, Self::Off) {
                        *self = Self::PendingRecreate {
                            layer,
                            frames_left: PASSTHROUGH_RECREATE_FRAMES,
                        };
                    }
                } else {
                    *last_frame_began = Some(now);
                }
            }
            Self::PendingRecreate { frames_left: 0, .. } => {
                self.try_create(xr_session, platform, now);
            }
            Self::PendingRecreate { frames_left, .. } => {
                *frames_left -= 1;
            }
            Self::Unsupported => {}
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn try_start_stream<'a>(
    core_context: &Arc<ClientCoreContext>,
    xr_session: &'a xr::Session<xr::Vulkan>,
    graphics_context: &Rc<GraphicsContext>,
    interaction_context: &Arc<RwLock<InteractionContext>>,
    shared_panel: &Arc<balvr_common::parking_lot::Mutex<desktop_panel::DesktopPanel>>,
    shared_passthrough_shapes: &Arc<
        balvr_common::parking_lot::Mutex<passthrough_shapes::PassthroughShapes>,
    >,
    config: Box<ClientStreamConfig>,
    stream_context: &mut Option<ActiveStream>,
    passthrough: &mut PassthroughState<'a>,
    platform: Platform,
    headset_is_worn: bool,
    default_view_resolution: UVec2,
    max_view_resolution: UVec2,
) {
    let started = match *config {
        ClientStreamConfig::Vr(config) => StreamContext::new(
            Arc::clone(core_context),
            xr_session.clone(),
            Rc::clone(graphics_context),
            Arc::clone(interaction_context),
            ParsedStreamConfig::new(&config),
            max_view_resolution,
        )
        .map(|context| {
            if !context.uses_passthrough() {
                passthrough.clear();
            }
            ActiveStream::Vr {
                stream: context,
                overlay: VrOverlayState::Uninitialized,
            }
        }),
        ClientStreamConfig::Desktop(config) => DesktopStreamContext::new(
            Arc::clone(core_context),
            xr_session.clone(),
            Rc::clone(graphics_context),
            Arc::clone(interaction_context),
            Arc::clone(shared_panel),
            Arc::clone(shared_passthrough_shapes),
            &config,
            default_view_resolution,
            max_view_resolution,
        )
        .map(|context| {
            passthrough.sync(xr_session, platform, context.wants_passthrough_layer());
            ActiveStream::Desktop(context)
        }),
    };
    match started {
        Ok(context) => {
            *stream_context = Some(context);
            core_context.send_proximity_state(headset_is_worn);
        }
        Err(error) => {
            error!("Failed to start the stream: {error}");
        }
    }
}

fn default_view() -> xr::View {
    xr::View {
        pose: xr::Posef {
            orientation: xr::Quaternionf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            position: xr::Vector3f::default(),
        },
        fov: xr::Fovf {
            angle_left: -1.0,
            angle_right: 1.0,
            angle_up: 1.0,
            angle_down: -1.0,
        },
    }
}

/// Set when this activity is destroyed. Headset sleep loses the OpenXR
/// instance without destroying the activity, so the flag stays false and the
/// render thread creates a new instance. Quest keeps the process after close,
/// so each `android_main` clears the flag from the previous activity.
static APP_QUITTING: AtomicBool = AtomicBool::new(false);

/// False while the activity is paused or stopped. Headset sleep pauses the
/// activity before the runtime can accept a new instance.
static ACTIVITY_RESUMED: AtomicBool = AtomicBool::new(true);

/// `Some(true)` means the instance is gone. `Some(false)` means only the session is.
fn openxr_loss(error: xr::sys::Result) -> Option<bool> {
    match error {
        xr::sys::Result::ERROR_INSTANCE_LOST | xr::sys::Result::ERROR_RUNTIME_UNAVAILABLE => {
            Some(true)
        }
        xr::sys::Result::ERROR_SESSION_LOST => Some(false),
        _ => None,
    }
}

fn stop_xr_session(
    xr_session: &xr::Session<xr::Vulkan>,
    session_state: &mut SessionState,
    passthrough_layer: &mut PassthroughState<'_>,
    core_context: &ClientCoreContext,
    disconnect: bool,
) {
    if !session_state.is_running() {
        if disconnect {
            core_context.request_idle();
            *session_state = SessionState::PausedIdle;
        }
        return;
    }
    *session_state = if disconnect {
        SessionState::PausedIdle
    } else {
        SessionState::Paused {
            stopped_at: Instant::now(),
        }
    };
    passthrough_layer.on_session_stop();
    // xrEndSession is only valid in STOPPING. Instance loss often skips that
    // state; a failed end is followed by destroying the session.
    if disconnect {
        core_context.request_idle();
    } else {
        core_context.set_video_paused(true);
    }
    if let Err(error) = xr_session.end() {
        error!("End session failed: {error}");
    }
}

// This exists to circumvent dead-code analysis
fn create_session(
    xr_instance: &xr::Instance,
    xr_system: xr::SystemId,
    graphics_context: &GraphicsContext,
) -> xr::Result<(
    xr::Session<xr::Vulkan>,
    xr::FrameWaiter,
    xr::FrameStream<xr::Vulkan>,
)> {
    #[allow(unreachable_code)]
    unsafe {
        xr_instance.create_session(xr_system, &graphics::session_create_info(graphics_context))
    }
}

pub fn entry_point() {
    balvr_client_core::init_logging();

    const LEGACY_OPENXR_VERSION: xr::Version = xr::Version::new(1, 0, 34);
    const CURRENT_OPENXR_VERSION: xr::Version = xr::Version::new(1, 1, 36);

    // Using a provisional platform, before we can get the runtime info
    let (loader_suffix, openxr_version) = match balvr_system_info::platform(None, None) {
        Platform::Quest1 => ("_quest1", LEGACY_OPENXR_VERSION),
        Platform::PicoNeo3
        | Platform::PicoG3
        | Platform::Pico4
        | Platform::Pico4Pro
        | Platform::Pico4Enterprise => ("_pico_old", LEGACY_OPENXR_VERSION),
        p if p.is_vive() => ("", LEGACY_OPENXR_VERSION),
        p if p.is_yvr() => ("_yvr", LEGACY_OPENXR_VERSION),
        _ => ("", CURRENT_OPENXR_VERSION),
    };
    let xr_entry = unsafe {
        xr::Entry::load_from(Path::new(&format!("libopenxr_loader{loader_suffix}.so"))).unwrap()
    };

    #[cfg(target_os = "android")]
    xr_entry.initialize_android_loader().unwrap();

    let available_exts = xr_entry.enumerate_extensions().unwrap();
    info!(
        "OpenXR available extensions: {:#?}",
        available_exts
            .names()
            .iter()
            .map(|s| CStr::from_bytes_with_nul(s).unwrap().to_str().unwrap())
            .collect::<Vec<_>>()
    );

    assert!(
        available_exts.khr_vulkan_enable2 || available_exts.khr_vulkan_enable,
        "OpenXR runtime supports neither XR_KHR_vulkan_enable2 nor XR_KHR_vulkan_enable"
    );

    let mut selected_exts = xr::ExtensionSet::default();
    selected_exts.bd_body_tracking = true;
    selected_exts.bd_controller_interaction = true;
    selected_exts.bd_facial_simulation = true;
    selected_exts.ext_eye_gaze_interaction = true;
    selected_exts.ext_hand_tracking = true;
    selected_exts.ext_local_floor = true;
    selected_exts.ext_performance_settings = true;
    selected_exts.ext_user_presence = true;
    selected_exts.fb_body_tracking = true;
    selected_exts.fb_color_space = true;
    selected_exts.fb_composition_layer_settings = true;
    selected_exts.fb_display_refresh_rate = true;
    selected_exts.fb_eye_tracking_social = true;
    selected_exts.fb_face_tracking2 = true;
    selected_exts.fb_foveation = true;
    selected_exts.fb_foveation_configuration = true;
    selected_exts.fb_foveation_vulkan = true;
    selected_exts.fb_passthrough = true;
    selected_exts.fb_swapchain_update_state = true;
    selected_exts.fb_swapchain_update_state_vulkan = true;
    selected_exts.meta_foveation_eye_tracked = true;
    selected_exts.htc_facial_tracking = true;
    selected_exts.htc_passthrough = true;
    selected_exts.htc_vive_focus3_controller_interaction = true;
    #[cfg(target_os = "android")]
    {
        selected_exts.khr_android_create_instance = true;
    }
    selected_exts.khr_composition_layer_cylinder = true;
    selected_exts.khr_convert_timespec_time = true;
    if available_exts.khr_vulkan_enable2 {
        selected_exts.khr_vulkan_enable2 = true;
    } else {
        selected_exts.khr_vulkan_enable = true;
    }
    selected_exts.meta_body_tracking_full_body = true;
    selected_exts.meta_simultaneous_hands_and_controllers = true;
    selected_exts.meta_detached_controllers = true;
    selected_exts.other = [
        META_BODY_TRACKING_FIDELITY_EXTENSION_NAME,
        BD_MOTION_TRACKING_EXTENSION_NAME,
        PICO_CONFIGURATION_EXTENSION_NAME,
    ]
    .into_iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();

    selected_exts = selected_exts.intersection(&available_exts);

    let available_layers = xr_entry.enumerate_layers().unwrap();
    info!("OpenXR available layers: {available_layers:#?}");

    let other_exts = selected_exts
        .other
        .iter()
        .map(|vec| {
            CStr::from_bytes_with_nul(vec)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();

    let mut last_lobby_message = String::new();

    let application_info = xr::ApplicationInfo {
        application_name: "BALVR Client",
        application_version: 0,
        engine_name: "BALVR",
        engine_version: 0,
        api_version: openxr_version,
    };

    // Sleeping the headset destroys the instance and pauses the activity.
    // Leaving this function without the activity being destroyed used to
    // finish the process's VR session and drop the user in the home environment.
    loop {
        if APP_QUITTING.load(Ordering::Relaxed) {
            break;
        }
        if !ACTIVITY_RESUMED.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let xr_instance = match xr_entry.create_instance(&application_info, &selected_exts, &[]) {
            Ok(instance) => instance,
            Err(error) => {
                error!("OpenXR instance creation failed: {error}");
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        info!("OpenXR instance created");

        let platform = balvr_system_info::platform(
            xr_instance
                .properties()
                .ok()
                .map(|s| s.runtime_name.to_owned()),
            xr_instance
                .properties()
                .ok()
                .map(|s| s.runtime_version.into_raw()),
        );

        let mut graphics_context: Option<Rc<GraphicsContext>> = None;

        loop {
            if APP_QUITTING.load(Ordering::Relaxed) {
                break;
            }

            let xr_system = match xr_instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY) {
                Ok(system) => system,
                Err(error) => {
                    error!("OpenXR system query failed: {error}");
                    break;
                }
            };

            if graphics_context.is_none() {
                match graphics::create_graphics_context(&xr_instance, xr_system) {
                    Ok(ctx) => {
                        if let Some(path) = balvr_client_core::pipeline_cache_path() {
                            ctx.load_pipeline_cache(path);
                        }
                        graphics_context = Some(Rc::new(ctx));
                    }
                    Err(error) => {
                        error!("Vulkan graphics context creation failed: {error}");
                        break;
                    }
                }
            }
            let graphics_context = Rc::clone(graphics_context.as_ref().unwrap());

            let (xr_session, mut xr_frame_waiter, mut xr_frame_stream) =
                match create_session(&xr_instance, xr_system, &graphics_context) {
                    Ok(session) => session,
                    Err(error) => {
                        error!("OpenXR session creation failed: {error}");
                        thread::sleep(Duration::from_millis(500));
                        if openxr_loss(error) == Some(true) {
                            break;
                        }
                        continue;
                    }
                };
            info!("OpenXR session created");
            if platform.is_pico() {
                block_system_capture();
            }

            let views_config = match xr_instance.enumerate_view_configuration_views(
                xr_system,
                xr::ViewConfigurationType::PRIMARY_STEREO,
            ) {
                Ok(views) if views.len() == 2 => views,
                Ok(views) => {
                    error!("OpenXR reported {} views; expected 2", views.len());
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                Err(error) => {
                    error!("OpenXR view configuration failed: {error}");
                    break;
                }
            };

            let default_view_resolution = UVec2::new(
                views_config[0].recommended_image_rect_width,
                views_config[0].recommended_image_rect_height,
            );

            let max_view_resolution = UVec2::new(
                views_config[0].max_image_rect_width,
                views_config[0].max_image_rect_height,
            );

            let refresh_rates = if selected_exts.fb_display_refresh_rate {
                match xr_session.enumerate_display_refresh_rates() {
                    Ok(rates) if !rates.is_empty() => rates,
                    Ok(_) => vec![90.0],
                    Err(error) => {
                        error!("Failed to enumerate display refresh rates: {error}");
                        vec![90.0]
                    }
                }
            } else {
                vec![90.0]
            };

            if selected_exts.fb_color_space
                && let Err(error) = xr_session.set_color_space(xr::ColorSpaceFB::REC709)
            {
                error!("Failed to set color space: {error}");
            }

            let capabilities = ClientCapabilities {
                platform,
                default_view_resolution,
                max_view_resolution,
                refresh_rates,
                foveated_encoding: platform != Platform::Unknown,
                encoder_high_profile: platform != Platform::Unknown,
                encoder_10_bits: platform != Platform::Unknown,
                encoder_av1: matches!(
                    platform,
                    Platform::Quest3 | Platform::Quest3S | Platform::Pico4Ultra
                ),
                prefer_10bit: false,
                preferred_encoding_gamma: 1.0,
                prefer_hdr: false,
            };

            let permissions = {
                #[cfg(not(target_os = "android"))]
                {
                    vec![]
                }
                #[cfg(target_os = "android")]
                {
                    let mut permissions = vec![];

                    // Eye-tracking permission is needed for gaze input in InteractionContext.
                    if extra_extensions::supports_eye_gaze_interaction(&xr_session, xr_system) {
                        match platform {
                            Platform::QuestPro => {
                                permissions.push("com.oculus.permission.EYE_TRACKING");
                            }
                            Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise => {
                                permissions.push("com.picovr.permission.EYE_TRACKING");
                            }
                            _ => {}
                        }
                    }

                    permissions
                }
            };

            // Register shared OpenXR Vulkan device handles (dedicated 2nd queue) so PyroWave can
            // decode on the same VkDevice; cleared automatically when this session scope exits.
            struct SharedPyroVkGuard;
            impl Drop for SharedPyroVkGuard {
                fn drop(&mut self) {
                    balvr_client_core::video_decoder::set_shared_vulkan_for_pyro(None);
                }
            }
            balvr_client_core::video_decoder::set_shared_vulkan_for_pyro(
                graphics_context.shared_vulkan_for_pyro(),
            );
            let _shared_pyro_vk_guard = SharedPyroVkGuard;

            let core_context = Arc::new(ClientCoreContext::new(capabilities, permissions));

            let interaction_context = Arc::new(RwLock::new(InteractionContext::new(
                xr_session.clone(),
                other_exts.clone(),
                xr_system,
                platform,
            )));

            let mut lobby = Lobby::new(
                xr_session.clone(),
                Rc::clone(&graphics_context),
                Arc::clone(&interaction_context),
                platform,
                UVec2::min(default_view_resolution * 2, max_view_resolution),
                &last_lobby_message,
            );

            // For Meta/Quest enabling body tracking would disable multimodal input
            let lobby_body_tracking_config = if platform.is_pico() {
                Some(BodyTrackingSourcesConfig {
                    bd: BodyTrackingBDConfig::BodyTracking {
                        high_accuracy: true,
                        prompt_calibration_on_start: false,
                    },
                    meta: Default::default(),
                })
            } else {
                None
            };
            let lobby_interaction_sources = InteractionSourcesConfig {
                face_tracking: None,
                eye_tracking: false,
                body_tracking: lobby_body_tracking_config,
                prefers_multimodal_input: true,
            };
            interaction_context
                .write()
                .select_sources(&lobby_interaction_sources);

            let mut session_state = SessionState::WaitingReady;
            let mut stream_context = None::<ActiveStream>;
            // Shared across Desktop Mode and VR Overlay Mode so panel positions, sizes, pins,
            // anchors, and look settings persist seamlessly across Desktop <-> VR transitions.
            let shared_desktop_panel = Arc::new(balvr_common::parking_lot::Mutex::new(
                desktop_panel::DesktopPanel::new(16.0 / 9.0),
            ));
            let shared_passthrough_shapes = Arc::new(balvr_common::parking_lot::Mutex::new(
                passthrough_shapes::PassthroughShapes::new(
                    pico_color::app_files_dir().map(|dir| format!("{dir}/passthrough_shapes.json")),
                ),
            ));
            let mut passthrough_layer = PassthroughState::new(&xr_session);
            let mut configured_gpu_perf_level = None::<PerformanceLevel>;
            let mut passthrough_gpu_boosted = false;
            // Applied once the session is running. Creating swapchains while the
            // session is stopped fails, and a config that arrives before the stream
            // exists used to be dropped, leaving the stream cleared to black.
            let mut pending_stream_config = None::<Box<ClientStreamConfig>>;
            let mut pending_decoder_config = None::<(CodecType, Vec<u8>)>;
            let mut pending_desktop = PendingDesktopEvents::default();

            const SESSION_PAUSE_DISCONNECT_TIMEOUT: Duration = Duration::from_secs(60);
            let mut event_storage = xr::EventDataBuffer::new();
            let mut headset_is_worn = true;
            let mut instance_lost = false;
            'render_loop: loop {
                if APP_QUITTING.load(Ordering::Relaxed) {
                    stop_xr_session(
                        &xr_session,
                        &mut session_state,
                        &mut passthrough_layer,
                        &core_context,
                        true,
                    );
                    break;
                }
                loop {
                    let event = match xr_instance.poll_event(&mut event_storage) {
                        Ok(Some(event)) => event,
                        Ok(None) => break,
                        Err(error) => {
                            error!("OpenXR event poll failed: {error}");
                            if let Some(lost_instance) = openxr_loss(error) {
                                stop_xr_session(
                                    &xr_session,
                                    &mut session_state,
                                    &mut passthrough_layer,
                                    &core_context,
                                    true,
                                );
                                instance_lost = lost_instance;
                                break 'render_loop;
                            }
                            break;
                        }
                    };
                    match event {
                        xr::Event::EventsLost(event) => {
                            error!("OpenXR: lost {} events!", event.lost_event_count());
                        }
                        xr::Event::InstanceLossPending(_) => {
                            info!(
                                "OpenXR instance is shutting down; it will be recreated when the runtime returns"
                            );
                            stop_xr_session(
                                &xr_session,
                                &mut session_state,
                                &mut passthrough_layer,
                                &core_context,
                                true,
                            );
                            instance_lost = true;
                            break 'render_loop;
                        }
                        xr::Event::SessionStateChanged(event) => match event.state() {
                            xr::SessionState::READY => {
                                match xr_session.begin(xr::ViewConfigurationType::PRIMARY_STEREO) {
                                    Ok(_) => {
                                        core_context.resume();
                                        core_context.set_video_paused(false);
                                        let want_passthrough = stream_context.as_ref().map_or(
                                            lobby.wants_passthrough(),
                                            ActiveStream::wants_passthrough_layer,
                                        );
                                        passthrough_layer.sync(
                                            &xr_session,
                                            platform,
                                            want_passthrough,
                                        );
                                        session_state = SessionState::Running;
                                    }
                                    Err(error) => {
                                        error!("Begin session failed: {error}");
                                        if let Some(lost_instance) = openxr_loss(error) {
                                            instance_lost = lost_instance;
                                            break 'render_loop;
                                        }
                                    }
                                }
                            }
                            xr::SessionState::FOCUSED => {
                                #[cfg(target_os = "android")]
                                pico_color::set_activity_resumed(true);
                            }
                            xr::SessionState::STOPPING => {
                                #[cfg(target_os = "android")]
                                pico_color::set_activity_resumed(false);
                                // Keep the network stream and decoders alive across short pauses
                                // (e.g. double-tap system passthrough) so returning to READY
                                // resumes on the next vsync without reconnecting. If the headset
                                // stays stopped past SESSION_PAUSE_DISCONNECT_TIMEOUT, the loop
                                // below disconnects cleanly.
                                stop_xr_session(
                                    &xr_session,
                                    &mut session_state,
                                    &mut passthrough_layer,
                                    &core_context,
                                    false,
                                );
                            }
                            xr::SessionState::EXITING => {
                                #[cfg(target_os = "android")]
                                pico_color::set_activity_resumed(false);
                                info!("OpenXR session is exiting");
                                stop_xr_session(
                                    &xr_session,
                                    &mut session_state,
                                    &mut passthrough_layer,
                                    &core_context,
                                    true,
                                );
                                break 'render_loop;
                            }
                            xr::SessionState::LOSS_PENDING => {
                                #[cfg(target_os = "android")]
                                pico_color::set_activity_resumed(false);
                                info!("OpenXR session lost; the instance will be recreated");
                                stop_xr_session(
                                    &xr_session,
                                    &mut session_state,
                                    &mut passthrough_layer,
                                    &core_context,
                                    true,
                                );
                                instance_lost = true;
                                break 'render_loop;
                            }
                            _ => (),
                        },
                        xr::Event::ReferenceSpaceChangePending(event) => {
                            info!(
                                "ReferenceSpaceChangePending type: {:?}",
                                event.reference_space_type()
                            );

                            lobby.update_reference_space();

                            if let Some(stream) = &mut stream_context {
                                stream.update_reference_space();
                            }
                        }
                        xr::Event::PerfSettingsEXT(event) => {
                            info!(
                                "Perf: from {:?} to {:?}, domain: {:?}/{:?}",
                                event.from_level(),
                                event.to_level(),
                                event.domain(),
                                event.sub_domain(),
                            );
                        }
                        xr::Event::InteractionProfileChanged(_) => {
                            // todo
                        }
                        xr::Event::PassthroughStateChangedFB(event) => {
                            let flags = event.flags();
                            warn!("Passthrough state changed: {flags:?}");
                            // The runtime tore its passthrough down, so the layer kept here would
                            // be submitted dead and Pico shows black around the panels.
                            if flags.contains(xr::PassthroughStateChangedFlagsFB::REINIT_REQUIRED)
                                || flags
                                    .contains(xr::PassthroughStateChangedFlagsFB::RESTORED_ERROR)
                            {
                                passthrough_layer.recreate_if_active(&xr_session, platform);
                            }
                        }
                        xr::Event::UserPresenceChangedEXT(event) => {
                            debug!("user present: {:?}", event.is_user_present());
                            headset_is_worn = event.is_user_present();

                            core_context.send_proximity_state(event.is_user_present());
                        }
                        _ => (),
                    }
                }

                while let Some(event) = core_context.poll_event() {
                    match event {
                        ClientCoreEvent::UpdateHudMessage(message) => {
                            last_lobby_message.clone_from(&message);
                            lobby.update_hud_message(&message);
                        }
                        ClientCoreEvent::StreamingStarted(config) => {
                            if let ClientStreamConfig::Vr(vr_config) = &*config {
                                pico_color::set_config(
                                    vr_config
                                        .settings
                                        .video
                                        .pico_color_boost
                                        .as_option()
                                        .cloned(),
                                );
                            }
                            if session_state.is_running() {
                                try_start_stream(
                                    &core_context,
                                    &xr_session,
                                    &graphics_context,
                                    &interaction_context,
                                    &shared_desktop_panel,
                                    &shared_passthrough_shapes,
                                    config,
                                    &mut stream_context,
                                    &mut passthrough_layer,
                                    platform,
                                    headset_is_worn,
                                    default_view_resolution,
                                    max_view_resolution,
                                );
                            } else {
                                pending_stream_config = Some(config);
                            }
                        }
                        ClientCoreEvent::StreamingStopped => {
                            pending_stream_config = None;
                            pending_decoder_config = None;
                            pending_desktop.clear();
                            passthrough_layer.sync(&xr_session, platform, true);

                            interaction_context
                                .write()
                                .select_sources(&lobby_interaction_sources);

                            stream_context = None;
                        }
                        ClientCoreEvent::Haptics {
                            device_id,
                            duration,
                            frequency,
                            amplitude,
                        } => {
                            if !session_state.is_running() {
                                continue;
                            }
                            let idx = if device_id == *HAND_LEFT_ID {
                                0
                            } else if device_id == *HAND_RIGHT_ID {
                                1
                            } else {
                                // Trackers and other devices have no vibration action
                                continue;
                            };
                            let action =
                                &interaction_context.read().hands_interaction[idx].vibration_action;

                            if let Err(error) = action.apply_feedback(
                                &xr_session,
                                xr::Path::NULL,
                                &xr::HapticVibration::new()
                                    .amplitude(amplitude.clamp(0.0, 1.0))
                                    .frequency(frequency.max(0.0))
                                    .duration(xr::Duration::from_nanos(duration.as_nanos() as _)),
                            ) {
                                // SESSION_NOT_FOCUSED while the session is visible.
                                error!("Haptic feedback failed: {error}");
                            }
                        }
                        ClientCoreEvent::DecoderConfig { codec, config_nal } => {
                            if let Some(ActiveStream::Vr { stream, .. }) = &mut stream_context {
                                pending_decoder_config = None;
                                stream.maybe_initialize_decoder(codec, config_nal);
                            } else {
                                pending_decoder_config = Some((codec, config_nal));
                            }
                        }
                        ClientCoreEvent::RefreshRateChanged(refresh_rate) => {
                            if let Some(stream) = &mut stream_context {
                                stream.set_refresh_rate(refresh_rate);
                            } else if let Some(config) = &mut pending_stream_config {
                                match config.as_mut() {
                                    ClientStreamConfig::Vr(config) => {
                                        config.negotiated_config.refresh_rate_hint = refresh_rate
                                    }
                                    ClientStreamConfig::Desktop(config) => {
                                        config.negotiated_config.refresh_rate_hint = refresh_rate
                                    }
                                }
                            }
                        }
                        ClientCoreEvent::RealTimeConfig(config) => {
                            pico_color::set_config(config.pico_color_boost.clone());
                            if let Some(ActiveStream::Vr { stream, .. }) = &mut stream_context {
                                stream.update_real_time_config(&config);
                            }
                            if session_state.is_running() {
                                let want_layer = stream_context
                                    .as_ref()
                                    .map_or(lobby.wants_passthrough(), |stream| {
                                        stream.wants_passthrough_layer()
                                    });
                                sync_passthrough_layer(
                                    &xr_session,
                                    platform,
                                    want_layer,
                                    &mut passthrough_layer,
                                );

                                if let Some(cpu_performance_level) = &config.cpu_performance_level {
                                    set_performance_level(
                                        &xr_instance,
                                        &xr_session,
                                        xr::PerfSettingsDomainEXT::CPU,
                                        cpu_performance_level.clone(),
                                    );
                                }

                                if let Some(gpu_performance_level) = &config.gpu_performance_level {
                                    configured_gpu_perf_level = Some(gpu_performance_level.clone());
                                    if !passthrough_gpu_boosted {
                                        set_performance_level(
                                            &xr_instance,
                                            &xr_session,
                                            xr::PerfSettingsDomainEXT::GPU,
                                            gpu_performance_level.clone(),
                                        );
                                    }
                                }
                            }
                        }
                        ClientCoreEvent::DesktopStreams(streams) => {
                            if let Some(desktop) = stream_context
                                .as_mut()
                                .and_then(ActiveStream::desktop_host_mut)
                            {
                                desktop.set_streams(streams);
                            } else {
                                pending_desktop.streams = Some(streams);
                            }
                        }
                        ClientCoreEvent::DesktopShowSource(show) => {
                            if let Some(desktop) = stream_context
                                .as_mut()
                                .and_then(ActiveStream::desktop_host_mut)
                            {
                                desktop.show_source(show);
                            } else {
                                pending_desktop.shows.push(show);
                            }
                        }
                        ClientCoreEvent::DesktopPlayerStates(states) => {
                            if let Some(desktop) = stream_context
                                .as_mut()
                                .and_then(ActiveStream::desktop_host_mut)
                            {
                                desktop.set_player_states(states);
                            } else {
                                pending_desktop.player_states = Some(states);
                            }
                        }
                        ClientCoreEvent::DesktopDecoderConfig {
                            stream,
                            codec,
                            config_nal,
                        } => {
                            if let Some(desktop) = stream_context
                                .as_mut()
                                .and_then(ActiveStream::desktop_host_mut)
                            {
                                desktop.maybe_initialize_decoder(stream, codec, config_nal);
                            } else {
                                pending_desktop.push_decoder_config(stream, codec, config_nal);
                            }
                        }
                    }
                }

                apply_capture_actions(
                    &core_context,
                    &xr_session,
                    &graphics_context,
                    &interaction_context,
                    &shared_desktop_panel,
                    &shared_passthrough_shapes,
                    platform,
                    &mut stream_context,
                    &mut passthrough_layer,
                    session_state.is_running(),
                    default_view_resolution,
                    max_view_resolution,
                );
                apply_quick_menu_actions(
                    &core_context,
                    &xr_session,
                    platform,
                    &shared_desktop_panel,
                    &shared_passthrough_shapes,
                    &mut stream_context,
                    &mut passthrough_layer,
                    &lobby.hostname(),
                );
                // Eagerly initialize the lightweight VR overlay host once VR is streaming so the
                // Glanceable Wrist Watch HUD works on your very first wrist glance (does NOT spawn
                // the PC desktop sidecar until Edit Mode or a pinned panel is activated).
                if session_state.is_running()
                    && let Some(ActiveStream::Vr { stream, overlay }) = &mut stream_context
                {
                    overlay.ensure_initialized(Instant::now(), false, || {
                        DesktopStreamContext::new_overlay(
                            Arc::clone(&core_context),
                            xr_session.clone(),
                            Rc::clone(&graphics_context),
                            Arc::clone(&interaction_context),
                            Arc::clone(&shared_desktop_panel),
                            Arc::clone(&shared_passthrough_shapes),
                            default_view_resolution,
                            UVec2::min(max_view_resolution, UVec2::splat(2160)),
                            VR_OVERLAY_REFRESH_RATE_HZ,
                            stream.enable_hdr(),
                        )
                    });
                }

                if session_state.is_running()
                    && stream_context.is_none()
                    && let Some(config) = pending_stream_config.take()
                {
                    try_start_stream(
                        &core_context,
                        &xr_session,
                        &graphics_context,
                        &interaction_context,
                        &shared_desktop_panel,
                        &shared_passthrough_shapes,
                        config,
                        &mut stream_context,
                        &mut passthrough_layer,
                        platform,
                        headset_is_worn,
                        default_view_resolution,
                        max_view_resolution,
                    );
                }
                match &mut stream_context {
                    Some(ActiveStream::Vr { stream, overlay }) => {
                        if let Some((codec, config_nal)) = pending_decoder_config.take() {
                            stream.maybe_initialize_decoder(codec, config_nal);
                        }
                        if let Some(overlay) = overlay.as_mut() {
                            pending_desktop.drain_into(overlay);
                        }
                    }
                    Some(ActiveStream::Desktop(desktop)) => {
                        pending_desktop.drain_into(desktop);
                    }
                    None => (),
                }

                if !session_state.is_running() {
                    if APP_QUITTING.load(Ordering::Relaxed) {
                        core_context.request_idle();
                        break 'render_loop;
                    }
                    if let SessionState::Paused { stopped_at } = session_state
                        && stopped_at.elapsed() >= SESSION_PAUSE_DISCONNECT_TIMEOUT
                    {
                        info!("OpenXR session stayed paused for >60s; disconnecting stream");
                        core_context.request_idle();
                        session_state = SessionState::PausedIdle;
                    }
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }

                let frame_state = match xr_frame_waiter.wait() {
                    Ok(state) => state,
                    Err(error) => {
                        error!("Wait frame failed: {error}");
                        if let Some(lost_instance) = openxr_loss(error) {
                            stop_xr_session(
                                &xr_session,
                                &mut session_state,
                                &mut passthrough_layer,
                                &core_context,
                                true,
                            );
                            instance_lost = lost_instance;
                            break 'render_loop;
                        }
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                };
                let frame_interval =
                    Duration::from_nanos(frame_state.predicted_display_period.as_nanos() as _);
                let vsync_time =
                    Duration::from_nanos(frame_state.predicted_display_time.as_nanos() as _);

                // Run VR frame polling + late-latch sleep between `xrWaitFrame` and `xrBeginFrame`
                // so the runtime's `[xrBeginFrame, xrEndFrame]` CPU frame timer reflects actual
                // swapchain/Vulkan submission time (~0.5 ms) rather than late-latch sleep (~3.5 ms).
                let prepared_vr = if frame_state.should_render
                    && let Some(ActiveStream::Vr { stream, .. }) = &mut stream_context
                {
                    Some(stream.prepare_frame(frame_interval, vsync_time))
                } else {
                    None
                };

                if let Err(error) = xr_frame_stream.begin() {
                    error!("Begin frame failed: {error}");
                    if let Some(lost_instance) = openxr_loss(error) {
                        stop_xr_session(
                            &xr_session,
                            &mut session_state,
                            &mut passthrough_layer,
                            &core_context,
                            true,
                        );
                        instance_lost = lost_instance;
                        break 'render_loop;
                    }
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }

                // Pico tears its passthrough down when no frame reaches it for about a second, as
                // can happen while a stream starts. It sends no event, and the layer kept here is
                // then submitted dead, black around the panels. A few frames after such a stall,
                // once the runtime is done, the layer is created again.
                let want_passthrough = stream_context.as_ref().map_or(
                    lobby.wants_passthrough(),
                    ActiveStream::wants_passthrough_layer,
                );
                passthrough_layer.on_frame_begin(
                    &xr_session,
                    platform,
                    Instant::now(),
                    want_passthrough,
                );

                // Boost GPU clocks while VR + passthrough share the Adreno GPU, and restore the
                // configured level once passthrough turns off.
                let want_gpu_boost = passthrough_layer.is_active()
                    && matches!(stream_context, Some(ActiveStream::Vr { .. }));
                if want_gpu_boost != passthrough_gpu_boosted {
                    passthrough_gpu_boosted = want_gpu_boost;
                    let level = if want_gpu_boost {
                        PerformanceLevel::Boost
                    } else {
                        configured_gpu_perf_level
                            .clone()
                            .unwrap_or(PerformanceLevel::SustainedHigh)
                    };
                    set_performance_level(
                        &xr_instance,
                        &xr_session,
                        xr::PerfSettingsDomainEXT::GPU,
                        level,
                    );
                }

                // Even a frame that renders nothing carries the passthrough layer, so no frame
                // reaches Pico without it.
                let passthrough_only_arr = passthrough_layer.layer();
                let passthrough_only: &[&xr::CompositionLayerBase<xr::Vulkan>] =
                    match &passthrough_only_arr {
                        Some(layer) => std::slice::from_ref(layer),
                        None => &[],
                    };
                if !frame_state.should_render {
                    if let Err(error) = xr_frame_stream.end(
                        frame_state.predicted_display_time,
                        xr::EnvironmentBlendMode::OPAQUE,
                        passthrough_only,
                    ) {
                        error!("End frame failed while the runtime is not rendering: {error}");
                    }

                    continue;
                }

                // todo: allow rendering lobby and stream layers at the same time and add cross fade
                let rendered = match &mut stream_context {
                    Some(ActiveStream::Vr { stream, overlay }) => stream
                        .render_prepared(
                            prepared_vr.unwrap(),
                            vsync_time,
                            overlay.as_mut(),
                            passthrough_layer.is_active(),
                        )
                        .map(|(vr_layer, inset_quads, overlay_frame, display_time)| {
                            (
                                FrameLayers::Projection(vr_layer, inset_quads, overlay_frame),
                                display_time,
                            )
                        }),
                    Some(ActiveStream::Desktop(desktop)) => desktop
                        .render(vsync_time)
                        .map(|frame| (FrameLayers::Desktop(frame), vsync_time)),
                    None => lobby
                        .render(vsync_time)
                        .map(|layer| (FrameLayers::Projection(layer, None, None), vsync_time)),
                };

                let allow_empty_retry = !platform.is_vive();
                match rendered {
                    Ok((frame_layers, display_time)) => {
                        // Layer order: passthrough -> VR game -> foveal inset quads -> desktop panels -> menu quads -> rays.
                        let mut layers =
                            Vec::<&xr::CompositionLayerBase<xr::Vulkan>>::with_capacity(8);
                        if let Some(passthrough_layer) = passthrough_layer.layer() {
                            layers.push(passthrough_layer);
                        }
                        let vr_projection;
                        let panel_projection;
                        let overlay_projection;
                        match &frame_layers {
                            FrameLayers::Projection(builder, _, overlay_frame) => {
                                vr_projection = Some(builder.build());
                                panel_projection = overlay_frame
                                    .as_ref()
                                    .and_then(|f| f.panels.as_ref().map(|p| p.build()));
                                overlay_projection = overlay_frame
                                    .as_ref()
                                    .and_then(|f| f.overlay.as_ref().map(|o| o.build()));
                            }
                            FrameLayers::Desktop(frame) => {
                                vr_projection = None;
                                panel_projection =
                                    frame.panels.as_ref().map(|panels| panels.build());
                                overlay_projection =
                                    frame.overlay.as_ref().map(|overlay| overlay.build());
                            }
                        }
                        if let Some(vr_projection) = &vr_projection {
                            layers.push(vr_projection);
                        }
                        match &frame_layers {
                            FrameLayers::Projection(_, inset_quads, overlay_frame) => {
                                if let Some(quads) = inset_quads {
                                    layers.push(&quads[0]);
                                    layers.push(&quads[1]);
                                }
                                if let Some(overlay_frame) = overlay_frame {
                                    for layer in &overlay_frame.quads {
                                        match layer {
                                            desktop_stream::DesktopLayer::Quad(q) => layers.push(q),
                                            desktop_stream::DesktopLayer::Cylinder(c) => {
                                                layers.push(c)
                                            }
                                        }
                                    }
                                }
                            }
                            FrameLayers::Desktop(frame) => {
                                for layer in &frame.quads {
                                    match layer {
                                        desktop_stream::DesktopLayer::Quad(q) => layers.push(q),
                                        desktop_stream::DesktopLayer::Cylinder(c) => layers.push(c),
                                    }
                                }
                            }
                        }
                        if let Some(panel_projection) = &panel_projection {
                            layers.push(panel_projection);
                        }
                        if let Some(overlay_projection) = &overlay_projection {
                            layers.push(overlay_projection);
                        }
                        submit_frame(
                            &mut xr_frame_stream,
                            composition_time(display_time, frame_state.predicted_display_time),
                            frame_state.predicted_display_time,
                            &layers,
                            allow_empty_retry,
                        );
                        if let Some(ActiveStream::Vr { stream, .. }) = &mut stream_context {
                            stream.flush_submit_report();
                        }
                    }
                    Err(error) => {
                        error!("Frame render failed: {error}");
                        if let Err(error) = xr_frame_stream.end(
                            frame_state.predicted_display_time,
                            xr::EnvironmentBlendMode::OPAQUE,
                            passthrough_only,
                        ) {
                            error!("End frame failed after a render error: {error}");
                        }
                    }
                }
            }

            if instance_lost || APP_QUITTING.load(Ordering::Relaxed) {
                break;
            }
        }

        if APP_QUITTING.load(Ordering::Relaxed) {
            break;
        }
        info!("OpenXR instance lost; waiting for the runtime");
        thread::sleep(Duration::from_millis(500));
    }

    info!("OpenXR client shutting down");
    // graphics_context is dropped here
}

#[allow(unused)]
fn xr_runtime_now(xr_instance: &xr::Instance) -> Option<xr::Time> {
    xr_instance
        .now()
        .ok()
        .filter(|&time_nanos| time_nanos.as_nanos() > 0)
}

#[cfg(target_os = "android")]
fn spawn_openxr_thread() -> thread::JoinHandle<()> {
    thread::spawn(|| {
        // workaround for the Pico runtime
        let context = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) };
        // A panic here used to finish the activity and leave the user in the
        // Quest shell. Keep the thread alive from android_main's point of view
        // so headset sleep can retry instead of closing the app.
        match vm.attach_current_thread(|_env| {
            balvr_client_core::raise_render_thread_priority();
            if std::panic::catch_unwind(entry_point).is_err() {
                error!("OpenXR render thread panicked");
            }
            jni::errors::Result::Ok(())
        }) {
            Ok(_) => {}
            Err(error) => error!("Failed to attach the OpenXR thread: {error}"),
        }
    })
}

fn sync_passthrough_layer<'a>(
    xr_session: &'a xr::Session<xr::Vulkan>,
    platform: Platform,
    want_layer: bool,
    passthrough_layer: &mut PassthroughState<'a>,
) {
    passthrough_layer.sync(xr_session, platform, want_layer);
}

fn create_passthrough_layer<'a>(
    xr_session: &'a xr::Session<xr::Vulkan>,
    platform: Platform,
) -> Option<PassthroughLayer<'a>> {
    PassthroughLayer::new(xr_session, platform)
        .inspect_err(|error| error!("Passthrough layer could not be created: {error:#}"))
        .ok()
}

#[expect(clippy::too_many_arguments)]
fn apply_capture_actions<'a>(
    core_context: &Arc<ClientCoreContext>,
    xr_session: &'a xr::Session<xr::Vulkan>,
    graphics_context: &Rc<GraphicsContext>,
    interaction_context: &Arc<RwLock<InteractionContext>>,
    shared_desktop_panel: &Arc<balvr_common::parking_lot::Mutex<desktop_panel::DesktopPanel>>,
    shared_passthrough_shapes: &Arc<
        balvr_common::parking_lot::Mutex<passthrough_shapes::PassthroughShapes>,
    >,
    platform: Platform,
    stream_context: &mut Option<ActiveStream>,
    passthrough_layer: &mut PassthroughState<'a>,
    session_running: bool,
    default_view_resolution: UVec2,
    max_view_resolution: UVec2,
) {
    let ensure_vr_overlay = |overlay: &mut VrOverlayState, vr_hdr: bool| -> bool {
        overlay
            .ensure_initialized(Instant::now(), true, || {
                DesktopStreamContext::new_overlay(
                    Arc::clone(core_context),
                    xr_session.clone(),
                    Rc::clone(graphics_context),
                    Arc::clone(interaction_context),
                    Arc::clone(shared_desktop_panel),
                    Arc::clone(shared_passthrough_shapes),
                    default_view_resolution,
                    UVec2::min(max_view_resolution, UVec2::splat(2160)),
                    VR_OVERLAY_REFRESH_RATE_HZ,
                    vr_hdr,
                )
            })
            .is_some()
    };

    for action in capture_button::drain() {
        let Some(active) = stream_context.as_mut() else {
            info!("Capture button ignored; stream is not running");
            continue;
        };
        match (action, active) {
            (capture_button::CaptureGesture::Recenter, ActiveStream::Vr { .. })
            | (capture_button::CaptureGesture::Recenter, ActiveStream::Desktop(_)) => {
                info!("Capture + A/X: recenter");
                core_context.request_recenter();
            }
            (
                capture_button::CaptureGesture::ToggleEditMode,
                ActiveStream::Vr { stream, overlay },
            ) => {
                if !session_running {
                    continue;
                }
                if ensure_vr_overlay(overlay, stream.enable_hdr())
                    && let Some(overlay) = overlay.as_mut()
                {
                    let next = !overlay.is_overlay_edit_mode();
                    overlay.set_overlay_edit_mode(next);
                    info!(
                        "Capture + Grip: overlay edit mode {}",
                        if next { "ON" } else { "OFF" }
                    );
                }
            }
            (capture_button::CaptureGesture::ToggleEditMode, ActiveStream::Desktop(_)) => {}
            (capture_button::CaptureGesture::Tap, ActiveStream::Vr { stream, overlay }) => {
                if !session_running {
                    continue;
                }
                if ensure_vr_overlay(overlay, stream.enable_hdr())
                    && let Some(overlay) = overlay.as_mut()
                {
                    overlay.on_overlay_capture_tap();
                }
            }
            (capture_button::CaptureGesture::Tap, ActiveStream::Desktop(desktop)) => {
                desktop.on_capture_tap();
                info!("Capture button: panel menu");
            }
            (
                capture_button::CaptureGesture::ToggleKeyboard,
                ActiveStream::Vr { stream, overlay },
            ) => {
                if !session_running {
                    continue;
                }
                if ensure_vr_overlay(overlay, stream.enable_hdr())
                    && let Some(overlay) = overlay.as_mut()
                {
                    if !overlay.is_overlay_edit_mode() {
                        overlay.set_overlay_edit_mode(true);
                    }
                    overlay.on_capture_trigger();
                }
            }
            (capture_button::CaptureGesture::ToggleKeyboard, ActiveStream::Desktop(desktop)) => {
                desktop.on_capture_trigger();
                info!("Capture + B/Y: virtual keyboard");
            }
            (
                capture_button::CaptureGesture::ToggleFlashlight { right },
                ActiveStream::Vr { stream, .. },
            ) => {
                let enable = stream.toggle_flashlight(right);
                if !session_running {
                    stream.set_flashlight(right, false);
                    info!("Capture button ignored; session is not running");
                    continue;
                }
                finish_passthrough_toggle(
                    xr_session,
                    platform,
                    stream,
                    passthrough_layer,
                    right,
                    enable,
                    if right {
                        "right hand flashlight"
                    } else {
                        "left hand flashlight"
                    },
                );
            }
            (
                capture_button::CaptureGesture::ToggleFlashlight { right },
                ActiveStream::Desktop(desktop),
            ) => {
                if !desktop.dark_room() {
                    continue;
                }
                let enable = desktop.toggle_flashlight(right);
                let want_layer = desktop.wants_passthrough_layer();
                sync_passthrough_layer(xr_session, platform, want_layer, passthrough_layer);
                if enable && !passthrough_layer.is_active() {
                    desktop.set_flashlight(right, false);
                    warn!("Desktop flashlight is unavailable on this runtime");
                } else {
                    info!(
                        "Desktop {} hand flashlight {}",
                        if right { "right" } else { "left" },
                        if enable { "on" } else { "off" }
                    );
                }
            }
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn apply_quick_menu_actions<'a>(
    core_context: &Arc<ClientCoreContext>,
    xr_session: &'a xr::Session<xr::Vulkan>,
    platform: Platform,
    shared_desktop_panel: &Arc<balvr_common::parking_lot::Mutex<desktop_panel::DesktopPanel>>,
    shared_passthrough_shapes: &Arc<
        balvr_common::parking_lot::Mutex<passthrough_shapes::PassthroughShapes>,
    >,
    stream_context: &mut Option<ActiveStream>,
    passthrough_layer: &mut PassthroughState<'a>,
    client_hostname: &str,
) {
    let Some(actions) = stream_context
        .as_ref()
        .and_then(ActiveStream::desktop_host)
        .map(DesktopStreamContext::drain_quick_actions)
        .filter(|a| !a.is_empty())
    else {
        return;
    };

    let close_quick_menu = |stream_context: &mut Option<ActiveStream>| {
        if let Some(host) = stream_context
            .as_mut()
            .and_then(ActiveStream::desktop_host_mut)
        {
            host.close_quick_menu();
        }
    };

    for action in actions {
        match action {
            quick_menu::QuickMenuAction::ResumeGame => {
                if let Some(ActiveStream::Vr {
                    overlay: VrOverlayState::Ready(overlay),
                    ..
                }) = stream_context.as_mut()
                {
                    overlay.set_overlay_edit_mode(false);
                }
            }
            quick_menu::QuickMenuAction::NewPanel => {
                shared_desktop_panel.lock().spawn_new_panel();
                close_quick_menu(stream_context);
            }
            quick_menu::QuickMenuAction::NewPassthroughRectangle => {
                let head = shared_desktop_panel.lock().head_pose();
                shared_passthrough_shapes.lock().spawn_rectangle(head);
                close_quick_menu(stream_context);
            }
            quick_menu::QuickMenuAction::ToggleHidePassthroughShapes => {
                shared_passthrough_shapes.lock().toggle_global_hide();
                close_quick_menu(stream_context);
            }
            quick_menu::QuickMenuAction::OpenPassthroughShapes
            | quick_menu::QuickMenuAction::BackToMain => {}
            quick_menu::QuickMenuAction::ToggleKeyboard => {
                shared_desktop_panel.lock().toggle_keyboard();
                close_quick_menu(stream_context);
            }
            quick_menu::QuickMenuAction::Recenter => {
                core_context.request_recenter();
                close_quick_menu(stream_context);
            }
            quick_menu::QuickMenuAction::ToggleDarkRoom => {
                if let Some(ActiveStream::Desktop(desktop)) = stream_context.as_mut() {
                    desktop.toggle_dark_room();
                    sync_passthrough_layer(
                        xr_session,
                        platform,
                        desktop.wants_passthrough_layer(),
                        passthrough_layer,
                    );
                }
            }
            quick_menu::QuickMenuAction::SwitchToDesktop => {
                info!("Quick Menu: switching from VR to Desktop mode");
                close_quick_menu(stream_context);
                pc_launcher::send_request_async(
                    client_hostname.to_owned(),
                    balvr_packets::LauncherRequest::LaunchDesktop {
                        client_hostname: client_hostname.to_owned(),
                    },
                );
            }
            quick_menu::QuickMenuAction::SwitchToVr => {
                info!("Quick Menu: switching from Desktop to VR mode");
                close_quick_menu(stream_context);
                pc_launcher::send_request_async(
                    client_hostname.to_owned(),
                    balvr_packets::LauncherRequest::LaunchVr {
                        client_hostname: client_hostname.to_owned(),
                    },
                );
            }
            quick_menu::QuickMenuAction::ExitToLobby => {
                info!("Quick Menu: exiting to Lobby");
                close_quick_menu(stream_context);
                pc_launcher::send_request_async(
                    client_hostname.to_owned(),
                    balvr_packets::LauncherRequest::StopAll {
                        client_hostname: client_hostname.to_owned(),
                    },
                );
            }
            quick_menu::QuickMenuAction::Close => {
                close_quick_menu(stream_context);
            }
        }
    }
}

fn finish_passthrough_toggle<'a>(
    xr_session: &'a xr::Session<xr::Vulkan>,
    platform: Platform,
    stream: &mut StreamContext,
    passthrough_layer: &mut PassthroughState<'a>,
    right: bool,
    enable: bool,
    kind: &str,
) {
    let want_layer = stream.wants_passthrough_layer();
    sync_passthrough_layer(xr_session, platform, want_layer, passthrough_layer);
    if enable && !passthrough_layer.is_active() {
        stream.set_flashlight(right, false);
        warn!("Capture button: {kind} is unavailable on this runtime");
    } else {
        info!(
            "Capture button: {kind} {}",
            if enable { "on" } else { "off" }
        );
    }
}

fn block_system_capture() {
    #[cfg(target_os = "android")]
    if block_system_capture_android() {
        info!("Blocked system capture of the BALVR view");
    }
}

#[cfg(target_os = "android")]
fn block_system_capture_android() -> bool {
    use balvr_system_info::{context, vm};
    use jni::{errors::Result as JniResult, jni_sig, jni_str, objects::JObject, refs::Reference};

    // FLAG_SECURE hides the window from some capture paths. Pico's controller
    // button never consults it: PhoneWindowManager launches the screenshot
    // itself, and only skips that when the secure setting below is set.
    const FLAG_SECURE: i32 = 0x2000;
    let result = vm().attach_current_thread(|env| {
        let window = env
            .call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                jni_str!("getWindow"),
                jni_sig!("()Landroid/view/Window;"),
                &[],
            )?
            .l()?;
        env.call_method(
            window,
            jni_str!("addFlags"),
            jni_sig!("(I)V"),
            &[FLAG_SECURE.into()],
        )?;
        JniResult::Ok(())
    });
    if let Err(error) = result {
        warn!("Could not block system capture: {error}");
        return false;
    }
    true
}

/// Pico PhoneWindowManager reads `pvr.app.data.disable_camera_key` and, while
/// it is set, ignores the capture button instead of taking a screenshot. The
/// key still reaches this activity. The setting is global, so it is set only
/// while this activity is resumed and cleared on pause.
#[cfg(target_os = "android")]
fn set_pico_capture_key_blocked(blocked: bool) -> bool {
    use std::sync::LazyLock;

    static IS_PICO: LazyLock<bool> =
        LazyLock::new(|| balvr_system_info::manufacturer_name() == "Pico");
    static WARNED: AtomicBool = AtomicBool::new(false);

    let is_pico = *IS_PICO;
    if !is_pico {
        return true;
    }

    match write_disable_camera_key(blocked) {
        Ok(true) => {
            info!(
                "Pico capture button {}",
                if blocked {
                    "handed to BALVR"
                } else {
                    "returned to the system"
                }
            );
            true
        }
        Ok(false) => {
            warn_capture_setting_once(&WARNED, "Pico refused the capture-button setting");
            false
        }
        Err(error) => {
            warn_capture_setting_once(
                &WARNED,
                &format!(
                    "Could not change the Pico capture button ({error}). Grant android.permission.WRITE_SECURE_SETTINGS once: adb shell pm grant <client-package> android.permission.WRITE_SECURE_SETTINGS"
                ),
            );
            false
        }
    }
}

#[cfg(target_os = "android")]
fn warn_capture_setting_once(warned: &AtomicBool, message: &str) {
    if !warned.swap(true, Ordering::Relaxed) {
        warn!("{message}");
    }
}

#[cfg(target_os = "android")]
fn write_disable_camera_key(blocked: bool) -> Result<bool, String> {
    use balvr_system_info::{context, vm};
    use jni::objects::JObject;
    use jni::refs::Reference;
    use jni::{errors::Result as JniResult, jni_sig, jni_str};

    let value = i32::from(blocked);
    vm().attach_current_thread(|env| {
        let resolver = env
            .call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                jni_str!("getContentResolver"),
                jni_sig!("()Landroid/content/ContentResolver;"),
                &[],
            )?
            .l()?;
        let key = env.new_string("pvr.app.data.disable_camera_key")?;
        let settings = env.find_class(jni_str!("android/provider/Settings$Global"))?;
        let written = env
            .call_static_method(
                settings,
                jni_str!("putInt"),
                jni_sig!("(Landroid/content/ContentResolver;Ljava/lang/String;I)Z"),
                &[(&resolver).into(), (&key).into(), value.into()],
            )?
            .z()?;
        JniResult::Ok(written)
    })
    .map_err(|error| error.to_string())
}

#[cfg(target_os = "android")]
fn on_android_input(
    capture_button: &mut capture_button::CaptureButton,
    logged_capture_key: &mut bool,
    event: &android_activity::input::InputEvent<'_>,
) -> android_activity::InputStatus {
    use android_activity::InputStatus;
    use android_activity::input::{InputEvent, KeyAction};
    use std::time::Instant;

    let InputEvent::KeyEvent(key) = event else {
        return InputStatus::Unhandled;
    };
    if u32::from(key.key_code()) != capture_button::KEYCODE_CAMERA {
        return InputStatus::Unhandled;
    }
    if !*logged_capture_key {
        *logged_capture_key = true;
        info!("Pico capture button reached BALVR");
    }
    let now = Instant::now();
    match key.action() {
        KeyAction::Down => capture_button.on_down(now, key.repeat_count() > 0),
        KeyAction::Up => {
            if let Some(gesture) = capture_button.on_up(now) {
                capture_button::push(gesture);
            }
        }
        _ => {}
    }

    InputStatus::Handled
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    use android_activity::{MainEvent, PollEvent};
    use capture_button::CaptureButton;

    // The previous activity's destroy flag lives for the process. Leaving it
    // set made this launch skip xrCreateInstance and sit on a black activity.
    APP_QUITTING.store(false, Ordering::Relaxed);
    ACTIVITY_RESUMED.store(true, Ordering::Relaxed);

    let mut rendering_thread = spawn_openxr_thread();
    let mut capture_button = CaptureButton::new();
    let mut logged_capture_key = false;
    let mut capture_key_claimed = set_pico_capture_key_blocked(true);

    let mut should_quit = false;
    while !should_quit {
        app.poll_events(Some(Duration::from_millis(100)), |event| match event {
            PollEvent::Main(MainEvent::Destroy) => {
                APP_QUITTING.store(true, Ordering::Relaxed);
                pico_color::set_activity_resumed(false);
                if capture_key_claimed {
                    set_pico_capture_key_blocked(false);
                    capture_key_claimed = false;
                }
                should_quit = true;
            }
            PollEvent::Main(MainEvent::Resume { .. }) | PollEvent::Main(MainEvent::Start) => {
                ACTIVITY_RESUMED.store(true, Ordering::Relaxed);
                if !capture_key_claimed {
                    capture_key_claimed = set_pico_capture_key_blocked(true);
                }
            }
            PollEvent::Main(MainEvent::Pause) | PollEvent::Main(MainEvent::Stop) => {
                ACTIVITY_RESUMED.store(false, Ordering::Relaxed);
                pico_color::set_activity_resumed(false);
                if capture_key_claimed {
                    set_pico_capture_key_blocked(false);
                    capture_key_claimed = false;
                }
            }
            PollEvent::Main(MainEvent::InputAvailable) => {
                if let Ok(mut iter) = app.input_events_iter() {
                    while iter.next(|event| {
                        on_android_input(&mut capture_button, &mut logged_capture_key, event)
                    }) {}
                }
            }
            _ => (),
        });

        if let Some(gesture) = capture_button.poll(
            capture_button::left_trigger_down(),
            capture_button::right_trigger_down(),
            capture_button::primary_button_down(),
            capture_button::secondary_button_down(),
            capture_button::grip_button_down(),
        ) {
            capture_button::push(gesture);
        }

        if should_quit {
            break;
        }
        // Returning from android_main finishes the activity. Sleep can make
        // this thread exit while the activity is still the foreground app.
        if rendering_thread.is_finished() {
            error!("OpenXR render thread stopped; starting it again");
            rendering_thread.join().ok();
            APP_QUITTING.store(false, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(500));
            rendering_thread = spawn_openxr_thread();
        }
    }

    APP_QUITTING.store(true, Ordering::Relaxed);
    pico_color::shutdown();
    rendering_thread.join().ok();
}
