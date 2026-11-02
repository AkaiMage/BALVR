#![allow(clippy::if_same_then_else)]

use crate::{
    ClientCapabilities, ClientCoreEvent, VideoFrameMetadata,
    logging_backend::{LOG_CHANNEL_SENDER, LogMirrorData},
    sockets::AnnouncerSocket,
    statistics::StatisticsManager,
    storage::Config,
};
use balvr_common::{
    AnyhowToCon, BALVR_GIT_COMMIT, ConResult, ConnectionError, ConnectionState, LifecycleState,
    dbg_connection, debug, error, info,
    parking_lot::{Condvar, Mutex, RwLock, RwLockWriteGuard},
    warn,
};
use balvr_packets::{
    AUDIO, ClientConnectionResult, ClientControlPacket, ClientStatistics, ConnectionAcceptedInfo,
    FOVEAL_INSET_INDEX, HAPTICS, Haptics, STATISTICS, ServerControlPacket, StreamConfigPacket,
    TRACKING, TrackingData, VIDEO, VideoPacketHeader, VideoStreamingCapabilities,
    VideoStreamingCapabilitiesExt,
};
use balvr_session::{SocketProtocol, settings_schema::Switch};
use balvr_sockets::{
    ControlSocketSender, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, PeerType, ProtoControlSocket,
    StreamSender, StreamSocketBuilder,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
const CONNECTION_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream
const VIDEO_FRAME_METADATA_HISTORY_SIZE: usize = 128;
const FOVEAL_INSET_HISTORY_SIZE: usize = 32;

/// `eye_index` is 0 for the left eye and for a side-by-side frame, 1 for the right eye, and
/// `FOVEAL_INSET_INDEX` for the foveal inset.
pub type DecoderCallback = dyn FnMut(Duration, u8, &[u8]) -> bool + Send;

#[derive(Clone, Copy)]
pub struct ReceivedFovealInset {
    pub origins: [[u16; 2]; 2],
    pub received: Instant,
}

#[derive(Default)]
pub struct ConnectionContext {
    pub state: RwLock<ConnectionState>,
    pub disconnected_notif: Condvar,
    pub control_sender: Mutex<Option<ControlSocketSender<ClientControlPacket>>>,
    pub tracking_sender: Mutex<Option<StreamSender<TrackingData>>>,
    pub statistics_sender: Mutex<Option<StreamSender<ClientStatistics>>>,
    pub statistics_manager: Mutex<Option<StatisticsManager>>,
    pub decoder_callback: Mutex<Option<Box<DecoderCallback>>>,
    pub video_frame_metadata_queue: Mutex<VecDeque<(Duration, VideoFrameMetadata)>>,
    pub foveal_inset_queue: Mutex<VecDeque<(Duration, ReceivedFovealInset)>>,
    pub max_prediction: RwLock<Duration>,
    // Set before disconnect_notif is signaled. The streaming wait cannot use
    // the connection state as its condition: that state stays Streaming until
    // the wait returns, so a lost wakeup would park the pipeline forever.
    pub disconnect_requested: AtomicBool,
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

fn is_streaming(ctx: &ConnectionContext) -> bool {
    *ctx.state.read() == ConnectionState::Streaming
}

fn request_disconnect(ctx: &ConnectionContext, notif: &Condvar) {
    ctx.disconnect_requested.store(true, Ordering::Release);
    notif.notify_one();
}

pub fn connection_lifecycle_loop(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) {
    dbg_connection!("connection_lifecycle_loop: Begin");

    set_hud_message(&event_queue, INITIAL_MESSAGE);

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        if *lifecycle_state.read() == LifecycleState::Resumed {
            if let Err(e) = connection_pipeline(
                capabilities.clone(),
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                Arc::clone(&event_queue),
            ) {
                let message = format!("Connection error:\n{e}\nCheck the PC for more details");
                set_hud_message(&event_queue, &message);
                error!("Connection error: {e}");
            }
        } else {
            debug!("Skip try connection because the device is sleeping");
        }

        *ctx.state.write() = ConnectionState::Disconnected;
        ctx.disconnected_notif.notify_all();

        thread::sleep(CONNECTION_RETRY_INTERVAL);
    }

    dbg_connection!("connection_lifecycle_loop: End");
}

fn connection_pipeline(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    let (mut proto_control_socket, server_ip) = {
        let config = Config::load();
        let announcer_socket = AnnouncerSocket::new(&config.hostname).to_con()?;
        let listener_socket =
            balvr_sockets::get_server_listener(HANDSHAKE_ACTION_TIMEOUT).to_con()?;

        loop {
            if *lifecycle_state.write() != LifecycleState::Resumed {
                return Ok(());
            }

            announcer_socket.announce().ok();

            if let Ok(pair) = ProtoControlSocket::connect_to(
                SOCKET_INIT_RETRY_INTERVAL,
                PeerType::Server(&listener_socket),
            ) {
                set_hud_message(&event_queue, SUCCESS_CONNECT_MESSAGE);
                break pair;
            }
        }
    };

    let mut connection_state_lock = ctx.state.write();
    let disconnect_notif = Arc::new(Condvar::new());

    *connection_state_lock = ConnectionState::Connecting;

    // TODO: Don't fetch cpal sample rate, get directly from AAudio
    let microphone_sample_rate =
        balvr_audio::input_sample_rate(&balvr_audio::new_input(None).to_con()?).to_con()?;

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

    let settings = stream_config.settings;
    let negotiated_config = stream_config.negotiated_config;

    *ctx.max_prediction.write() = Duration::from_millis(settings.headset.max_prediction_ms);

    *ctx.statistics_manager.lock() = Some(StatisticsManager::new(
        settings.connection.statistics_history_size,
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

    let stream_protocol = if negotiated_config.wired {
        SocketProtocol::Tcp
    } else {
        settings.connection.stream_protocol
    };

    dbg_connection!("connection_pipeline: create StreamSocket");
    let stream_socket_builder = StreamSocketBuilder::listen_for_server(
        Duration::from_secs(1),
        settings.connection.stream_port,
        stream_protocol,
        settings.connection.dscp,
        settings.connection.client_buffer_config,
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
        settings.connection.stream_port,
        settings.connection.packet_size as _,
        HANDSHAKE_ACTION_TIMEOUT,
    )?;

    info!("Connected to server");

    // A sliced frame is several packets. The socket recycles a buffer only after the
    // receive thread drops it, so the pool has to cover a few frames of slices.
    let mut video_receiver =
        stream_socket.subscribe_to_stream::<VideoPacketHeader>(VIDEO, MAX_UNREAD_PACKETS * 8);
    let mut game_audio_receiver = stream_socket.subscribe_to_stream(AUDIO, MAX_UNREAD_PACKETS);
    let tracking_sender = stream_socket.request_stream(TRACKING);
    let mut haptics_receiver =
        stream_socket.subscribe_to_stream::<Haptics>(HAPTICS, MAX_UNREAD_PACKETS);
    let statistics_sender = stream_socket.request_stream(STATISTICS);

    ctx.video_frame_metadata_queue.lock().clear();
    ctx.foveal_inset_queue.lock().clear();

    let video_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        move || {
            #[cfg(target_os = "android")]
            crate::raise_thread_priority();
            let mut stream_corrupted = true;
            let mut assembly_timestamp = [None; 2];
            let mut assembly: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
            while is_streaming(&ctx) {
                let data = match video_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(data) => data,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => {
                        // A dead video socket used to leave the pipeline in
                        // Streaming until some other thread timed out.
                        request_disconnect(&ctx, &disconnect_notif);
                        return;
                    }
                };
                let Ok((header, nal)) = data.get() else {
                    request_disconnect(&ctx, &disconnect_notif);
                    return;
                };

                if header.eye_index == FOVEAL_INSET_INDEX {
                    // A gap in the shared video stream may have been an H.264 packet. This
                    // inset packet itself arrived whole and is still decoded.
                    if data.had_packet_loss() {
                        stream_corrupted = true;
                        if let Some(sender) = &mut *ctx.control_sender.lock() {
                            sender.send(&ClientControlPacket::RequestIdr).ok();
                        }
                        warn!("Network dropped video packet");
                    }
                    // The inset is optional and intra-only: it never takes part in IDR
                    // recovery, frame metadata or statistics. One packet is one whole inset.
                    let Some(origins) = header.foveal_inset_origins else {
                        continue;
                    };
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
                        callback(header.timestamp, header.eye_index, nal);
                    }
                    continue;
                }

                let eye = usize::from(header.eye_index.min(1));

                if let Some(pending) = assembly_timestamp[eye]
                    && pending != header.timestamp
                    && !assembly[eye].is_empty()
                {
                    assembly[eye].clear();
                    assembly_timestamp[eye] = None;
                    stream_corrupted = true;
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Dropped incomplete sliced frame");
                }

                if data.had_packet_loss() {
                    stream_corrupted = true;
                    assembly[eye].clear();
                    assembly_timestamp[eye] = None;
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Network dropped video packet");
                    continue;
                }

                if header.is_idr {
                    stream_corrupted = false;
                }

                if stream_corrupted && settings.connection.avoid_video_glitching && !header.is_idr {
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Dropped video packet. Reason: Waiting for IDR frame");
                    continue;
                }

                if assembly_timestamp[eye] != Some(header.timestamp) {
                    assembly_timestamp[eye] = Some(header.timestamp);
                    assembly[eye].clear();
                }
                assembly[eye].extend_from_slice(nal);
                if !header.is_frame_complete {
                    continue;
                }

                if let Some(stats) = &mut *ctx.statistics_manager.lock() {
                    stats.report_eye_frame_received(header.timestamp, eye, assembly[eye].len());
                }

                // Both eyes carry the same pose. Recording it twice would consume the
                // metadata entry before the compositor reads it.
                if header.eye_index == 0 {
                    if let Some(stats) = &mut *ctx.statistics_manager.lock() {
                        stats.report_video_packet_received(header.timestamp);
                    }

                    // Metadata must be available before the decoder can return this frame.
                    let queue_mut = &mut *ctx.video_frame_metadata_queue.lock();
                    queue_mut.push_back((
                        header.timestamp,
                        VideoFrameMetadata {
                            view_params: header.global_view_params,
                            foveation_center_shifts: header.foveation_center_shifts,
                        },
                    ));

                    while queue_mut.len() > VIDEO_FRAME_METADATA_HISTORY_SIZE {
                        queue_mut.pop_front();
                    }
                }

                let frame = std::mem::take(&mut assembly[eye]);
                assembly_timestamp[eye] = None;
                let submitted = ctx
                    .decoder_callback
                    .lock()
                    .as_mut()
                    .is_some_and(|callback| callback(header.timestamp, header.eye_index, &frame));

                if !submitted {
                    stream_corrupted = true;
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Dropped video packet. Reason: Decoder saturation")
                }
            }
        }
    });

    let game_audio_thread = if let Switch::Enabled(config) = settings.audio.game_audio {
        let device = balvr_audio::new_output(None).to_con()?;
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    balvr_common::show_err(audio::play_audio_loop(
                        || is_streaming(&ctx),
                        &device,
                        2,
                        negotiated_config.game_audio_sample_rate,
                        config.buffering.clone(),
                        &mut game_audio_receiver,
                    ));
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    let microphone_thread = if matches!(settings.audio.microphone, Switch::Enabled(_)) {
        let device = balvr_audio::new_input(None).to_con()?;

        let microphone_sender = stream_socket.request_stream(AUDIO);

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

    let (log_channel_sender, log_channel_receiver) = mpsc::channel();

    let control_send_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        move || {
            let mut keepalive_deadline = Instant::now();

            #[cfg(target_os = "android")]
            let mut battery_deadline = Instant::now();

            while is_streaming(&ctx) && *lifecycle_state.read() == LifecycleState::Resumed {
                if let Ok(packet) = log_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT)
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
            }

            request_disconnect(&ctx, &disconnect_notif);
        }
    });

    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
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
                        request_disconnect(&ctx, &disconnect_notif);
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
                    Ok(ServerControlPacket::DesktopSources(sources)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DesktopSources(sources));
                    }
                    Ok(
                        ServerControlPacket::Reserved(_) | ServerControlPacket::ReservedBuffer(_),
                    ) => {}
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            info!("{CONNECTION_TIMEOUT_MESSAGE}");
                            set_hud_message(&event_queue, CONNECTION_TIMEOUT_MESSAGE);
                            request_disconnect(&ctx, &disconnect_notif);
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("{SERVER_DISCONNECTED_MESSAGE} Cause: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        request_disconnect(&ctx, &disconnect_notif);
                    }
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }
        }
    });

    let stream_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        move || {
            while is_streaming(&ctx) {
                match stream_socket.recv() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");
                        set_hud_message(&event_queue, SERVER_DISCONNECTED_MESSAGE);
                        request_disconnect(&ctx, &disconnect_notif);
                    }
                }
            }
        }
    });

    *ctx.control_sender.lock() = Some(control_sender);
    *ctx.tracking_sender.lock() = Some(tracking_sender);
    *ctx.statistics_sender.lock() = Some(statistics_sender);
    if let Switch::Enabled(filter_level) = settings.extra.logging.client_log_report_level {
        *LOG_CHANNEL_SENDER.lock() = Some(LogMirrorData {
            sender: log_channel_sender,
            filter_level,
            debug_groups_config: settings.extra.logging.debug_groups,
        });
    }
    event_queue.lock().push_back(streaming_start_event);

    // Threads blocked on the state lock cannot have requested a disconnect yet.
    ctx.disconnect_requested.store(false, Ordering::Release);
    *connection_state_lock = ConnectionState::Streaming;

    dbg_connection!("connection_pipeline: Unlock streams");

    // Unlock CONNECTION_STATE and block until a disconnect is requested.
    // The flag is the condition. The 200 ms wake covers a notify that lands
    // after the flag check and before the condvar wait.
    loop {
        if ctx.disconnect_requested.load(Ordering::Acquire)
            || *connection_state_lock == ConnectionState::Disconnecting
        {
            break;
        }
        let mutex = Mutex::new(());
        let mut guard = mutex.lock();
        let notif = &*disconnect_notif;
        RwLockWriteGuard::unlocked(&mut connection_state_lock, move || {
            notif.wait_for(&mut guard, Duration::from_millis(200));
        });
    }

    *connection_state_lock = ConnectionState::Disconnecting;

    *ctx.control_sender.lock() = None;
    *ctx.tracking_sender.lock() = None;
    *ctx.statistics_sender.lock() = None;
    *LOG_CHANNEL_SENDER.lock() = None;

    // Remove lock to allow threads to properly exit:
    drop(connection_state_lock);

    dbg_connection!("connection_pipeline: Destroying streams");

    // The video thread holds decoder_callback while it submits a packet. Join
    // it before dropping the callback. The callback owns the decoder sink, so
    // this joins the decode thread on the connection thread. The next stream's
    // render thread must not be the one waiting on a stuck GPU queue.
    balvr_common::join_or_detach(
        video_receive_thread,
        Duration::from_secs(2),
        "video receive",
    );
    if let Some(mut callback) = ctx.decoder_callback.try_lock_for(Duration::from_secs(2)) {
        *callback = None;
    } else {
        error!("Decoder callback is still in use; leaving the decode thread running");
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
