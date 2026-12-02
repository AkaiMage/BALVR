//! Desktop streaming: negotiation, settings hashes, and the state of the indexed desktop streams.

use crate::{DecoderLimits, DesktopServerConfig, connection};
use balvr_common::{info, parking_lot::Mutex, warn};
use balvr_packets::{
    DecoderInitializationConfig, DesktopNegotiatedConfig, DesktopStreams, DesktopVideoPacketHeader,
    ServerControlPacket, VideoStreamingCapabilities,
};
use balvr_session::{
    CodecType, DesktopPictureConfig, DesktopSettings, DesktopStreamLayout, H264Profile,
};
use balvr_sockets::ControlSocketSender;
use std::{
    collections::{BTreeMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{
        Arc,
        mpsc::{SyncSender, TrySendError},
    },
    time::Duration,
};

/// Frames whose timestamps are remembered, so pictures of other streams join the same frame.
const RECENT_FRAMES: usize = 16;

/// Encoder knobs of the desktop streams. A change rebuilds the encoders in place.
pub fn compute_desktop_stream_settings_hash(desktop: &DesktopSettings) -> u64 {
    let picture = &desktop.picture;
    let mut h = DefaultHasher::new();
    connection::hash_encoder_config(&picture.encoder_config, &mut h);
    // Slider values stay out. Only the on/off switch changes the correction pass.
    picture.color_correction.enabled().hash(&mut h);
    picture.bitrate.image_corruption_fix.hash(&mut h);
    h.finish()
}

/// Layout, codec, picture format, antialiasing, and adapter. The headset sets its decoders and
/// layers up for these at connect time, so a change reconnects it.
pub fn compute_desktop_contract_hash(desktop: &DesktopSettings) -> u64 {
    let picture = &desktop.picture;
    let enc = &picture.encoder_config;
    let mut h = DefaultHasher::new();
    match picture.layout {
        DesktopStreamLayout::Shared { width, height } => {
            0_u8.hash(&mut h);
            width.hash(&mut h);
            height.hash(&mut h);
        }
        DesktopStreamLayout::PerSource { long_side } => {
            1_u8.hash(&mut h);
            long_side.hash(&mut h);
        }
    }
    (picture.codec as u8).hash(&mut h);
    (enc.h264_profile as u32).hash(&mut h);
    enc.use_10bit.hash(&mut h);
    enc.encoding_gamma.map(f32::to_bits).hash(&mut h);
    enc.hdr.enable.hash(&mut h);
    picture.antialiasing.hash(&mut h);
    picture.frame_blending.hash(&mut h);
    picture.adapter_index.hash(&mut h);
    h.finish()
}

/// Picks what the desktop streams use from the desktop picture settings and what the client
/// supports.
pub fn negotiate(
    picture: &DesktopPictureConfig,
    caps: &VideoStreamingCapabilities,
    game_audio_sample_rate: u32,
    wired: bool,
) -> (DesktopNegotiatedConfig, DesktopServerConfig) {
    let refresh_rate = connection::closest_refresh_rate(&caps.refresh_rates, picture.preferred_fps)
        .unwrap_or(picture.preferred_fps.max(1.0));
    if !caps.refresh_rates.contains(&picture.preferred_fps) {
        warn!("Chosen refresh rate not supported. Using {refresh_rate}Hz");
    }

    let codec = if picture.codec == CodecType::AV1 && !caps.encoder_av1 {
        warn!("AV1 encoding is not supported by the client.");
        CodecType::Hevc
    } else {
        picture.codec
    };

    let enc = &picture.encoder_config;
    let h264_profile = if enc.h264_profile == H264Profile::High && !caps.encoder_high_profile {
        warn!("High profile encoding is not supported by the client.");
        H264Profile::Main
    } else {
        enc.h264_profile
    };

    let mut use_10bit_encoder = enc.use_10bit.unwrap_or(caps.prefer_10bit);
    if use_10bit_encoder && !caps.encoder_10_bits {
        warn!("10 bits encoding is not supported by the client.");
        use_10bit_encoder = false;
    }

    let enable_hdr = enc.hdr.enable.unwrap_or(caps.prefer_hdr);
    let encoding_gamma = enc.encoding_gamma.unwrap_or(caps.preferred_encoding_gamma);

    // A software decoder (forced by this setting) is not described by the hardware limits.
    let decoder_limits = if picture.force_software_decoder {
        None
    } else {
        DecoderLimits::pico_4_enterprise(codec)
    };
    info!("Client decoder limits for {codec:?}: {decoder_limits:?}");

    (
        DesktopNegotiatedConfig {
            refresh_rate_hint: refresh_rate,
            game_audio_sample_rate,
            codec,
            enable_hdr,
            encoding_gamma,
            wired,
        },
        DesktopServerConfig {
            refresh_rate,
            codec,
            h264_profile,
            use_10bit_encoder,
            encoding_gamma,
            enable_hdr,
            decoder_limits,
        },
    )
}

pub type ControlSender = Arc<Mutex<ControlSocketSender<ServerControlPacket>>>;

/// What the headset needs to decode the desktop streams. Kept across connections, so a new
/// connection and an IDR request get it again.
#[derive(Default)]
pub struct DesktopControl {
    streams: Option<DesktopStreams>,
    decoder_configs: BTreeMap<u8, DecoderInitializationConfig>,
    sender: Option<ControlSender>,
}

impl DesktopControl {
    /// Replaces the stream set. Decoder configs of streams that are gone, or whose picture
    /// changed size, are dropped: that stream gets a new encoder, and an IDR request resending
    /// the old config would have the headset build a decoder for an encoder that no longer runs.
    pub fn publish_streams(&mut self, streams: DesktopStreams) {
        let size = |set: &DesktopStreams, stream: u8| {
            set.streams
                .iter()
                .find(|info| info.stream == stream)
                .map(|info| (info.width, info.height))
        };
        let previous = self.streams.as_ref();
        self.decoder_configs.retain(|&stream, _| {
            let now = size(&streams, stream);
            now.is_some() && previous.is_none_or(|previous| size(previous, stream) == now)
        });
        if let Some(sender) = &self.sender {
            sender
                .lock()
                .send(&ServerControlPacket::DesktopStreams(streams.clone()))
                .ok();
        }
        self.streams = Some(streams);
    }

    pub fn set_decoder_config(&mut self, stream: u8, config: DecoderInitializationConfig) {
        if let Some(sender) = &self.sender {
            sender
                .lock()
                .send(&ServerControlPacket::DesktopDecoderConfig {
                    stream,
                    config: config.clone(),
                })
                .ok();
        }
        self.decoder_configs.insert(stream, config);
    }

    /// A headset is streaming. It gets the current stream set now; the decoder configs follow
    /// its IDR request.
    pub fn attach(&mut self, sender: ControlSender) {
        if let Some(streams) = &self.streams {
            sender
                .lock()
                .send(&ServerControlPacket::DesktopStreams(streams.clone()))
                .ok();
        }
        self.sender = Some(sender);
    }

    pub fn detach(&mut self) {
        self.sender = None;
    }

    /// Sends a one-off packet to a streaming headset. Nothing is kept for a later one.
    pub fn send(&self, packet: &ServerControlPacket) {
        if let Some(sender) = &self.sender {
            sender.lock().send(packet).ok();
        }
    }

    pub fn send_decoder_configs(&self) {
        let Some(sender) = &self.sender else {
            return;
        };
        let mut sender = sender.lock();
        for (&stream, config) in &self.decoder_configs {
            sender
                .send(&ServerControlPacket::DesktopDecoderConfig {
                    stream,
                    config: config.clone(),
                })
                .ok();
        }
    }
}

pub struct DesktopVideoPacket {
    pub header: DesktopVideoPacketHeader,
    pub payload: Vec<u8>,
}

/// Send state of one desktop stream.
struct StreamSendState {
    recovery: crate::StreamRecovery,
    /// Bytes of the picture still being sent, by timestamp.
    pending_bytes: Option<(Duration, usize)>,
}

impl Default for StreamSendState {
    fn default() -> Self {
        Self {
            recovery: crate::StreamRecovery::WaitingForIdr,
            pending_bytes: None,
        }
    }
}

struct RecentFrame {
    timestamp: Duration,
    /// A whole picture of this frame was already counted.
    counted: bool,
}

/// What a packet means for statistics and the encoder.
#[derive(Default, Debug, PartialEq)]
pub struct DesktopSendOutcome {
    /// First packet of a new timestamp in any stream.
    pub frame_started: bool,
    /// A picture finished: its bytes, and whether it is the first finished picture of its frame.
    pub picture_complete: Option<(usize, bool)>,
    /// A packet could not be queued. The streams need an IDR.
    pub request_idr: bool,
}

#[derive(Default)]
enum DesktopVideoState {
    #[default]
    Disconnected,
    Connected {
        sender: SyncSender<DesktopVideoPacket>,
        streams: BTreeMap<u8, StreamSendState>,
        recent_frames: VecDeque<RecentFrame>,
    },
}

/// The desktop video queue of the connected headset, with per-stream IDR and loss handling.
#[derive(Default)]
pub struct DesktopVideo(DesktopVideoState);

impl DesktopVideo {
    /// A headset connected. Every stream waits for an IDR again.
    pub fn connect(&mut self, sender: SyncSender<DesktopVideoPacket>) {
        self.0 = DesktopVideoState::Connected {
            sender,
            streams: BTreeMap::new(),
            recent_frames: VecDeque::new(),
        };
    }

    pub fn disconnect(&mut self) {
        self.0 = DesktopVideoState::Disconnected;
    }

    /// Queues one packet. None while no headset is connected.
    pub fn send(
        &mut self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        payload: Vec<u8>,
        avoid_video_glitching: bool,
    ) -> Option<DesktopSendOutcome> {
        let DesktopVideoState::Connected {
            sender,
            streams,
            recent_frames,
        } = &mut self.0
        else {
            return None;
        };
        let mut outcome = DesktopSendOutcome::default();

        let frame_index = match recent_frames
            .iter()
            .position(|frame| frame.timestamp == timestamp)
        {
            Some(index) => index,
            None => {
                outcome.frame_started = true;
                if recent_frames.len() == RECENT_FRAMES {
                    recent_frames.pop_front();
                }
                recent_frames.push_back(RecentFrame {
                    timestamp,
                    counted: false,
                });
                recent_frames.len() - 1
            }
        };

        let state = streams.entry(stream).or_default();

        let bytes = match &mut state.pending_bytes {
            Some((pending_timestamp, bytes)) if *pending_timestamp == timestamp => {
                *bytes += payload.len();
                *bytes
            }
            pending => {
                *pending = Some((timestamp, payload.len()));
                payload.len()
            }
        };
        if is_frame_complete {
            state.pending_bytes = None;
            let frame = &mut recent_frames[frame_index];
            outcome.picture_complete = Some((bytes, !frame.counted));
            frame.counted = true;
        }

        match state
            .recovery
            .on_slice(timestamp, is_idr, is_frame_complete, avoid_video_glitching)
        {
            crate::SliceDecision::Send => {
                let result = sender.try_send(DesktopVideoPacket {
                    header: DesktopVideoPacketHeader {
                        stream,
                        timestamp,
                        is_idr,
                        is_frame_complete,
                        foveation_center,
                    },
                    payload,
                });
                if matches!(result, Err(TrySendError::Full(_))) {
                    state.recovery.on_send_full(timestamp, is_frame_complete);
                    outcome.request_idr = true;
                    warn!("Dropping desktop stream {stream} packet. Reason: Can't push to network");
                }
            }
            crate::SliceDecision::DropBrokenFrame => {}
            crate::SliceDecision::DropWaitingForIdr => {
                warn!("Dropping desktop stream {stream} packet. Reason: Waiting for IDR frame");
            }
        }

        Some(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::{DesktopSendOutcome, DesktopVideo, negotiate};
    use balvr_common::glam::UVec2;
    use balvr_packets::VideoStreamingCapabilities;
    use balvr_session::{CodecType, H264Profile, SessionConfig};
    use std::{sync::mpsc, time::Duration};

    fn caps() -> VideoStreamingCapabilities {
        VideoStreamingCapabilities {
            default_view_resolution: UVec2::new(2160, 2160),
            max_view_resolution: UVec2::new(4096, 4096),
            refresh_rates: vec![72.0, 90.0],
            microphone_sample_rate: 48000,
            foveated_encoding: true,
            encoder_high_profile: false,
            encoder_10_bits: false,
            encoder_av1: false,
            prefer_10bit: true,
            preferred_encoding_gamma: 1.5,
            prefer_hdr: false,
            ext_str: String::new(),
        }
    }

    #[test]
    fn negotiation_follows_desktop_settings_within_client_limits() {
        let mut desktop = SessionConfig::default().to_desktop_settings();
        desktop.picture.preferred_fps = 100.0;
        desktop.picture.codec = CodecType::AV1;
        desktop.picture.encoder_config.h264_profile = H264Profile::High;
        desktop.picture.encoder_config.use_10bit = None;
        desktop.picture.encoder_config.encoding_gamma = None;
        desktop.picture.force_software_decoder = false;

        let (client, server) = negotiate(&desktop.picture, &caps(), 48000, true);

        assert_eq!(server.refresh_rate, 90.0);
        assert_eq!(client.refresh_rate_hint, 90.0);
        // No AV1 decoder on the client: HEVC, with its limits.
        assert_eq!(server.codec, CodecType::Hevc);
        assert_eq!(client.codec, CodecType::Hevc);
        assert!(server.decoder_limits.is_some());
        assert_eq!(server.h264_profile, H264Profile::Main);
        // The client prefers 10-bit but cannot decode it.
        assert!(!server.use_10bit_encoder);
        assert_eq!(server.encoding_gamma, 1.5);
        assert_eq!(client.game_audio_sample_rate, 48000);
        assert!(client.wired);

        desktop.picture.force_software_decoder = true;
        let (_, server) = negotiate(&desktop.picture, &caps(), 0, false);
        assert!(server.decoder_limits.is_none());
    }

    #[test]
    fn a_frame_is_counted_once_across_streams() {
        let (sender, receiver) = mpsc::sync_channel(16);
        let mut video = DesktopVideo::default();
        assert!(
            video
                .send(0, Duration::ZERO, true, true, None, vec![0; 4], true)
                .is_none()
        );
        video.connect(sender);

        let t = Duration::from_millis(10);
        let first = video
            .send(0, t, true, false, None, vec![0; 3], true)
            .unwrap();
        assert_eq!(
            first,
            DesktopSendOutcome {
                frame_started: true,
                ..Default::default()
            }
        );
        let first_done = video
            .send(0, t, true, true, None, vec![0; 2], true)
            .unwrap();
        assert_eq!(first_done.picture_complete, Some((5, true)));
        assert!(!first_done.frame_started);
        // The second stream's picture of the same capture adds to the frame.
        let second = video
            .send(1, t, true, true, None, vec![0; 7], true)
            .unwrap();
        assert_eq!(second.picture_complete, Some((7, false)));
        assert!(!second.frame_started);

        let next = video
            .send(1, t * 2, false, true, None, vec![0; 1], true)
            .unwrap();
        assert!(next.frame_started);
        assert_eq!(next.picture_complete, Some((1, true)));
        assert_eq!(receiver.try_iter().count(), 4);
    }

    #[test]
    fn each_stream_waits_for_its_own_idr() {
        let (sender, receiver) = mpsc::sync_channel(16);
        let mut video = DesktopVideo::default();
        video.connect(sender);

        let t = Duration::from_millis(10);
        video.send(0, t, true, true, None, vec![1], true);
        // Stream 1 has not had an IDR yet: its picture is dropped, stream 0's is not.
        video.send(1, t, false, true, None, vec![2], true);
        video.send(0, t * 2, false, true, None, vec![3], true);
        video.send(1, t * 3, true, true, None, vec![4], true);

        let sent = receiver
            .try_iter()
            .map(|packet| (packet.header.stream, packet.payload[0]))
            .collect::<Vec<_>>();
        assert_eq!(sent, [(0, 1), (0, 3), (1, 4)]);
    }

    #[test]
    fn a_full_queue_drops_the_rest_of_the_picture_and_asks_for_an_idr() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut video = DesktopVideo::default();
        video.connect(sender);

        let t = Duration::from_millis(10);
        assert!(
            !video
                .send(0, t, true, false, None, vec![1], true)
                .unwrap()
                .request_idr
        );
        assert!(
            video
                .send(0, t, true, false, None, vec![2], true)
                .unwrap()
                .request_idr
        );
        receiver.try_recv().unwrap();
        // The rest of the broken picture, then a P-frame, stay off the wire until the next IDR.
        video.send(0, t, true, true, None, vec![3], true);
        video.send(0, t * 2, false, true, None, vec![4], true);
        video.send(0, t * 3, true, true, None, vec![5], true);
        assert_eq!(receiver.try_recv().unwrap().payload, [5]);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn a_stream_that_changes_size_forgets_its_decoder_config() {
        use super::DesktopControl;
        use balvr_packets::{DecoderInitializationConfig, DesktopStreamInfo, DesktopStreams};

        let streams = |sizes: &[(u8, u32, u32)]| DesktopStreams {
            sources: Vec::new(),
            streams: sizes
                .iter()
                .map(|&(stream, width, height)| DesktopStreamInfo {
                    stream,
                    width,
                    height,
                    regions: Vec::new(),
                    foveation: None,
                    views: [1, 1],
                })
                .collect(),
        };
        let config = || DecoderInitializationConfig {
            codec: CodecType::H264,
            config_buffer: Vec::new(),
            ext_str: String::new(),
        };
        let mut control = DesktopControl::default();
        control.publish_streams(streams(&[(0, 2560, 1440), (1, 1920, 1088), (2, 960, 544)]));
        for stream in 0..3 {
            control.set_decoder_config(stream, config());
        }
        // Stream 1 shrinks and stream 2 is gone; only stream 0's encoder still runs.
        control.publish_streams(streams(&[(0, 2560, 1440), (1, 1280, 720)]));
        let kept: Vec<u8> = control.decoder_configs.keys().copied().collect();
        assert_eq!(kept, vec![0]);
    }
}
