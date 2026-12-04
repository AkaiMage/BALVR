#![allow(clippy::if_same_then_else)]

use crate::{
    ClientCapabilities, ClientCoreEvent, VideoFrameMetadata,
    logging_backend::{LOG_CHANNEL_SENDER, LogMirrorData},
    sockets::AnnouncerSocket,
    statistics::StatisticsManager,
    storage::Config,
};
use balvr_common::{
    AnyhowToCon, BALVR_GIT_COMMIT, ConResult, ConnectionError, LifecycleState, dbg_connection,
    debug, error, info,
    parking_lot::{Condvar, Mutex, RwLock},
    warn,
};
use balvr_packets::{
    AUDIO, ClientConnectionResult, ClientControlPacket, ClientStatistics, ClientStreamConfig,
    ConnectionAcceptedInfo, DESKTOP_VIDEO, DesktopVideoPacketHeader, FOVEAL_INSET_INDEX, HAPTICS,
    Haptics, STATISTICS, ServerControlPacket, StreamConfigPacket, TRACKING, TrackingData, VIDEO,
    VideoFrameKind, VideoPacketHeader, VideoStreamingCapabilities, VideoStreamingCapabilitiesExt,
};
use balvr_session::{SocketProtocol, settings_schema::Switch};
use balvr_sockets::{
    ControlSocketSender, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, PeerType, ProtoControlSocket,
    StreamReceiver, StreamSender, StreamSocketBuilder,
};
use std::{
    collections::VecDeque,
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "android")]
use crate::audio;
#[cfg(not(target_os = "android"))]
use balvr_audio as audio;

const INITIAL_MESSAGE: &str = concat!(
    "Searching for streamer...\n",
    "Open BALVR on your PC then click \"Trust\"\n",
    "next to the device entry",
);
const SUCCESS_CONNECT_MESSAGE: &str = "Successful connection!\nPlease wait...";
const STREAM_STARTING_MESSAGE: &str = "The stream will begin soon\nPlease wait...";
const SERVER_RESTART_MESSAGE: &str = "The streamer is restarting\nPlease wait...";
const SERVER_DISCONNECTED_MESSAGE: &str = "The streamer has disconnected.";
const CONNECTION_TIMEOUT_MESSAGE: &str = "Connection timeout.";

const SOCKET_INIT_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const LISTENER_ACCEPT_TIMEOUT: Duration = Duration::from_millis(250);
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(2);
const CONNECTION_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(4);
const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
/// Delay before reopening an audio stream that failed, so setup errors don't spin.
const AUDIO_RETRY_DELAY: Duration = Duration::from_millis(500);

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream
const VIDEO_FRAME_METADATA_HISTORY_SIZE: usize = 128;
const FOVEAL_INSET_HISTORY_SIZE: usize = 32;

/// `eye_index` is 0 for the left eye and for a side-by-side frame, 1 for the right eye, and
/// `FOVEAL_INSET_INDEX` for the foveal inset.
pub type DecoderCallback = dyn FnMut(Duration, u8, &[u8]) -> bool + Send;
/// Desktop sessions: (stream, timestamp, whole frame, whether the frame holds a key frame, aligned
/// foveation center shift the frame was encoded with, `None` for unfoveated streams).
pub type DesktopDecoderCallback =
    dyn FnMut(u8, Duration, &[u8], bool, Option<[f32; 2]>) -> bool + Send;

#[derive(Clone, Copy)]
pub struct ReceivedFovealInset {
    pub origins: [[u16; 2]; 2],
    pub received: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionPhase {
    #[default]
    Disconnected,
    Connecting,
    Streaming {
        video_paused: bool,
        disconnect_requested: bool,
    },
    Disconnecting,
}

#[derive(Default)]
pub struct ConnectionContext {
    phase: Mutex<ConnectionPhase>,
    phase_notif: Condvar,
    /// Lock-free mirror of `matches!(*phase, ConnectionPhase::Streaming { .. })` for hot loops.
    streaming: AtomicBool,
    /// Lock-free mirror of `matches!(*phase, ConnectionPhase::Streaming { video_paused: true, .. })`.
    video_paused: AtomicBool,
    pub control_sender: Mutex<Option<ControlSocketSender<ClientControlPacket>>>,
    pub tracking_sender: Mutex<Option<StreamSender<TrackingData>>>,
    pub statistics_sender: Mutex<Option<StreamSender<ClientStatistics>>>,
    pub statistics_manager: Mutex<Option<StatisticsManager>>,
    pub decoder_callback: Mutex<Option<Box<DecoderCallback>>>,
    pub desktop_decoder_callback: Mutex<Option<Box<DesktopDecoderCallback>>>,
    pub video_frame_metadata_queue: Mutex<VecDeque<(Duration, VideoFrameMetadata)>>,
    pub foveal_inset_queue: Mutex<VecDeque<(Duration, ReceivedFovealInset)>>,
    pub pc_telemetry: Mutex<Option<balvr_packets::PcTelemetry>>,
    pub pending_notifications: Mutex<VecDeque<balvr_packets::VrNotification>>,
    /// Lock-free mirrors (nanoseconds) for 270-360 Hz head prediction offset reads.
    pub max_prediction_ns: AtomicU64,
    pub avg_pipeline_latency_ns: AtomicU64,
}

impl ConnectionContext {
    fn sync_phase_mirrors(&self, phase: ConnectionPhase) {
        let (is_streaming, is_paused) = match phase {
            ConnectionPhase::Streaming { video_paused, .. } => (true, video_paused),
            _ => (false, false),
        };
        self.streaming.store(is_streaming, Ordering::Release);
        self.video_paused.store(is_paused, Ordering::Release);
    }

    /// Transitions `Disconnected -> Connecting` if `lifecycle_state` is still `Resumed`.
    /// Returns `false` if a disconnect/shutdown was already requested.
    pub fn begin_connecting(&self, lifecycle_state: &RwLock<LifecycleState>) -> bool {
        let lifecycle = lifecycle_state.read();
        if *lifecycle != LifecycleState::Resumed {
            return false;
        }
        let mut phase = self.phase.lock();
        if *phase != ConnectionPhase::Disconnected {
            return false;
        }
        *phase = ConnectionPhase::Connecting;
        self.sync_phase_mirrors(*phase);
        self.phase_notif.notify_all();
        true
    }

    /// Transitions `Connecting -> Streaming` atomically with respect to `lifecycle_state`.
    /// Returns `false` if `request_disconnect()` or a lifecycle transition (`Idle`/`ShuttingDown`)
    /// occurred during the handshake.
    pub fn try_enter_streaming(&self, lifecycle_state: &RwLock<LifecycleState>) -> bool {
        let lifecycle = lifecycle_state.read();
        if *lifecycle != LifecycleState::Resumed {
            return false;
        }
        let mut phase = self.phase.lock();
        if *phase != ConnectionPhase::Connecting {
            return false;
        }
        *phase = ConnectionPhase::Streaming {
            video_paused: false,
            disconnect_requested: false,
        };
        self.sync_phase_mirrors(*phase);
        self.phase_notif.notify_all();
        true
    }

    /// Transitions any active phase into `Disconnecting` and clears hot-path streaming mirrors.
    pub fn begin_disconnect(&self) {
        let mut phase = self.phase.lock();
        if *phase != ConnectionPhase::Disconnected {
            *phase = ConnectionPhase::Disconnecting;
            self.sync_phase_mirrors(*phase);
            self.phase_notif.notify_all();
        }
    }

    /// Clears all per-session channels, telemetry, queues, and prediction atomics, then
    /// transitions to `Disconnected` and wakes any `wait_disconnected` callers.
    pub fn finish_disconnect(&self) {
        self.clear_session_state();
        let mut phase = self.phase.lock();
        *phase = ConnectionPhase::Disconnected;
        self.sync_phase_mirrors(*phase);
        self.phase_notif.notify_all();
    }

    /// Clears all per-session channels, statistics, telemetry, queues, and prediction mirrors.
    pub fn clear_session_state(&self) {
        *self.control_sender.lock() = None;
        *self.tracking_sender.lock() = None;
        *self.statistics_sender.lock() = None;
        *self.statistics_manager.lock() = None;
        *self.pc_telemetry.lock() = None;
        self.pending_notifications.lock().clear();
        self.video_frame_metadata_queue.lock().clear();
        self.foveal_inset_queue.lock().clear();
        self.max_prediction_ns.store(0, Ordering::Relaxed);
        self.avg_pipeline_latency_ns.store(0, Ordering::Relaxed);
        *LOG_CHANNEL_SENDER.lock() = None;
    }

    /// Requests that the active streaming session disconnect and immediately wakes the
    /// connection pipeline thread.
    pub fn request_disconnect(&self) {
        let mut phase = self.phase.lock();
        match &mut *phase {
            ConnectionPhase::Streaming {
                disconnect_requested,
                ..
            } => {
                *disconnect_requested = true;
            }
            ConnectionPhase::Connecting => {
                *phase = ConnectionPhase::Disconnecting;
            }
            ConnectionPhase::Disconnected | ConnectionPhase::Disconnecting => return,
        }
        self.phase_notif.notify_all();
    }

    /// Blocks until a disconnect is requested or the phase leaves `Streaming`.
    pub fn wait_for_disconnect(&self) {
        let mut phase = self.phase.lock();
        while matches!(
            *phase,
            ConnectionPhase::Streaming {
                disconnect_requested: false,
                ..
            }
        ) {
            self.phase_notif.wait(&mut phase);
        }
    }

    /// Blocks until the connection reaches `Disconnected` or `timeout` elapses.
    /// Returns `true` if disconnected, `false` on timeout.
    pub fn wait_disconnected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut phase = self.phase.lock();
        while *phase != ConnectionPhase::Disconnected {
            if self
                .phase_notif
                .wait_until(&mut phase, deadline)
                .timed_out()
            {
                return *phase == ConnectionPhase::Disconnected;
            }
        }
        true
    }

    /// Updates the video-pause flag while streaming. Returns `true` if video was previously
    /// paused (and is now being resumed). Cleared automatically on disconnect.
    pub fn set_video_paused(&self, paused: bool) -> bool {
        let mut phase = self.phase.lock();
        if let ConnectionPhase::Streaming { video_paused, .. } = &mut *phase {
            let was_paused = *video_paused;
            *video_paused = paused;
            self.video_paused.store(paused, Ordering::Release);
            was_paused
        } else {
            self.video_paused.store(false, Ordering::Release);
            false
        }
    }
}

fn set_hud_message(event_queue: &Mutex<VecDeque<ClientCoreEvent>>, message: &str) {
    let message = format!(
        "BALVR {BALVR_GIT_COMMIT}\nhostname: {}\nIP: {}\n\n{message}",
        Config::load().hostname,
        balvr_system_info::local_ip(),
    );

    event_queue
        .lock()
        .push_back(ClientCoreEvent::UpdateHudMessage(message));
}

#[inline]
fn is_streaming(ctx: &ConnectionContext) -> bool {
    ctx.streaming.load(Ordering::Acquire)
}

fn request_idr(ctx: &ConnectionContext) {
    if let Some(sender) = &mut *ctx.control_sender.lock() {
        sender.send(&ClientControlPacket::RequestIdr).ok();
    }
}

fn request_desktop_idr(ctx: &ConnectionContext, stream: u8) {
    if let Some(sender) = &mut *ctx.control_sender.lock() {
        sender
            .send(&ClientControlPacket::DesktopRequestIdr(stream))
            .ok();
    }
}

/// Minimum gap between repeated IDR requests for the same stream while an IDR is already in
/// flight or the decoder's input queue is draining, so saturation does not trigger an IDR storm.
const IDR_REQUEST_COOLDOWN: Duration = Duration::from_millis(250);

#[derive(Default)]
struct IdrGate {
    last_requested: Vec<Option<Instant>>,
}

impl IdrGate {
    fn request(&mut self, stream: u8, now: Instant) -> bool {
        let index = usize::from(stream);
        if self.last_requested.len() <= index {
            self.last_requested.resize(index + 1, None);
        }
        if self.last_requested[index]
            .is_some_and(|last| now.saturating_duration_since(last) < IDR_REQUEST_COOLDOWN)
        {
            return false;
        }
        self.last_requested[index] = Some(now);
        true
    }

    fn rearm(&mut self, stream: u8) {
        if let Some(slot) = self.last_requested.get_mut(usize::from(stream)) {
            *slot = None;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamHealth {
    Healthy,
    Corrupted,
    /// The decoder rejected a frame because its input queue was saturated; hold back dependent
    /// P-frames until an IDR arrives even when `avoid_video_glitching` is false, so the decoder
    /// drains instead of rendering corrupted frames and cascading drops.
    Saturated,
}

#[derive(Clone, Copy)]
enum AssemblyPhase {
    Idle,
    Partial {
        timestamp: Duration,
        key_frame: bool,
    },
}

/// Joins the slices of one desktop stream into whole frames and tracks whether the stream
/// can be decoded or must wait for an IDR.
struct SliceAssembler {
    phase: AssemblyPhase,
    health: StreamHealth,
    buffer: Vec<u8>,
}

#[derive(Debug, PartialEq)]
enum AssembledFrame<'a> {
    /// Single-packet complete frame borrowed directly from the socket buffer (zero-copy).
    Borrowed(&'a [u8]),
    /// Multi-slice frame joined into the assembler's reusable buffer.
    Owned(Vec<u8>),
}

impl Deref for AssembledFrame<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Borrowed(slice) => slice,
            Self::Owned(vec) => vec,
        }
    }
}

#[derive(Debug, PartialEq)]
struct SliceOutcome<'a> {
    /// The whole frame, once its last slice arrived.
    frame: Option<AssembledFrame<'a>>,
    /// `frame` holds an IDR, which a decoder can start on.
    key_frame: bool,
    /// The stream lost data and needs an IDR.
    request_idr: bool,
}

impl SliceAssembler {
    fn new() -> Self {
        Self {
            phase: AssemblyPhase::Idle,
            health: StreamHealth::Corrupted,
            buffer: Vec::new(),
        }
    }

    /// Drops the partial frame; the stream is unusable until the next IDR.
    fn mark_corrupted(&mut self) {
        if self.health != StreamHealth::Saturated {
            self.health = StreamHealth::Corrupted;
        }
        self.buffer.clear();
        self.phase = AssemblyPhase::Idle;
    }

    /// Drops the partial frame and holds back subsequent P-frames until the recovery IDR arrives,
    /// letting the saturated hardware decoder drain its queue instead of decoding corrupted frames.
    fn mark_saturated(&mut self) {
        self.health = StreamHealth::Saturated;
        self.buffer.clear();
        self.phase = AssemblyPhase::Idle;
    }

    /// Hands back a submitted frame's allocation so the next multi-slice frame reuses its capacity.
    fn recycle(&mut self, frame: AssembledFrame<'_>) {
        if let AssembledFrame::Owned(mut frame) = frame
            && self.buffer.capacity() < frame.capacity()
        {
            frame.clear();
            self.buffer = frame;
        }
    }

    fn push<'a>(
        &mut self,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        slice: &'a [u8],
        avoid_video_glitching: bool,
    ) -> SliceOutcome<'a> {
        let mut request_idr = false;

        if let AssemblyPhase::Partial {
            timestamp: pending, ..
        } = self.phase
            && pending != timestamp
            && !self.buffer.is_empty()
        {
            self.mark_corrupted();
            request_idr = true;
            warn!("Dropped incomplete sliced desktop frame");
        }

        if is_idr {
            self.health = StreamHealth::Healthy;
        }

        let blocked = match self.health {
            StreamHealth::Healthy => false,
            StreamHealth::Corrupted => avoid_video_glitching,
            StreamHealth::Saturated => true,
        };
        if blocked && !is_idr {
            return SliceOutcome {
                frame: None,
                key_frame: false,
                request_idr: true,
            };
        }

        // Fast path: single-packet complete frames bypass the staging buffer completely.
        if matches!(self.phase, AssemblyPhase::Idle) && is_frame_complete {
            return SliceOutcome {
                frame: Some(AssembledFrame::Borrowed(slice)),
                key_frame: is_idr,
                request_idr,
            };
        }

        let key_frame = match self.phase {
            AssemblyPhase::Partial {
                timestamp: pending,
                key_frame,
            } if pending == timestamp => key_frame | is_idr,
            _ => {
                self.buffer.clear();
                is_idr
            }
        };
        self.buffer.extend_from_slice(slice);

        if is_frame_complete {
            self.phase = AssemblyPhase::Idle;
            SliceOutcome {
                frame: Some(AssembledFrame::Owned(std::mem::take(&mut self.buffer))),
                key_frame,
                request_idr,
            }
        } else {
            self.phase = AssemblyPhase::Partial {
                timestamp,
                key_frame,
            };
            SliceOutcome {
                frame: None,
                key_frame: false,
                request_idr,
            }
        }
    }
}

fn vr_video_receive_loop(
    ctx: Arc<ConnectionContext>,
    mut video_receiver: StreamReceiver<VideoPacketHeader>,
    avoid_video_glitching: bool,
) {
    #[cfg(target_os = "android")]
    crate::raise_thread_priority();
    let mut assemblers = [SliceAssembler::new(), SliceAssembler::new()];
    let mut idr_gate = IdrGate::default();
    while is_streaming(&ctx) {
        let data = match video_receiver.recv(STREAMING_RECV_TIMEOUT) {
            Ok(data) => data,
            Err(ConnectionError::TryAgain(_)) => continue,
            Err(ConnectionError::Other(e)) => {
                // A dead video socket used to leave the pipeline in
                // Streaming until some other thread timed out.
                warn!("VR video receive loop disconnecting: {e}");
                ctx.request_disconnect();
                return;
            }
        };
        let (header, nal) = match data.get() {
            Ok(pair) => pair,
            Err(e) => {
                warn!("VR video packet decode failed, disconnecting: {e}");
                ctx.request_disconnect();
                return;
            }
        };

        if ctx.video_paused.load(Ordering::Acquire) {
            for assembler in &mut assemblers {
                assembler.mark_saturated();
            }
            continue;
        }

        let eye = match header.kind {
            VideoFrameKind::FovealInset { origins } => {
                // A gap in the shared video stream may have been an H.264 packet. This
                // inset packet itself arrived whole and is still decoded.
                if data.had_packet_loss() {
                    let now = Instant::now();
                    for assembler in &mut assemblers {
                        assembler.mark_corrupted();
                    }
                    if idr_gate.request(0, now) | idr_gate.request(1, now) {
                        request_idr(&ctx);
                        warn!("Network dropped video packet");
                    }
                }
                // The inset is optional and intra-only: it never takes part in IDR
                // recovery, frame metadata or statistics. One packet is one whole inset.
                if !header.is_frame_complete {
                    continue;
                }
                {
                    // Origins must be available before the decoder can return this inset.
                    let queue_mut = &mut *ctx.foveal_inset_queue.lock();
                    queue_mut.push_back((
                        header.timestamp,
                        ReceivedFovealInset {
                            origins,
                            received: Instant::now(),
                        },
                    ));
                    while queue_mut.len() > FOVEAL_INSET_HISTORY_SIZE {
                        queue_mut.pop_front();
                    }
                }
                // A saturated inset decoder only costs this frame's inset.
                if let Some(callback) = &mut *ctx.decoder_callback.lock() {
                    callback(header.timestamp, FOVEAL_INSET_INDEX, nal);
                }
                continue;
            }
            VideoFrameKind::LeftOrSideBySide => 0usize,
            VideoFrameKind::Right => 1usize,
        };

        if data.had_packet_loss() {
            // Both eyes share one video stream, so a lost packet may belong to either eye.
            let now = Instant::now();
            for assembler in &mut assemblers {
                assembler.mark_corrupted();
            }
            if idr_gate.request(0, now) | idr_gate.request(1, now) {
                request_idr(&ctx);
                warn!("Network dropped video packet");
            }
            continue;
        }

        let outcome = assemblers[eye].push(
            header.timestamp,
            header.is_idr,
            header.is_frame_complete,
            nal,
            avoid_video_glitching,
        );
        if outcome.request_idr && idr_gate.request(eye as u8, Instant::now()) {
            request_idr(&ctx);
            warn!("Dropped video packet. Reason: Waiting for IDR frame");
        }
        let Some(frame) = outcome.frame else {
            continue;
        };

        if let Some(stats) = &mut *ctx.statistics_manager.lock() {
            stats.report_eye_frame_received(header.timestamp, eye, frame.len());
            // Anchors video_packet_received to whichever eye arrives first (`get_or_insert`).
            stats.report_video_packet_received(header.timestamp);
        }

        if eye == 0 {
            // Metadata must be available before the decoder can return this frame.
            let queue_mut = &mut *ctx.video_frame_metadata_queue.lock();
            queue_mut.push_back((
                header.timestamp,
                VideoFrameMetadata {
                    view_params: header.global_view_params,
                    foveation_center_shifts: header.foveation_center_shifts,
                    transport_toe_k: header.transport_toe_k,
                },
            ));

            while queue_mut.len() > VIDEO_FRAME_METADATA_HISTORY_SIZE {
                queue_mut.pop_front();
            }
        }

        let submitted = ctx
            .decoder_callback
            .lock()
            .as_mut()
            .is_some_and(|callback| callback(header.timestamp, eye as u8, &frame));
        assemblers[eye].recycle(frame);

        if submitted {
            if outcome.key_frame {
                idr_gate.rearm(eye as u8);
            }
        } else {
            assemblers[eye].mark_saturated();
            if idr_gate.request(eye as u8, Instant::now()) {
                request_idr(&ctx);
                warn!("Dropped video packet. Reason: Decoder saturation");
            }
        }
    }
}

fn desktop_video_receive_loop(
    ctx: Arc<ConnectionContext>,
    mut video_receiver: StreamReceiver<DesktopVideoPacketHeader>,
    avoid_video_glitching: bool,
    report_stats: bool,
) {
    #[cfg(target_os = "android")]
    crate::raise_thread_priority();
    let mut assemblers: Vec<SliceAssembler> = Vec::new();
    let mut idr_gate = IdrGate::default();
    while is_streaming(&ctx) {
        let data = match video_receiver.recv(STREAMING_RECV_TIMEOUT) {
            Ok(data) => data,
            Err(ConnectionError::TryAgain(_)) => continue,
            Err(ConnectionError::Other(e)) => {
                warn!("Desktop video receive loop disconnecting: {e}");
                ctx.request_disconnect();
                return;
            }
        };
        let (header, nal) = match data.get() {
            Ok(pair) => pair,
            Err(e) => {
                warn!("Desktop video packet decode failed, disconnecting: {e}");
                ctx.request_disconnect();
                return;
            }
        };

        if ctx.video_paused.load(Ordering::Acquire) {
            for assembler in &mut assemblers {
                assembler.mark_saturated();
            }
            continue;
        }

        let index = usize::from(header.stream);
        if assemblers.len() <= index {
            assemblers.resize_with(index + 1, SliceAssembler::new);
        }

        if data.had_packet_loss() {
            // All streams share one socket stream: the lost packet may have been any of them.
            let now = Instant::now();
            for (stream, assembler) in assemblers.iter_mut().enumerate() {
                assembler.mark_corrupted();
                if idr_gate.request(stream as u8, now) {
                    request_desktop_idr(&ctx, stream as u8);
                }
            }
            warn!("Network dropped desktop video packet");
            continue;
        }

        let assembler = &mut assemblers[index];
        let outcome = assembler.push(
            header.timestamp,
            header.is_idr,
            header.is_frame_complete,
            nal,
            avoid_video_glitching,
        );
        if outcome.request_idr && idr_gate.request(header.stream, Instant::now()) {
            request_desktop_idr(&ctx, header.stream);
        }
        let Some(frame) = outcome.frame else {
            continue;
        };

        if report_stats && let Some(stats) = &mut *ctx.statistics_manager.lock() {
            stats.report_video_packet_received(header.timestamp);
        }

        let submitted = ctx
            .desktop_decoder_callback
            .lock()
            .as_mut()
            .is_some_and(|callback| {
                callback(
                    header.stream,
                    header.timestamp,
                    &frame,
                    outcome.key_frame,
                    header.foveation_center,
                )
            });
        assembler.recycle(frame);

        if submitted {
            if outcome.key_frame {
                idr_gate.rearm(header.stream);
            }
        } else {
            assembler.mark_saturated();
            if idr_gate.request(header.stream, Instant::now()) {
                request_desktop_idr(&ctx, header.stream);
            }
            warn!(
                "Dropped desktop video packet of stream {}. Reason: Decoder saturation",
                header.stream
            );
        }
    }
}

pub fn connection_lifecycle_loop(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) {
    dbg_connection!("connection_lifecycle_loop: Begin");

    set_hud_message(&event_queue, INITIAL_MESSAGE);

    // Pre-warm the microphone sample rate before binding the TCP listener so cold Android audio
    // HAL init cannot stall the first handshake after accept() and trip the server's timeout.
    let mut cached_mic_sample_rate: Option<u32> = balvr_audio::new_input(None)
        .and_then(|dev| balvr_audio::input_sample_rate(&dev))
        .ok();

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        if *lifecycle_state.read() == LifecycleState::Resumed {
            match connection_pipeline(
                capabilities.clone(),
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                Arc::clone(&event_queue),
                &mut cached_mic_sample_rate,
            ) {
                Ok(()) => (),
                Err(ConnectionError::TryAgain(_)) => {
                    debug!("Transient handshake retry");
                }
                Err(ConnectionError::Other(e)) => {
                    let message = format!("Connection error:\n{e}\nCheck the PC for more details");
                    set_hud_message(&event_queue, &message);
                    error!("Connection error: {e}");
                }
            }
        } else {
            debug!("Skip try connection because the device is sleeping");
        }

        ctx.finish_disconnect();

        thread::sleep(CONNECTION_RETRY_INTERVAL);
    }

    dbg_connection!("connection_lifecycle_loop: End");
}

fn connection_pipeline(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
    cached_mic_sample_rate: &mut Option<u32>,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    let (mut proto_control_socket, server_ip) = {
        let config = Config::load();
        let announcer_socket = AnnouncerSocket::new(&config.hostname).to_con()?;
        let listener_socket =
            balvr_sockets::get_server_listener(LISTENER_ACCEPT_TIMEOUT).to_con()?;
        let mut next_announce = Instant::now();

        loop {
            if *lifecycle_state.write() != LifecycleState::Resumed {
                return Ok(());
            }

            let now = Instant::now();
            if now >= next_announce {
                announcer_socket.announce().ok();
                next_announce = now + ANNOUNCE_INTERVAL;
            }

            if let Ok(pair) = ProtoControlSocket::connect_to(
                SOCKET_INIT_RETRY_INTERVAL,
                PeerType::Server(&listener_socket),
            ) {
                set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                break pair;
            }
        }
    };

    if !ctx.begin_connecting(&lifecycle_state) {
        return Ok(());
    }

    // TODO: Don't fetch cpal sample rate, get directly from AAudio
    let microphone_sample_rate = match *cached_mic_sample_rate {
        Some(rate) => rate,
        None => {
            let rate =
                balvr_audio::input_sample_rate(&balvr_audio::new_input(None).to_con()?).to_con()?;
            *cached_mic_sample_rate = Some(rate);
            rate
        }
    };

    dbg_connection!("connection_pipeline: Send stream capabilities");
    proto_control_socket
        .send(&ClientConnectionResult::ConnectionAccepted(Box::new(
            ConnectionAcceptedInfo {
                client_protocol_id: balvr_common::protocol_id_u64(),
                platform_string: capabilities.platform.to_string(),
                server_ip,
                streaming_capabilities: Some(
                    VideoStreamingCapabilities {
                        default_view_resolution: capabilities.default_view_resolution,
                        max_view_resolution: capabilities.max_view_resolution,
                        refresh_rates: capabilities.refresh_rates,
                        microphone_sample_rate,
                        foveated_encoding: capabilities.foveated_encoding,
                        encoder_high_profile: capabilities.encoder_high_profile,
                        encoder_10_bits: capabilities.encoder_10_bits,
                        encoder_av1: capabilities.encoder_av1,
                        prefer_10bit: capabilities.prefer_10bit,
                        preferred_encoding_gamma: capabilities.preferred_encoding_gamma,
                        prefer_hdr: capabilities.prefer_hdr,
                        ext_str: String::new(),
                    }
                    .with_ext(VideoStreamingCapabilitiesExt {}),
                ),
            },
        )))
        .to_con()?;
    let config_packet =
        proto_control_socket.recv::<StreamConfigPacket>(HANDSHAKE_ACTION_TIMEOUT)?;
    dbg_connection!("connection_pipeline: stream config received");

    let stream_config = config_packet.to_stream_config().to_con()?;

    let streaming_start_event = ClientCoreEvent::StreamingStarted(Box::new(stream_config.clone()));

    let app = stream_config.app();
    let (is_vr, audio_config, game_audio_sample_rate, wired) = match stream_config {
        ClientStreamConfig::Vr(config) => {
            ctx.max_prediction_ns.store(
                Duration::from_millis(config.settings.headset.max_prediction_ms)
                    .as_nanos()
                    .min(u64::MAX as u128) as u64,
                Ordering::Release,
            );
            (
                true,
                config.settings.audio,
                config.negotiated_config.game_audio_sample_rate,
                config.negotiated_config.wired,
            )
        }
        ClientStreamConfig::Desktop(config) => {
            // Desktop frames carry no head pose to predict for.
            ctx.max_prediction_ns.store(0, Ordering::Release);
            (
                false,
                config.settings.audio,
                config.negotiated_config.game_audio_sample_rate,
                config.negotiated_config.wired,
            )
        }
    };

    ctx.avg_pipeline_latency_ns.store(0, Ordering::Release);
    *ctx.statistics_manager.lock() = Some(StatisticsManager::new(
        app.connection.statistics_history_size,
    ));

    let (mut control_sender, mut control_receiver) = proto_control_socket
        .split(STREAMING_RECV_TIMEOUT)
        .to_con()?;

    match control_receiver.recv(HANDSHAKE_ACTION_TIMEOUT) {
        Ok(ServerControlPacket::StartStream) => {
            info!("Stream starting");
            set_hud_message(&event_queue, STREAM_STARTING_MESSAGE);
        }
        Ok(ServerControlPacket::Restarting) => {
            info!("Server restarting");
            set_hud_message(&event_queue, SERVER_RESTART_MESSAGE);
            return Ok(());
        }
        Err(e) => {
            info!("Server disconnected. Cause: {e}");
            set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
            return Ok(());
        }
        _ => {
            info!("Unexpected packet");
            set_hud_message(&event_queue, "Unexpected packet");
            return Ok(());
        }
    }

    let stream_protocol = if wired {
        SocketProtocol::Tcp
    } else {
        app.connection.stream_protocol
    };

    dbg_connection!("connection_pipeline: create StreamSocket");
    let stream_socket_builder = StreamSocketBuilder::listen_for_server(
        Duration::from_secs(1),
        app.connection.stream_port,
        stream_protocol,
        app.connection.dscp,
        app.connection.client_buffer_config,
    )
    .to_con()?;

    dbg_connection!("connection_pipeline: Send StreamReady");
    if let Err(e) = control_sender.send(&ClientControlPacket::StreamReady) {
        info!("Server disconnected. Cause: {e:?}");
        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
        return Ok(());
    }

    dbg_connection!("connection_pipeline: accept connection");
    let mut stream_socket = stream_socket_builder.accept_from_server(
        server_ip,
        app.connection.stream_port,
        app.connection.packet_size as _,
        STREAMING_RECV_TIMEOUT,
    )?;

    info!("Connected to server");

    let avoid_video_glitching = app.connection.avoid_video_glitching;
    ctx.video_frame_metadata_queue.lock().clear();
    ctx.foveal_inset_queue.lock().clear();

    // Subscribe to all streams and open audio devices before publishing Streaming state, so every
    // fallible setup step completes before worker threads start observing `ctx.streaming`.
    let vr_video_receiver = is_vr.then(|| {
        stream_socket.subscribe_to_stream::<VideoPacketHeader>(VIDEO, MAX_UNREAD_PACKETS * 8)
    });
    // Subscribed in both Desktop and VR sessions so in-VR overlay panels receive desktop video
    // over the same stream (blocks with zero CPU when no overlay sidecar is active).
    let desktop_video_receiver = stream_socket
        .subscribe_to_stream::<DesktopVideoPacketHeader>(DESKTOP_VIDEO, MAX_UNREAD_PACKETS * 8);
    let mut game_audio_receiver = stream_socket.subscribe_to_stream(AUDIO, MAX_UNREAD_PACKETS);
    let tracking_sender = stream_socket.request_stream(TRACKING);
    let mut haptics_receiver =
        stream_socket.subscribe_to_stream::<Haptics>(HAPTICS, MAX_UNREAD_PACKETS);
    let statistics_sender = stream_socket.request_stream(STATISTICS);

    let game_audio_setup = match audio_config.game_audio {
        Switch::Enabled(config) => Some((config, balvr_audio::new_output(None).to_con()?)),
        Switch::Disabled => None,
    };
    let microphone_setup = match audio_config.microphone {
        Switch::Enabled(_) => Some((
            balvr_audio::new_input(None).to_con()?,
            stream_socket.request_priority_stream(AUDIO),
        )),
        Switch::Disabled => None,
    };

    let (log_channel_sender, log_channel_receiver) = mpsc::channel();

    // Publish Streaming state before spawning threads so `is_streaming(&ctx)` is already true and
    // no worker can race with `disconnect_requested` reset. Abort cleanly if `request_idle`,
    // `pause`, or `drop` requested disconnect during the handshake.
    if !ctx.try_enter_streaming(&lifecycle_state) {
        return Ok(());
    }

    *ctx.control_sender.lock() = Some(control_sender);
    *ctx.tracking_sender.lock() = Some(tracking_sender);
    *ctx.statistics_sender.lock() = Some(statistics_sender);
    if let Switch::Enabled(filter_level) = app.extra.logging.client_log_report_level {
        *LOG_CHANNEL_SENDER.lock() = Some(LogMirrorData {
            sender: log_channel_sender,
            filter_level,
            debug_groups_config: app.extra.logging.debug_groups,
        });
    }
    event_queue.lock().push_back(streaming_start_event);

    // A sliced frame is several packets. The socket recycles a buffer only after the
    // receive thread drops it, so the pool has to cover a few frames of slices.
    let vr_video_receive_thread = vr_video_receiver.map(|video_receiver| {
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || vr_video_receive_loop(ctx, video_receiver, avoid_video_glitching)
        })
    });
    let desktop_video_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        move || {
            desktop_video_receive_loop(ctx, desktop_video_receiver, avoid_video_glitching, !is_vr)
        }
    });

    let game_audio_thread = if let Some((config, device)) = game_audio_setup {
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                #[cfg(target_os = "android")]
                crate::raise_audio_thread_priority();
                while is_streaming(&ctx) {
                    if balvr_common::show_err(audio::play_audio_loop(
                        || is_streaming(&ctx),
                        &device,
                        2,
                        game_audio_sample_rate,
                        config.buffering.clone(),
                        &mut game_audio_receiver,
                    ))
                    .is_none()
                    {
                        // Setup failures return at once; don't spin on them
                        thread::sleep(AUDIO_RETRY_DELAY);
                    }
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    let microphone_thread = if let Some((device, microphone_sender)) = microphone_setup {
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    let ctx = Arc::clone(&ctx);
                    match audio::record_audio_blocking(
                        Arc::new(move || is_streaming(&ctx)),
                        microphone_sender.clone(),
                        &device,
                        1,
                        false,
                    ) {
                        Ok(()) => break,
                        Err(e) => {
                            error!("Audio record error: {e}");
                            thread::sleep(AUDIO_RETRY_DELAY);

                            continue;
                        }
                    }
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    let haptics_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        move || {
            while is_streaming(&ctx) {
                let data = match haptics_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok(haptics) = data.get_header() else {
                    return;
                };

                event_queue.lock().push_back(ClientCoreEvent::Haptics {
                    device_id: haptics.device_id,
                    duration: haptics.duration,
                    frequency: haptics.frequency,
                    amplitude: haptics.amplitude,
                });
            }
        }
    });

    let control_send_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        move || {
            let mut keepalive_deadline = Instant::now();

            #[cfg(target_os = "android")]
            let mut battery_deadline = Instant::now();
            #[cfg(target_os = "android")]
            let mut motion_trackers_deadline = Instant::now();
            #[cfg(target_os = "android")]
            let mut sent_motion_trackers = None;

            while is_streaming(&ctx) && *lifecycle_state.read() == LifecycleState::Resumed {
                let wait = keepalive_deadline
                    .saturating_duration_since(Instant::now())
                    .min(STREAMING_RECV_TIMEOUT);
                if let Ok(packet) = log_channel_receiver.recv_timeout(wait)
                    && let Some(sender) = &mut *ctx.control_sender.lock()
                    && let Err(e) = sender.send(&packet)
                {
                    info!("Server disconnected. Cause: {e:?}");
                    set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);

                    break;
                }

                if Instant::now() > keepalive_deadline
                    && let Some(sender) = &mut *ctx.control_sender.lock()
                {
                    sender.send(&ClientControlPacket::KeepAlive).ok();

                    keepalive_deadline = Instant::now() + KEEPALIVE_INTERVAL;
                }

                #[cfg(target_os = "android")]
                if Instant::now() > battery_deadline {
                    let (gauge_value, is_plugged) = balvr_system_info::get_battery_status();
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender
                            .send(&ClientControlPacket::Battery(crate::BatteryInfo {
                                device_id: *balvr_common::HEAD_ID,
                                gauge_value,
                                is_plugged,
                            }))
                            .ok();
                    }

                    battery_deadline = Instant::now() + Duration::from_secs(5);
                }

                // Trackers turned on or off show up on the dashboard within a second.
                #[cfg(target_os = "android")]
                if Instant::now() > motion_trackers_deadline {
                    if let Some(trackers) = balvr_system_info::pico_motion_trackers()
                        && sent_motion_trackers.as_ref() != Some(&trackers)
                        && let Some(sender) = &mut *ctx.control_sender.lock()
                        && sender
                            .send(&ClientControlPacket::MotionTrackers(trackers.clone()))
                            .is_ok()
                    {
                        sent_motion_trackers = Some(trackers);
                    }

                    motion_trackers_deadline = Instant::now() + Duration::from_secs(1);
                }
            }

            {
                let lc = lifecycle_state.read();
                if is_streaming(&ctx) && *lc != LifecycleState::Resumed {
                    warn!(
                        "Control send thread exiting due to lifecycle state: {:?}",
                        *lc
                    );
                }
            }
            ctx.request_disconnect();
        }
    });

    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        move || {
            let mut disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            while is_streaming(&ctx) {
                let maybe_packet = control_receiver.recv(STREAMING_RECV_TIMEOUT);

                match maybe_packet {
                    Ok(ServerControlPacket::DecoderConfig(config)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DecoderConfig {
                                codec: config.codec,
                                config_nal: config.config_buffer,
                            });
                    }
                    Ok(ServerControlPacket::Restarting) => {
                        info!("{SERVER_RESTART_MESSAGE}");
                        set_hud_message(&event_queue, SERVER_RESTART_MESSAGE);
                        ctx.request_disconnect();
                    }
                    Ok(ServerControlPacket::RealTimeConfig(config)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::RealTimeConfig(config));
                    }
                    Ok(ServerControlPacket::RefreshRateChanged(refresh_rate)) => {
                        info!("Server changed the refresh rate to {refresh_rate}Hz");
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::RefreshRateChanged(refresh_rate));
                    }
                    Ok(ServerControlPacket::StartStream) => {
                        error!("Unexpected StartStream paceket");
                    }
                    Ok(ServerControlPacket::KeepAlive) => (),
                    Ok(ServerControlPacket::DesktopStreams(streams)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DesktopStreams(streams));
                    }
                    Ok(ServerControlPacket::DesktopDecoderConfig { stream, config }) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DesktopDecoderConfig {
                                stream,
                                codec: config.codec,
                                config_nal: config.config_buffer,
                            });
                    }
                    Ok(ServerControlPacket::DesktopShowSource(show)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DesktopShowSource(show));
                    }
                    Ok(ServerControlPacket::DesktopPlayerStates(states)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DesktopPlayerStates(states));
                    }
                    Ok(ServerControlPacket::PcTelemetry(telemetry)) => {
                        *ctx.pc_telemetry.lock() = Some(telemetry);
                    }
                    Ok(ServerControlPacket::VrNotification(notif)) => {
                        let mut queue = ctx.pending_notifications.lock();
                        if queue.len() >= 16 {
                            queue.pop_front();
                        }
                        queue.push_back(notif);
                    }
                    Ok(
                        ServerControlPacket::Reserved(_) | ServerControlPacket::ReservedBuffer(_),
                    ) => {}
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            info!("{CONNECTION_TIMEOUT_MESSAGE}");
                            set_hud_message(&event_queue, CONNECTION_TIMEOUT_MESSAGE);
                            ctx.request_disconnect();
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("{SERVER_DISCONNECTED_MESSAGE} Cause: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        ctx.request_disconnect();
                    }
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }
        }
    });

    let stream_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        move || {
            // Every stream's packets, audio's too, come through this one thread.
            #[cfg(target_os = "android")]
            crate::raise_audio_thread_priority();
            while is_streaming(&ctx) {
                match stream_socket.recv() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        ctx.request_disconnect();
                    }
                }
            }
        }
    });

    dbg_connection!("connection_pipeline: Unlock streams");

    // Block until a disconnect is requested or the phase leaves Streaming.
    ctx.wait_for_disconnect();

    ctx.begin_disconnect();
    ctx.clear_session_state();

    dbg_connection!("connection_pipeline: Destroying streams");

    // The video thread holds the decoder callbacks while it submits a packet. Join
    // it before dropping them. A callback owns the decoder sink, so
    // this joins the decode thread on the connection thread. The next stream's
    // render thread must not be the one waiting on a stuck GPU queue.
    if let Some(t) = vr_video_receive_thread {
        balvr_common::join_or_detach(t, Duration::from_secs(2), "vr video receive");
    }
    balvr_common::join_or_detach(
        desktop_video_receive_thread,
        Duration::from_secs(2),
        "desktop video receive",
    );
    if let Some(mut callback) = ctx.decoder_callback.try_lock_for(Duration::from_secs(2)) {
        *callback = None;
    } else {
        error!("Decoder callback is still in use; leaving the decode thread running");
    }
    if let Some(mut callback) = ctx
        .desktop_decoder_callback
        .try_lock_for(Duration::from_secs(2))
    {
        *callback = None;
    } else {
        error!("Desktop decoder callback is still in use; leaving the decode threads running");
    }

    event_queue
        .lock()
        .push_back(ClientCoreEvent::StreamingStopped);

    game_audio_thread.join().ok();
    microphone_thread.join().ok();
    haptics_receive_thread.join().ok();
    control_send_thread.join().ok();
    control_receive_thread.join().ok();
    stream_receive_thread.join().ok();

    dbg_connection!("connection_pipeline: End");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: Duration = Duration::from_millis(10);
    const T1: Duration = Duration::from_millis(20);

    #[test]
    fn joins_slices_after_idr() {
        let mut assembler = SliceAssembler::new();
        let first = assembler.push(T0, true, false, &[1, 2], true);
        assert_eq!(
            first,
            SliceOutcome {
                frame: None,
                key_frame: false,
                request_idr: false
            }
        );
        let last = assembler.push(T0, true, true, &[3], true);
        assert_eq!(last.frame, Some(AssembledFrame::Owned(vec![1, 2, 3])));
        assert!(last.key_frame);
        assert!(!last.request_idr);
    }

    #[test]
    fn single_slice_frame_borrows_without_copying() {
        let mut assembler = SliceAssembler::new();
        let payload = [9u8, 8, 7, 6];
        let outcome = assembler.push(T0, true, true, &payload, true);
        assert_eq!(outcome.frame, Some(AssembledFrame::Borrowed(&payload)));
        assert!(outcome.key_frame);
        assert!(!outcome.request_idr);
        assert_eq!(assembler.buffer.capacity(), 0);
        if let Some(frame) = outcome.frame {
            assembler.recycle(frame);
        }
        assert_eq!(assembler.buffer.capacity(), 0);
    }

    #[test]
    fn waits_for_idr_when_avoiding_glitches() {
        let mut assembler = SliceAssembler::new();
        let outcome = assembler.push(T0, false, true, &[1], true);
        assert_eq!(
            outcome,
            SliceOutcome {
                frame: None,
                key_frame: false,
                request_idr: true
            }
        );

        let mut assembler = SliceAssembler::new();
        let frame = assembler.push(T0, false, true, &[1], false);
        assert_eq!(frame.frame, Some(AssembledFrame::Borrowed(&[1])));
        assert!(
            !frame.key_frame,
            "a frame of predicted slices is no key frame"
        );
    }

    #[test]
    fn incomplete_frame_requests_idr() {
        let mut assembler = SliceAssembler::new();
        assembler.push(T0, true, false, &[1], true);
        let outcome = assembler.push(T1, false, true, &[2], true);
        assert_eq!(
            outcome,
            SliceOutcome {
                frame: None,
                key_frame: false,
                request_idr: true
            }
        );
        assert_eq!(
            assembler.push(T1, true, true, &[3], true).frame,
            Some(AssembledFrame::Borrowed(&[3]))
        );
    }

    #[test]
    fn corruption_drops_partial_frame() {
        let mut assembler = SliceAssembler::new();
        assembler.push(T0, true, false, &[1], true);
        assembler.mark_corrupted();
        assert!(assembler.push(T0, false, true, &[2], true).request_idr);
        assert_eq!(
            assembler.push(T1, true, true, &[4], true).frame,
            Some(AssembledFrame::Borrowed(&[4]))
        );
    }

    #[test]
    fn desktop_idr_gate_isolates_streams_coalesces_bursts_and_rearms_on_key_frame() {
        let mut gate = IdrGate::default();
        let start = Instant::now();

        assert!(gate.request(1, start));
        // Burst of saturation drops on stream 1 within the cooldown does not spam IDRs.
        assert!(!gate.request(1, start + Duration::from_millis(11)));
        assert!(!gate.request(1, start + Duration::from_millis(240)));
        // Stream 0 is independent of stream 1's cooldown.
        assert!(gate.request(0, start + Duration::from_millis(20)));
        // Sustained saturation retries once the cooldown passes.
        assert!(gate.request(1, start + IDR_REQUEST_COOLDOWN));
        // Once a key frame is accepted by the decoder, a later drop requests immediately.
        gate.rearm(1);
        assert!(gate.request(1, start + IDR_REQUEST_COOLDOWN + Duration::from_millis(10)));
    }

    #[test]
    fn per_eye_idr_recovery_keeps_saturated_eye_gated_when_other_eye_recovers() {
        let mut assemblers = [SliceAssembler::new(), SliceAssembler::new()];
        let mut gate = IdrGate::default();
        let start = Instant::now();

        // Eye 0 saturates on initial IDR at t=0, requesting an IDR on slot 0.
        let out0 = assemblers[0].push(T0, true, true, &[1], true);
        assert!(out0.key_frame);
        assemblers[0].mark_corrupted();
        assert!(gate.request(0, start));

        // Server responds at t=20ms with an IDR pair; Eye 0 is still saturated while Eye 1 accepts.
        let t_idr = start + Duration::from_millis(20);
        let _ = assemblers[0].push(T1, true, true, &[2], true);
        assemblers[0].mark_corrupted();
        assert!(!gate.request(0, t_idr));

        let out1 = assemblers[1].push(T1, true, true, &[3], true);
        assert!(out1.key_frame);
        gate.rearm(1);

        // Subsequent P-frames on Eye 0 must still be dropped while Eye 1 decodes normally.
        let p0 = assemblers[0].push(Duration::from_millis(30), false, true, &[4], true);
        assert_eq!(p0.frame, None);
        assert!(p0.request_idr);
        let p1 = assemblers[1].push(Duration::from_millis(30), false, true, &[5], true);
        assert_eq!(p1.frame, Some(AssembledFrame::Borrowed(&[5])));

        // Once Eye 0's cooldown expires, it requests a fresh IDR until Eye 0 itself accepts one.
        assert!(gate.request(0, start + IDR_REQUEST_COOLDOWN));
    }

    #[test]
    fn decoder_saturation_holds_back_p_frames_even_when_not_avoiding_glitches() {
        let mut assembler = SliceAssembler::new();
        assert_eq!(
            assembler.push(T0, true, true, &[1], false).frame,
            Some(AssembledFrame::Borrowed(&[1]))
        );
        assembler.mark_saturated();

        // Even with avoid_video_glitching=false, P-frames must be dropped until the recovery IDR.
        let dropped = assembler.push(T1, false, true, &[2], false);
        assert_eq!(dropped.frame, None);
        assert!(dropped.request_idr);

        // Once the recovery IDR arrives, normal decoding resumes immediately.
        let idr = assembler.push(Duration::from_millis(30), true, true, &[3], false);
        assert_eq!(idr.frame, Some(AssembledFrame::Borrowed(&[3])));
        assert!(idr.key_frame);
        let next_p = assembler.push(Duration::from_millis(40), false, true, &[4], false);
        assert_eq!(next_p.frame, Some(AssembledFrame::Borrowed(&[4])));
    }
}
