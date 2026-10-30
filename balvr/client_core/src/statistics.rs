use balvr_common::SlidingWindowAverage;
use balvr_packets::ClientStatistics;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

struct HistoryFrame {
    input_acquired: Instant,
    video_packet_received: Instant,
    // When each eye's picture finished arriving and decoding, and its encoded size. Only
    // per-eye streams set eye 1.
    eye_received: [Option<Instant>; 2],
    eye_decoded: [Option<Instant>; 2],
    eye_bytes: [usize; 2],
    client_stats: ClientStatistics,
}

/// How much later the right eye's picture got through each stage than the left eye's, in
/// seconds (negative when the right eye was first), and each eye's encoded size.
#[derive(Clone, Copy)]
pub struct EyeSkew {
    pub received: f32,
    pub decoded: f32,
    pub bytes: [usize; 2],
}

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
    max_history_size: usize,
    prev_vsync: Instant,
    total_pipeline_latency_average: SlidingWindowAverage<Duration>,
}

impl StatisticsManager {
    pub fn new(max_history_size: usize) -> Self {
        Self {
            max_history_size,
            history_buffer: VecDeque::new(),
            prev_vsync: Instant::now(),
            total_pipeline_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
        }
    }

    pub fn report_input_acquired(&mut self, target_timestamp: Duration) {
        if !self
            .history_buffer
            .iter()
            .any(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            self.history_buffer.push_front(HistoryFrame {
                input_acquired: Instant::now(),
                // this is just a placeholder because Instant does not have a default value
                video_packet_received: Instant::now(),
                eye_received: [None; 2],
                eye_decoded: [None; 2],
                eye_bytes: [0; 2],
                client_stats: ClientStatistics {
                    target_timestamp,
                    ..Default::default()
                },
            });
        }

        if self.history_buffer.len() > self.max_history_size {
            self.history_buffer.pop_back();
        }
    }

    pub fn report_video_packet_received(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.video_packet_received = Instant::now();
        }
    }

    pub fn report_frame_decoded(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.video_decode =
                Instant::now().saturating_duration_since(frame.video_packet_received);
        }
    }

    pub fn report_eye_frame_received(
        &mut self,
        target_timestamp: Duration,
        eye: usize,
        bytes: usize,
    ) {
        if let Some(frame) = self.frame_mut(target_timestamp) {
            frame.eye_received[eye] = Some(Instant::now());
            frame.eye_bytes[eye] = bytes;
        }
    }

    pub fn report_eye_frame_decoded(&mut self, target_timestamp: Duration, eye: usize) {
        if let Some(frame) = self.frame_mut(target_timestamp) {
            frame.eye_decoded[eye] = Some(Instant::now());
        }
    }

    /// None until both eyes of this frame have arrived and decoded.
    pub fn eye_skew(&self, target_timestamp: Duration) -> Option<EyeSkew> {
        let frame = self
            .history_buffer
            .iter()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)?;
        let skew = |[left, right]: [Option<Instant>; 2]| {
            let (left, right) = (left?, right?);
            Some(if right >= left {
                (right - left).as_secs_f32()
            } else {
                -(left - right).as_secs_f32()
            })
        };
        Some(EyeSkew {
            received: skew(frame.eye_received)?,
            decoded: skew(frame.eye_decoded)?,
            bytes: frame.eye_bytes,
        })
    }

    fn frame_mut(&mut self, target_timestamp: Duration) -> Option<&mut HistoryFrame> {
        self.history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
    }

    pub fn report_compositor_start(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.video_decoder_queue = Instant::now().saturating_duration_since(
                frame.video_packet_received + frame.client_stats.video_decode,
            );
        }
    }

    // vsync_queue is the latency between this call and the vsync. it cannot be measured by BALVR and
    // should be reported by the VR runtime
    pub fn report_submit(&mut self, target_timestamp: Duration, vsync_queue: Duration) {
        let now = Instant::now();

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.rendering = now.saturating_duration_since(
                frame.video_packet_received
                    + frame.client_stats.video_decode
                    + frame.client_stats.video_decoder_queue,
            );
            frame.client_stats.vsync_queue = vsync_queue;
            frame.client_stats.total_pipeline_latency =
                now.saturating_duration_since(frame.input_acquired) + vsync_queue;
            self.total_pipeline_latency_average
                .submit_sample(frame.client_stats.total_pipeline_latency);

            let vsync = now + vsync_queue;
            frame.client_stats.frame_interval = vsync.saturating_duration_since(self.prev_vsync);
            self.prev_vsync = vsync;
        }
    }

    pub fn summary(&self, target_timestamp: Duration) -> Option<ClientStatistics> {
        self.history_buffer
            .iter()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
            .map(|frame| frame.client_stats.clone())
    }

    // latency used for head prediction
    pub fn average_total_pipeline_latency(&self) -> Duration {
        self.total_pipeline_latency_average.get_average()
    }
}
