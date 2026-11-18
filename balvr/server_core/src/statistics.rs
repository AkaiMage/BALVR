use balvr_common::SlidingWindowAverage;
use balvr_events::{BitrateDirectives, EventType, GraphStatistics, StatisticsSummary};
use balvr_packets::ClientStatistics;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const FULL_REPORT_INTERVAL: Duration = Duration::from_millis(500);
const EPS_INTERVAL: Duration = Duration::from_micros(1);

pub struct HistoryFrame {
    target_timestamp: Duration,
    tracking_received: Instant,
    frame_present: Instant,
    frame_composed: Instant,
    frame_encoded: Instant,
    video_packet_bytes: usize,
    total_pipeline_latency: Duration,
    is_desktop: bool,
}

impl Default for HistoryFrame {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            target_timestamp: Duration::ZERO,
            tracking_received: now,
            frame_present: now,
            frame_composed: now,
            frame_encoded: now,
            video_packet_bytes: 0,
            total_pipeline_latency: Duration::ZERO,
            is_desktop: false,
        }
    }
}

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
    max_history_size: usize,
    last_full_report_instant: Instant,
    last_frame_present_instant: Instant,
    last_frame_present_interval: Duration,
    video_packets_total: usize,
    video_packets_partial_sum: usize,
    video_bytes_total: usize,
    video_bytes_partial_sum: usize,
    steamvr_pipeline_frames: f32,
    steamvr_pipeline_latency: Duration,
    motion_to_photon_latency_average: SlidingWindowAverage<Duration>,
    last_vsync_time: Instant,
    frame_interval: Duration,
    last_throughput_directives: BitrateDirectives,
}

impl StatisticsManager {
    // history size used to calculate average total pipeline latency
    pub fn new(
        max_history_size: usize,
        nominal_server_frame_interval: Duration,
        steamvr_pipeline_frames: f32,
    ) -> Self {
        Self {
            history_buffer: VecDeque::new(),
            max_history_size,
            last_full_report_instant: Instant::now(),
            last_frame_present_instant: Instant::now(),
            last_frame_present_interval: Duration::ZERO,
            video_packets_total: 0,
            video_packets_partial_sum: 0,
            video_bytes_total: 0,
            video_bytes_partial_sum: 0,
            steamvr_pipeline_frames,
            steamvr_pipeline_latency: Duration::from_secs_f32(
                steamvr_pipeline_frames * nominal_server_frame_interval.as_secs_f32(),
            ),
            motion_to_photon_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
            last_vsync_time: Instant::now(),
            frame_interval: nominal_server_frame_interval,
            last_throughput_directives: BitrateDirectives::default(),
        }
    }

    /// The server moved to a new frame rate. The vsync estimate and the pipeline latency, which is
    /// a number of frames, follow it.
    pub fn set_frame_interval(&mut self, frame_interval: Duration) {
        self.frame_interval = frame_interval;
        self.steamvr_pipeline_latency =
            Duration::from_secs_f32(self.steamvr_pipeline_frames * frame_interval.as_secs_f32());
    }

    pub fn report_tracking_received(&mut self, target_timestamp: Duration) {
        if !self
            .history_buffer
            .iter()
            .any(|frame| frame.target_timestamp == target_timestamp)
        {
            self.history_buffer.push_front(HistoryFrame {
                target_timestamp,
                tracking_received: Instant::now(),
                ..Default::default()
            });
        }

        if self.history_buffer.len() > self.max_history_size {
            self.history_buffer.pop_back();
        }
    }

    pub fn report_frame_present(&mut self, target_timestamp: Duration, offset: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            let now = Instant::now() - offset;

            self.last_frame_present_interval =
                now.saturating_duration_since(self.last_frame_present_instant);
            self.last_frame_present_instant = now;

            frame.frame_present = now;
        }
    }

    pub fn report_frame_composed(&mut self, target_timestamp: Duration, offset: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.frame_composed = Instant::now() - offset;
        }
    }

    // returns encoding interval
    pub fn report_frame_encoded(
        &mut self,
        target_timestamp: Duration,
        bytes_count: usize,
    ) -> Duration {
        self.video_packets_total += 1;
        self.video_packets_partial_sum += 1;
        self.video_bytes_total += bytes_count;
        self.video_bytes_partial_sum += bytes_count;

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.frame_encoded = Instant::now();

            // The foveal inset of this frame may already have been counted.
            frame.video_packet_bytes += bytes_count;

            frame
                .frame_encoded
                .saturating_duration_since(frame.frame_composed)
        } else {
            Duration::ZERO
        }
    }

    /// Another picture of an already reported frame: the second eye, or another desktop stream.
    pub fn add_frame_bytes(&mut self, target_timestamp: Duration, bytes_count: usize) {
        self.video_bytes_total += bytes_count;
        self.video_bytes_partial_sum += bytes_count;

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.video_packet_bytes += bytes_count;
        }
    }

    /// The first picture of a desktop frame is being sent. A desktop frame has no tracking sample
    /// or compositor, so this opens its history entry and counts as its present.
    pub fn report_desktop_frame_started(&mut self, target_timestamp: Duration) {
        self.report_tracking_received(target_timestamp);
        self.report_frame_present(target_timestamp, Duration::ZERO);
        self.report_frame_composed(target_timestamp, Duration::ZERO);
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.is_desktop = true;
        }
    }

    pub fn report_throughput_stats(&mut self, stats: BitrateDirectives) {
        self.last_throughput_directives = stats;
    }

    // Called every frame. Some statistics are reported once every frame
    // Returns (network latency, game time latency)
    pub fn report_statistics(&mut self, client_stats: ClientStatistics) -> (Duration, Duration) {
        let now = Instant::now();

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == client_stats.target_timestamp)
        {
            let game_time_latency = frame
                .frame_present
                .saturating_duration_since(frame.tracking_received);

            let server_compositor_latency = frame
                .frame_composed
                .saturating_duration_since(frame.frame_present);

            let encoder_latency = frame
                .frame_encoded
                .saturating_duration_since(frame.frame_composed);

            let (network_latency, total_pipeline_latency) = if frame.is_desktop {
                // Desktop frames originate on the PC clock with no client tracking poll: subtract
                // client dwell (receive -> submit) from PC round-trip (first slice sent -> stats
                // received) so clock offset between PC and headset cancels identically.
                let client_dwell = client_stats
                    .total_pipeline_latency
                    .saturating_sub(client_stats.vsync_queue);
                let round_trip = now.saturating_duration_since(frame.frame_composed);
                let net = round_trip.saturating_sub(client_dwell);
                (
                    net,
                    encoder_latency + net + client_stats.total_pipeline_latency,
                )
            } else {
                // The network latency cannot be estimated directly. It is what's left of the total
                // latency after subtracting all other latency intervals.
                let total = client_stats.total_pipeline_latency;
                let net = total.saturating_sub(
                    game_time_latency
                        + server_compositor_latency
                        + encoder_latency
                        + client_stats.video_decode
                        + client_stats.video_decoder_queue
                        + client_stats.rendering
                        + client_stats.vsync_queue,
                );
                (net, total)
            };

            frame.total_pipeline_latency = total_pipeline_latency;
            self.motion_to_photon_latency_average
                .submit_sample(total_pipeline_latency);
            let client_fps =
                1.0 / Duration::max(client_stats.frame_interval, EPS_INTERVAL).as_secs_f32();
            let server_fps =
                1.0 / Duration::max(self.last_frame_present_interval, EPS_INTERVAL).as_secs_f32();

            // The partial sums cover the time since the last report, which runs past the interval
            // when frames stall.
            let since_last_report = now.saturating_duration_since(self.last_full_report_instant);
            if since_last_report > FULL_REPORT_INTERVAL {
                self.last_full_report_instant = now;

                let interval_secs = since_last_report.as_secs_f32();

                balvr_events::send_event(EventType::StatisticsSummary(StatisticsSummary {
                    video_packets_total: self.video_packets_total,
                    video_packets_per_sec: (self.video_packets_partial_sum as f32 / interval_secs)
                        as _,
                    video_mbytes_total: (self.video_bytes_total as f32 / 1e6) as usize,
                    video_mbits_per_sec: self.video_bytes_partial_sum as f32 * 8.
                        / 1e6
                        / interval_secs,
                    total_latency_ms: total_pipeline_latency.as_secs_f32() * 1000.,
                    network_latency_ms: network_latency.as_secs_f32() * 1000.,
                    encode_latency_ms: encoder_latency.as_secs_f32() * 1000.,
                    decode_latency_ms: client_stats.video_decode.as_secs_f32() * 1000.,
                    client_fps: client_fps as _,
                    server_fps: server_fps as _,
                }));

                self.video_packets_partial_sum = 0;
                self.video_bytes_partial_sum = 0;
            }

            let packet_bits = frame.video_packet_bytes as f32 * 8.0;
            let throughput_bps =
                packet_bits / Duration::max(network_latency, EPS_INTERVAL).as_secs_f32();
            let bitrate_bps = packet_bits
                / Duration::max(self.last_frame_present_interval, EPS_INTERVAL).as_secs_f32();

            // todo: use target timestamp in nanoseconds. the dashboard needs to use the first
            // timestamp as the graph time origin.
            balvr_events::send_event(EventType::GraphStatistics(GraphStatistics {
                total_pipeline_latency_s: total_pipeline_latency.as_secs_f32(),
                game_time_s: game_time_latency.as_secs_f32(),
                server_compositor_s: server_compositor_latency.as_secs_f32(),
                encoder_s: encoder_latency.as_secs_f32(),
                network_s: network_latency.as_secs_f32(),
                decoder_s: client_stats.video_decode.as_secs_f32(),
                decoder_queue_s: client_stats.video_decoder_queue.as_secs_f32(),
                client_compositor_s: client_stats.rendering.as_secs_f32(),
                vsync_queue_s: client_stats.vsync_queue.as_secs_f32(),
                client_fps,
                server_fps,
                bitrate_directives: self.last_throughput_directives.clone(),
                throughput_bps,
                bitrate_bps,
            }));

            (network_latency, game_time_latency)
        } else {
            self.motion_to_photon_latency_average
                .submit_sample(client_stats.total_pipeline_latency);
            (Duration::ZERO, Duration::ZERO)
        }
    }

    pub fn motion_to_photon_latency_average(&self) -> Duration {
        self.motion_to_photon_latency_average.get_average()
    }

    pub fn tracker_pose_time_offset(&self) -> Duration {
        // This is the opposite of the client's StatisticsManager::tracker_prediction_offset().
        self.steamvr_pipeline_latency
    }

    // NB: this call is non-blocking, waiting should be done externally
    pub fn duration_until_next_vsync(&mut self) -> Duration {
        let now = Instant::now();

        // update the last vsync if it's too old
        while self.last_vsync_time + self.frame_interval < now {
            self.last_vsync_time += self.frame_interval;
        }

        (self.last_vsync_time + self.frame_interval).saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_statistics_subtracts_client_dwell_from_pc_round_trip() {
        let mut stats = StatisticsManager::new(16, Duration::from_millis(11), 0.0);
        let ts = Duration::from_millis(100);

        stats.report_desktop_frame_started(ts);
        stats.report_frame_encoded(ts, 120_000);
        std::thread::sleep(Duration::from_millis(15));

        // Simulate 5 ms client dwell (3 ms decode + 1 ms queue + 1 ms render) + 4 ms vsync queue.
        let (net, _game) = stats.report_statistics(ClientStatistics {
            target_timestamp: ts,
            frame_interval: Duration::from_millis(11),
            video_decode: Duration::from_millis(3),
            video_decoder_queue: Duration::from_millis(1),
            rendering: Duration::from_millis(1),
            vsync_queue: Duration::from_millis(4),
            total_pipeline_latency: Duration::from_millis(9),
        });
        assert!(
            net >= Duration::from_millis(8),
            "expected round-trip minus 5 ms client dwell >= 8 ms, got {net:?}"
        );
    }
}
