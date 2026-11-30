#![allow(
    non_upper_case_globals,
    non_snake_case,
    clippy::missing_safety_doc,
    clippy::unseparated_literal_suffix
)]

mod connection;
mod logging_backend;
mod sockets;
mod statistics;
mod storage;

#[cfg(target_os = "android")]
mod audio;

pub mod video_decoder;

use balvr_common::{
    ConnectionState, LifecycleState, ViewParams, dbg_client_core, error,
    glam::{UVec2, Vec2},
    parking_lot::{Mutex, RwLock},
};
use balvr_packets::{
    BatteryInfo, ButtonEntry, ClientControlPacket, ClientStreamConfig, RealTimeConfig, TrackingData,
};
use balvr_session::CodecType;
use balvr_system_info::Platform;
use connection::{ConnectionContext, DecoderCallback, DesktopDecoderCallback};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use storage::Config;

pub use logging_backend::init_logging;
pub use statistics::EyeSkew;
pub use storage::pipeline_cache_path;

/// Set Linux/Android nice value for the current thread (no-op off Android).
#[cfg(target_os = "android")]
pub fn set_thread_nice(nice: i32) {
    unsafe {
        let tid = libc::gettid();
        let _ = libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice);
    }
}

#[cfg(not(target_os = "android"))]
pub fn set_thread_nice(_nice: i32) {}

/// Highest video-path priority (-16, Android THREAD_PRIORITY_AUDIO): OpenXR render thread and
/// `AImageReader` completion listener that wakes it, so background decode workers never preempt
/// swapchain acquisition or Vulkan submission.
pub fn raise_render_thread_priority() {
    set_thread_nice(-16);
}

/// Elevated priority (-12) for the OpenXR input/tracking polling thread.
pub fn raise_input_thread_priority() {
    set_thread_nice(-12);
}

/// Ask the scheduler to run decode / video receive workers ahead of ordinary app work (-14),
/// while staying strictly below the -16 OpenXR render thread.
#[cfg(target_os = "android")]
pub(crate) fn raise_thread_priority() {
    set_thread_nice(-14);
}

/// Ask the scheduler to run this thread ahead of video too. Audio gaps are more jarring than a
/// late frame.
#[cfg(target_os = "android")]
pub(crate) fn raise_audio_thread_priority() {
    // Android THREAD_PRIORITY_URGENT_AUDIO.
    set_thread_nice(-19);
}

pub enum ClientCoreEvent {
    UpdateHudMessage(String),
    StreamingStarted(Box<ClientStreamConfig>),
    StreamingStopped,
    Haptics {
        device_id: u64,
        duration: Duration,
        frequency: f32,
        amplitude: f32,
    },
    // Note: All subsequent DecoderConfig events should be ignored until reconnection
    DecoderConfig {
        codec: CodecType,
        config_nal: Vec<u8>,
    },
    RealTimeConfig(RealTimeConfig),
    /// The server moved the stream to this rate, one of `ClientCapabilities::refresh_rates`. The
    /// display and anything paced by the frame interval should follow without a reconnection.
    RefreshRateChanged(f32),
    /// What the PC can capture and which desktop streams it encodes now.
    DesktopStreams(balvr_packets::DesktopStreams),
    /// Decoder parameters of one desktop stream. Sent again on reconnection and IDR.
    DesktopDecoderConfig {
        stream: u8,
        codec: CodecType,
        config_nal: Vec<u8>,
    },
    /// Show this source on a new panel: a video just opened on the PC.
    DesktopShowSource(balvr_packets::DesktopShowSource),
    /// Playback of every open video, for their panels' controls.
    DesktopPlayerStates(Vec<balvr_packets::DesktopPlayerState>),
}

// Note: this struct may change without breaking network protocol changes
#[derive(Clone)]
pub struct ClientCapabilities {
    pub platform: Platform,
    pub default_view_resolution: UVec2,
    pub max_view_resolution: UVec2,
    pub refresh_rates: Vec<f32>,
    pub foveated_encoding: bool,
    pub encoder_high_profile: bool,
    pub encoder_10_bits: bool,
    pub encoder_av1: bool,
    pub prefer_10bit: bool,
    pub preferred_encoding_gamma: f32,
    pub prefer_hdr: bool,
}

#[derive(Clone, Copy)]
pub struct VideoFrameMetadata {
    pub view_params: [ViewParams; 2],
    /// If absent, reuse the previous centers or the negotiated centers before the first update.
    pub foveation_center_shifts: Option<[[f32; 2]; 2]>,
    /// Per-frame sRGB toe-lift transport strength `k` (`0.0` = off).
    pub transport_toe_k: f32,
}

pub struct ClientCoreContext {
    platform: Platform,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
    connection_context: Arc<ConnectionContext>,
    connection_thread: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl ClientCoreContext {
    /// On Android, requests microphone permission together with the additional permissions.
    #[cfg_attr(not(target_os = "android"), expect(unused_variables))]
    pub fn new(capabilities: ClientCapabilities, additional_permissions: Vec<&str>) -> Self {
        dbg_client_core!("Create");

        // Make sure to reset config in case of version compat mismatch.
        if Config::load().protocol_id != balvr_common::protocol_id() {
            // NB: Config::default() sets the current protocol ID
            Config::default().store();
        }

        #[cfg(target_os = "android")]
        {
            let mut permissions = additional_permissions;
            permissions.push(balvr_system_info::MICROPHONE_PERMISSION);
            balvr_system_info::try_get_permissions(&permissions);
            balvr_system_info::set_wifi_lock(true);
        }

        let platform = capabilities.platform;

        let lifecycle_state = Arc::new(RwLock::new(LifecycleState::Idle));
        let event_queue = Arc::new(Mutex::new(VecDeque::new()));
        let connection_context = Arc::new(ConnectionContext::default());
        let connection_thread = thread::spawn({
            let lifecycle_state = Arc::clone(&lifecycle_state);
            let connection_context = Arc::clone(&connection_context);
            let event_queue = Arc::clone(&event_queue);
            move || {
                connection::connection_lifecycle_loop(
                    capabilities,
                    connection_context,
                    lifecycle_state,
                    event_queue,
                )
            }
        });

        Self {
            platform,
            lifecycle_state,
            event_queue,
            connection_context,
            connection_thread: Arc::new(Mutex::new(Some(connection_thread))),
        }
    }

    pub fn resume(&self) {
        dbg_client_core!("resume");

        *self.lifecycle_state.write() = LifecycleState::Resumed;
    }

    /// Stop streaming without waiting. The OpenXR render thread uses this so a
    /// missed disconnect notification cannot park frame submission.
    pub fn request_idle(&self) {
        dbg_client_core!("request_idle");

        *self.lifecycle_state.write() = LifecycleState::Idle;
    }

    /// Pause or resume video decoding without tearing down the network connection (used during
    /// short OpenXR `STOPPING` pauses such as double-tap system passthrough). Resuming clears
    /// stale pre-pause frame metadata and requests a fresh IDR frame without triggering
    /// adaptive-bitrate decoder-saturation backoff.
    pub fn set_video_paused(&self, paused: bool) {
        let was_paused = self
            .connection_context
            .video_paused
            .swap(paused, std::sync::atomic::Ordering::AcqRel);
        if was_paused && !paused {
            self.connection_context
                .video_frame_metadata_queue
                .lock()
                .clear();
            self.connection_context.foveal_inset_queue.lock().clear();
            if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
                sender
                    .send(&ClientControlPacket::Reserved(
                        balvr_packets::VIDEO_RESUME_SIGNAL.into(),
                    ))
                    .ok();
            }
        }
    }

    pub fn pause(&self) {
        dbg_client_core!("pause");

        *self.lifecycle_state.write() = LifecycleState::Idle;

        // disconnected_notif has no predicate. Recheck the connection state so
        // a notify that arrives before the wait cannot park this thread.
        let started = Instant::now();
        let disconnected_notif = &self.connection_context.disconnected_notif;
        loop {
            let mut connection_state_lock = self.connection_context.state.write();
            if *connection_state_lock == ConnectionState::Disconnected {
                break;
            }
            if started.elapsed() > Duration::from_secs(5) {
                error!("Timed out waiting for the stream to disconnect");
                break;
            }
            let mutex = balvr_common::parking_lot::Mutex::new(());
            let mut guard = mutex.lock();
            balvr_common::parking_lot::RwLockWriteGuard::unlocked(
                &mut connection_state_lock,
                move || {
                    disconnected_notif.wait_for(&mut guard, Duration::from_millis(200));
                },
            );
        }
    }

    pub fn poll_event(&self) -> Option<ClientCoreEvent> {
        dbg_client_core!("poll_event");

        self.event_queue.lock().pop_front()
    }

    pub fn pc_telemetry(&self) -> Option<balvr_packets::PcTelemetry> {
        *self.connection_context.pc_telemetry.lock()
    }

    pub fn drain_notifications(&self) -> Vec<balvr_packets::VrNotification> {
        self.connection_context
            .pending_notifications
            .lock()
            .drain(..)
            .collect()
    }

    pub fn send_battery(&self, device_id: u64, gauge_value: f32, is_plugged: bool) {
        dbg_client_core!("send_battery");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::Battery(BatteryInfo {
                    device_id,
                    gauge_value,
                    is_plugged,
                }))
                .ok();
        }
    }

    pub fn send_playspace(&self, area: Option<Vec2>) {
        dbg_client_core!("send_playspace");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::PlayspaceSync(area)).ok();
        }
    }

    pub fn request_recenter(&self) {
        dbg_client_core!("request_recenter");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::Reserved(
                    balvr_packets::CAPTURE_RECENTER_SIGNAL.into(),
                ))
                .ok();
        }
    }

    pub fn send_active_interaction_profile(
        &self,
        device_id: u64,
        profile_id: u64,
        input_ids: HashSet<u64>,
    ) {
        dbg_client_core!("send_active_interaction_profile");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::ActiveInteractionProfile {
                    device_id,
                    profile_id,
                    input_ids,
                })
                .ok();
        }
    }

    pub fn send_desktop_pointer(&self, pointer: balvr_packets::DesktopPointer) {
        dbg_client_core!("send_desktop_pointer");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopPointer(pointer))
                .ok();
        }
    }

    pub fn send_desktop_scroll(&self, scroll: balvr_packets::DesktopScroll) {
        dbg_client_core!("send_desktop_scroll");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopScroll(scroll))
                .ok();
        }
    }

    pub fn send_desktop_select(&self, select: balvr_packets::DesktopSelect) {
        dbg_client_core!("send_desktop_select");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopSelect(select))
                .ok();
        }
    }

    pub fn send_desktop_close_panel(&self, panel: u64) {
        dbg_client_core!("send_desktop_close_panel");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopClosePanel(panel))
                .ok();
        }
    }

    pub fn send_desktop_player(&self, control: balvr_packets::DesktopPlayerControl) {
        dbg_client_core!("send_desktop_player");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopPlayer(control))
                .ok();
        }
    }

    pub fn send_desktop_key(&self, key: balvr_packets::DesktopKey) {
        dbg_client_core!("send_desktop_key");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::DesktopKey(key)).ok();
        }
    }

    pub fn send_desktop_cursor(&self, cursor: balvr_packets::DesktopCursor) {
        dbg_client_core!("send_desktop_cursor");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopCursor(cursor))
                .ok();
        }
    }

    pub fn send_desktop_look(&self, source: Option<balvr_packets::StreamSourceId>) {
        dbg_client_core!("send_desktop_look");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::DesktopLook(source)).ok();
        }
    }

    pub fn send_desktop_detail(&self, detail: Vec<balvr_packets::DesktopSourceDetail>) {
        dbg_client_core!("send_desktop_detail");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopDetail(detail))
                .ok();
        }
    }

    pub fn send_desktop_gaze(&self, gaze: Option<balvr_packets::DesktopGaze>) {
        dbg_client_core!("send_desktop_gaze");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::DesktopGaze(gaze)).ok();
        }
    }

    /// Asks for a key frame of one desktop stream, such as after its decoder was replaced.
    pub fn request_desktop_idr(&self, stream: u8) {
        dbg_client_core!("request_desktop_idr");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopRequestIdr(stream))
                .ok();
        }
    }

    /// Tells a VR server to spawn/resume or pause its on-demand desktop overlay sidecar.
    pub fn send_desktop_overlay_active(&self, active: bool) {
        dbg_client_core!("send_desktop_overlay_active");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::DesktopOverlayActive(active))
                .ok();
        }
    }

    /// Sends the active opaque stationary VR overlay panel quads (in client STAGE space, already
    /// inset for ATW safety) so the PC pre-encode pass can black-fill pixels behind them.
    pub fn send_vr_occlusion_mask(&self, quads: Vec<balvr_packets::VrOcclusionQuad>) {
        dbg_client_core!("send_vr_occlusion_mask");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::VrOcclusionMask(quads))
                .ok();
        }
    }

    /// Sends the overflow VR overlay panels (panels #3..N, plus newly promoted panels awaiting
    /// their first decoded headset keyframe) for direct PC-GPU compositing before VR encode.
    pub fn send_vr_pc_overlay_panels(&self, panels: Vec<balvr_packets::VrPcOverlayPanel>) {
        dbg_client_core!("send_vr_pc_overlay_panels");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::VrPcOverlayPanels(panels))
                .ok();
        }
    }

    pub fn send_buttons(&self, entries: Vec<ButtonEntry>) {
        dbg_client_core!("send_buttons");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::Buttons(entries)).ok();
        }
    }

    // These must be in its local space, as if the head pose is in the origin.
    pub fn send_view_params(&self, views: [ViewParams; 2]) {
        dbg_client_core!("send_view_params");

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::LocalViewParams(views))
                .ok();
        }
    }

    pub fn send_tracking(&self, data: &TrackingData) {
        dbg_client_core!("send_tracking");

        let sent = if let Some(sender) = &mut *self.connection_context.tracking_sender.lock() {
            sender.send_header(data).ok();
            true
        } else {
            false
        };
        if sent && let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_input_acquired(data.poll_timestamp);
        }
    }

    pub fn send_proximity_state(&self, headset_is_worn: bool) {
        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender
                .send(&ClientControlPacket::ProximityState(headset_is_worn))
                .ok();
        }
    }

    pub fn get_total_prediction_offset(&self) -> Duration {
        dbg_client_core!("get_total_prediction_offset");

        let avg_ns = self
            .connection_context
            .avg_pipeline_latency_ns
            .load(std::sync::atomic::Ordering::Acquire);
        let max_ns = self
            .connection_context
            .max_prediction_ns
            .load(std::sync::atomic::Ordering::Acquire);
        Duration::from_nanos(avg_ns.min(max_ns))
    }

    /// The callback should return true if the frame was successfully submitted to the decoder
    pub fn set_decoder_input_callback(&self, callback: Box<DecoderCallback>) {
        dbg_client_core!("set_decoder_input_callback");

        *self.connection_context.decoder_callback.lock() = Some(callback);

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::RequestIdr).ok();
        }
    }

    /// Desktop sessions: receives each assembled frame as (stream, timestamp, frame).
    /// The callback should return true if the frame was successfully submitted to the decoder.
    pub fn set_desktop_decoder_input_callback(&self, callback: Box<DesktopDecoderCallback>) {
        dbg_client_core!("set_desktop_decoder_input_callback");

        *self.connection_context.desktop_decoder_callback.lock() = Some(callback);

        if let Some(sender) = &mut *self.connection_context.control_sender.lock() {
            sender.send(&ClientControlPacket::RequestIdr).ok();
        }
    }

    pub fn report_frame_decoded(&self, timestamp: Duration) {
        dbg_client_core!("report_frame_decoded");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_frame_decoded(timestamp);
        }
    }

    /// Per-eye streams: record both frame decode and per-eye skew under a single lock.
    pub fn report_eye_frame_decoded(&self, timestamp: Duration, eye: usize) {
        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_frame_decoded(timestamp);
            stats.report_eye_frame_decoded(timestamp, eye);
        }
    }

    /// Per-eye streams: how much later the right eye's picture of this frame arrived and
    /// decoded than the left eye's. None until both are decoded.
    pub fn eye_skew(&self, timestamp: Duration) -> Option<EyeSkew> {
        self.connection_context
            .statistics_manager
            .lock()
            .as_ref()?
            .eye_skew(timestamp)
    }

    pub fn report_fatal_decoder_error(&self, error: &str) {
        error!("Fatal decoder error, restarting connection: {error}");

        // The connection loop observes changes on this value
        self.connection_context
            .set_state(ConnectionState::Disconnecting);
    }

    /// Records compositor start in statistics without scanning the metadata queue.
    pub fn record_compositor_start(&self, timestamp: Duration) {
        dbg_client_core!("record_compositor_start");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_compositor_start(timestamp);
        }
    }

    /// Returns metadata matching this decoded frame, if available.
    /// If no match is found, the caller can display the frame using its previous metadata.
    pub fn report_compositor_start(&self, timestamp: Duration) -> Option<VideoFrameMetadata> {
        dbg_client_core!("report_compositor_start");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.lock() {
            stats.report_compositor_start(timestamp);
        }

        self.video_frame_metadata(timestamp)
    }

    /// Returns the metadata the server sent with the frame at `timestamp`, if it is still queued.
    pub fn video_frame_metadata(&self, timestamp: Duration) -> Option<VideoFrameMetadata> {
        self.connection_context
            .video_frame_metadata_queue
            .lock()
            .iter()
            .rev()
            .find_map(|(frame_timestamp, metadata)| {
                (*frame_timestamp == timestamp).then_some(*metadata)
            })
    }

    /// Origins of the foveal inset received for the frame at `timestamp`, if still queued.
    /// None when that inset has not arrived (yet).
    pub fn foveal_inset_origins(&self, timestamp: Duration) -> Option<[[u16; 2]; 2]> {
        self.connection_context
            .foveal_inset_queue
            .lock()
            .iter()
            .rev()
            .find_map(|(inset_timestamp, inset)| {
                (*inset_timestamp == timestamp).then_some(inset.origins)
            })
    }

    /// Whether an inset for a frame after `timestamp` has arrived. Insets are sent in frame
    /// order, so checking the back of the queue is O(1).
    pub fn foveal_inset_received_after(&self, timestamp: Duration) -> bool {
        self.connection_context
            .foveal_inset_queue
            .lock()
            .back()
            .is_some_and(|(inset_timestamp, _)| *inset_timestamp > timestamp)
    }

    /// Returns the time from receiving this foveal inset to the end of its decode.
    pub fn report_foveal_inset_decoded(&self, timestamp: Duration) -> Option<Duration> {
        self.connection_context
            .foveal_inset_queue
            .lock()
            .iter()
            .rev()
            .find_map(|(inset_timestamp, inset)| {
                (*inset_timestamp == timestamp).then(|| inset.received.elapsed())
            })
    }

    pub fn report_submit(&self, timestamp: Duration, vsync_queue: Duration) {
        dbg_client_core!("report_submit");

        // Compute summary and drop `statistics_manager` before acquiring `statistics_sender`
        // so blocking socket sends never stall 270-360 Hz tracking or decode threads.
        let summary = {
            if let Some(stats) = &mut *self.connection_context.statistics_manager.lock()
                && let Some((summary, avg_latency)) =
                    stats.report_submit_summary(timestamp, vsync_queue)
            {
                self.connection_context.avg_pipeline_latency_ns.store(
                    avg_latency.as_nanos().min(u64::MAX as u128) as u64,
                    std::sync::atomic::Ordering::Release,
                );
                Some(summary)
            } else {
                None
            }
        };
        if let Some(summary) = summary
            && let Some(sender) = &mut *self.connection_context.statistics_sender.lock()
        {
            sender.send_header(&summary).ok();
        }
    }

    pub fn platform(&self) -> Platform {
        self.platform
    }
}

impl Drop for ClientCoreContext {
    fn drop(&mut self) {
        dbg_client_core!("Drop");

        *self.lifecycle_state.write() = LifecycleState::ShuttingDown;

        if let Some(thread) = self.connection_thread.lock().take() {
            thread.join().ok();
        }

        #[cfg(target_os = "android")]
        balvr_system_info::set_wifi_lock(false);
    }
}
