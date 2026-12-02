use balvr_common::{SlidingWindowAverage, info};
use balvr_events::{BitrateDirectives, GraphStatistics, StatisticsSummary};
use balvr_packets::ClientStatistics;

pub struct StatisticsReport {
    pub network_latency: Duration,
    pub game_latency: Duration,
    pub summary: Option<StatisticsSummary>,
    pub graph: Option<GraphStatistics>,
}
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const FULL_REPORT_INTERVAL: Duration = Duration::from_millis(500);
const LATENCY_LOG_INTERVAL: Duration = Duration::from_secs(5);
const EPS_INTERVAL: Duration = Duration::from_micros(1);
/// Closed-loop VSync phase target: land decoded frames ~2.5 ms before the client starts rendering
/// so we absorb encode/USB/decode jitter and per-eye skew (~1.5 ms) without dropping frames while
/// eliminating excess idle wait.
const VSYNC_PHASE_TARGET_QUEUE: Duration = Duration::from_micros(2_500);
const VSYNC_PHASE_DEADBAND: Duration = Duration::from_micros(250);
const VSYNC_PHASE_LATE_GAIN: f32 = 0.04;
const VSYNC_PHASE_EARLY_GAIN: f32 = 0.08;
const VSYNC_PHASE_MAX_LATE_STEP: Duration = Duration::from_micros(250);
const VSYNC_PHASE_MAX_EARLY_STEP: Duration = Duration::from_micros(350);

struct LatencyLogWindow {
    window_start: Instant,
    count: u32,
    unmatched: u32,
    unmatched_total_ms: f64,
    total_ms: f64,
    total_max_ms: f32,
    game_ms: f64,
    comp_ms: f64,
    enc_ms: f64,
    net_ms: f64,
    dec_ms: f64,
    dec_q_ms: f64,
    render_ms: f64,
    vsync_ms: f64,
    server_fps: f64,
    client_fps: f64,
}

impl LatencyLogWindow {
    fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            count: 0,
            unmatched: 0,
            unmatched_total_ms: 0.0,
            total_ms: 0.0,
            total_max_ms: 0.0,
            game_ms: 0.0,
            comp_ms: 0.0,
            enc_ms: 0.0,
            net_ms: 0.0,
            dec_ms: 0.0,
            dec_q_ms: 0.0,
            render_ms: 0.0,
            vsync_ms: 0.0,
            server_fps: 0.0,
            client_fps: 0.0,
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn record_matched(
        &mut self,
        now: Instant,
        total: Duration,
        game: Duration,
        comp: Duration,
        enc: Duration,
        net: Duration,
        dec: Duration,
        dec_q: Duration,
        render: Duration,
        vsync: Duration,
        server_fps: f32,
        client_fps: f32,
    ) {
        let total_ms = total.as_secs_f64() * 1000.0;
        self.count += 1;
        self.total_ms += total_ms;
        self.total_max_ms = self.total_max_ms.max(total_ms as f32);
        self.game_ms += game.as_secs_f64() * 1000.0;
        self.comp_ms += comp.as_secs_f64() * 1000.0;
        self.enc_ms += enc.as_secs_f64() * 1000.0;
        self.net_ms += net.as_secs_f64() * 1000.0;
        self.dec_ms += dec.as_secs_f64() * 1000.0;
        self.dec_q_ms += dec_q.as_secs_f64() * 1000.0;
        self.render_ms += render.as_secs_f64() * 1000.0;
        self.vsync_ms += vsync.as_secs_f64() * 1000.0;
        self.server_fps += server_fps as f64;
        self.client_fps += client_fps as f64;
        self.maybe_flush(now);
    }

    fn record_unmatched(&mut self, now: Instant, total: Duration) {
        self.unmatched += 1;
        self.unmatched_total_ms += total.as_secs_f64() * 1000.0;
        self.maybe_flush(now);
    }

    fn maybe_flush(&mut self, now: Instant) -> Option<String> {
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed < LATENCY_LOG_INTERVAL || (self.count == 0 && self.unmatched == 0) {
            return None;
        }
        let line = self.format_summary(elapsed);
        info!("{line}");
        *self = Self::new(now);
        Some(line)
    }

    fn format_summary(&self, elapsed: Duration) -> String {
        let secs = elapsed.as_secs_f32();
        if self.count == 0 {
            return format!(
                "Latency over {secs:.1} s: 0 matched frames, {} unmatched (total {:.1} ms avg)",
                self.unmatched,
                self.unmatched_total_ms / self.unmatched.max(1) as f64
            );
        }
        let n = self.count as f64;
        let unmatched_suffix = if self.unmatched > 0 {
            format!(
                "; unmatched {} ({:.1} ms avg)",
                self.unmatched,
                self.unmatched_total_ms / self.unmatched as f64
            )
        } else {
            String::new()
        };
        format!(
            "Latency over {secs:.1} s ({} frames): total {:.1} ms (max {:.1}) | game {:.1}, comp {:.1}, enc {:.1}, net {:.1}, dec {:.1}, dec_q {:.1}, render {:.1}, vsync {:.1} ms | fps srv {:.1} / cli {:.1}{unmatched_suffix}",
            self.count,
            self.total_ms / n,
            self.total_max_ms,
            self.game_ms / n,
            self.comp_ms / n,
            self.enc_ms / n,
            self.net_ms / n,
            self.dec_ms / n,
            self.dec_q_ms / n,
            self.render_ms / n,
            self.vsync_ms / n,
            self.server_fps / n,
            self.client_fps / n,
        )
    }
}

enum HistoryFrameKind {
    Vr {
        tracking_received: Instant,
        frame_present: Instant,
        frame_composed: Instant,
        frame_encoded: Instant,
    },
    Desktop {
        started_at: Instant,
        frame_encoded: Instant,
    },
}

pub struct HistoryFrame {
    target_timestamp: Duration,
    kind: HistoryFrameKind,
    video_packet_bytes: usize,
    total_pipeline_latency: Duration,
}

fn find_frame_mut(
    history_buffer: &mut VecDeque<HistoryFrame>,
    target_timestamp: Duration,
) -> Option<&mut HistoryFrame> {
    for frame in history_buffer {
        if frame.target_timestamp == target_timestamp {
            return Some(frame);
        }
        if frame.target_timestamp < target_timestamp {
            return None;
        }
    }
    None
}

impl HistoryFrame {
    fn new_vr(target_timestamp: Duration, now: Instant) -> Self {
        Self {
            target_timestamp,
            kind: HistoryFrameKind::Vr {
                tracking_received: now,
                frame_present: now,
                frame_composed: now,
                frame_encoded: now,
            },
            video_packet_bytes: 0,
            total_pipeline_latency: Duration::ZERO,
        }
    }

    fn new_desktop(target_timestamp: Duration, now: Instant) -> Self {
        Self {
            target_timestamp,
            kind: HistoryFrameKind::Desktop {
                started_at: now,
                frame_encoded: now,
            },
            video_packet_bytes: 0,
            total_pipeline_latency: Duration::ZERO,
        }
    }
}

impl Default for HistoryFrame {
    fn default() -> Self {
        Self::new_vr(Duration::ZERO, Instant::now())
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
    latency_log: LatencyLogWindow,
}

impl StatisticsManager {
    // history size used to calculate average total pipeline latency
    pub fn new(
        max_history_size: usize,
        nominal_server_frame_interval: Duration,
        steamvr_pipeline_frames: f32,
    ) -> Self {
        let now = Instant::now();
        Self {
            history_buffer: VecDeque::new(),
            max_history_size,
            last_full_report_instant: now,
            last_frame_present_instant: now,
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
            last_vsync_time: now,
            frame_interval: nominal_server_frame_interval,
            last_throughput_directives: BitrateDirectives::default(),
            latency_log: LatencyLogWindow::new(now),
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
        // Common case: monotonic tracking timestamps are strictly newer than front(), so skip
        // scanning all 256 HistoryFrames.
        let is_new = match self.history_buffer.front() {
            None => true,
            Some(front) if target_timestamp > front.target_timestamp => true,
            Some(front) if target_timestamp == front.target_timestamp => false,
            Some(_) => !self
                .history_buffer
                .iter()
                .any(|frame| frame.target_timestamp == target_timestamp),
        };
        if is_new {
            self.history_buffer
                .push_front(HistoryFrame::new_vr(target_timestamp, Instant::now()));
        }

        if self.history_buffer.len() > self.max_history_size {
            self.history_buffer.pop_back();
        }
    }

    pub fn report_frame_present(&mut self, target_timestamp: Duration, offset: Duration) {
        if let Some(frame) = find_frame_mut(&mut self.history_buffer, target_timestamp)
            && let HistoryFrameKind::Vr { frame_present, .. } = &mut frame.kind
        {
            let now = Instant::now() - offset;

            self.last_frame_present_interval =
                now.saturating_duration_since(self.last_frame_present_instant);
            self.last_frame_present_instant = now;

            *frame_present = now;
        }
    }

    pub fn report_frame_composed(&mut self, target_timestamp: Duration, offset: Duration) {
        if let Some(frame) = find_frame_mut(&mut self.history_buffer, target_timestamp)
            && let HistoryFrameKind::Vr { frame_composed, .. } = &mut frame.kind
        {
            *frame_composed = Instant::now() - offset;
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

        if let Some(frame) = find_frame_mut(&mut self.history_buffer, target_timestamp) {
            let now = Instant::now();
            // The foveal inset of this frame may already have been counted.
            frame.video_packet_bytes += bytes_count;

            match &mut frame.kind {
                HistoryFrameKind::Vr {
                    frame_composed,
                    frame_encoded,
                    ..
                } => {
                    *frame_encoded = now;
                    now.saturating_duration_since(*frame_composed)
                }
                HistoryFrameKind::Desktop {
                    started_at,
                    frame_encoded,
                } => {
                    *frame_encoded = now;
                    now.saturating_duration_since(*started_at)
                }
            }
        } else {
            Duration::ZERO
        }
    }

    /// Another picture of an already reported frame: the second eye, or another desktop stream.
    pub fn add_frame_bytes(&mut self, target_timestamp: Duration, bytes_count: usize) {
        self.video_bytes_total += bytes_count;
        self.video_bytes_partial_sum += bytes_count;

        if let Some(frame) = find_frame_mut(&mut self.history_buffer, target_timestamp) {
            frame.video_packet_bytes += bytes_count;
        }
    }

    /// The first picture of a desktop frame is being sent. A desktop frame has no tracking sample
    /// or compositor, so this opens its history entry and counts as its present.
    pub fn report_desktop_frame_started(&mut self, target_timestamp: Duration) {
        let now = Instant::now();
        self.last_frame_present_interval =
            now.saturating_duration_since(self.last_frame_present_instant);
        self.last_frame_present_instant = now;

        let is_new = match self.history_buffer.front() {
            None => true,
            Some(front) if target_timestamp > front.target_timestamp => true,
            Some(front) if target_timestamp == front.target_timestamp => false,
            Some(_) => !self
                .history_buffer
                .iter()
                .take_while(|frame| frame.target_timestamp >= target_timestamp)
                .any(|frame| frame.target_timestamp == target_timestamp),
        };
        if is_new {
            self.history_buffer
                .push_front(HistoryFrame::new_desktop(target_timestamp, now));
            if self.history_buffer.len() > self.max_history_size {
                self.history_buffer.pop_back();
            }
        } else if let Some(frame) = find_frame_mut(&mut self.history_buffer, target_timestamp) {
            frame.kind = HistoryFrameKind::Desktop {
                started_at: now,
                frame_encoded: now,
            };
        }
    }

    pub fn report_throughput_stats(&mut self, stats: BitrateDirectives) {
        self.last_throughput_directives = stats;
    }

    // Called every frame. Returns latencies and optional dashboard telemetry so the caller can
    // release the statistics write lock before broadcasting events.
    pub fn report_statistics(&mut self, client_stats: ClientStatistics) -> StatisticsReport {
        let now = Instant::now();

        if let Some(frame) = find_frame_mut(&mut self.history_buffer, client_stats.target_timestamp)
        {
            let (
                is_desktop,
                game_time_latency,
                server_compositor_latency,
                encoder_latency,
                network_latency,
                total_pipeline_latency,
            ) = match frame.kind {
                HistoryFrameKind::Desktop {
                    started_at,
                    frame_encoded,
                } => {
                    let encoder_latency = frame_encoded.saturating_duration_since(started_at);
                    // Desktop frames originate on the PC clock with no client tracking poll: subtract
                    // client dwell (receive -> submit) from PC round-trip (first slice sent -> stats
                    // received) so clock offset between PC and headset cancels identically.
                    let client_dwell = client_stats
                        .total_pipeline_latency
                        .saturating_sub(client_stats.vsync_queue);
                    let round_trip = now.saturating_duration_since(started_at);
                    let net = round_trip.saturating_sub(client_dwell);
                    (
                        true,
                        Duration::ZERO,
                        Duration::ZERO,
                        encoder_latency,
                        net,
                        encoder_latency
                            .saturating_add(net)
                            .saturating_add(client_stats.total_pipeline_latency),
                    )
                }
                HistoryFrameKind::Vr {
                    tracking_received,
                    frame_present,
                    frame_composed,
                    frame_encoded,
                } => {
                    let game_time_latency =
                        frame_present.saturating_duration_since(tracking_received);
                    let server_compositor_latency =
                        frame_composed.saturating_duration_since(frame_present);
                    let encoder_latency = frame_encoded.saturating_duration_since(frame_composed);
                    // The network latency cannot be estimated directly. It is what's left of the total
                    // latency after subtracting all other latency intervals.
                    let total = client_stats.total_pipeline_latency;
                    let known = game_time_latency
                        .saturating_add(server_compositor_latency)
                        .saturating_add(encoder_latency)
                        .saturating_add(client_stats.video_decode)
                        .saturating_add(client_stats.video_decoder_queue)
                        .saturating_add(client_stats.rendering)
                        .saturating_add(client_stats.vsync_queue);
                    let net = total.saturating_sub(known);
                    (
                        false,
                        game_time_latency,
                        server_compositor_latency,
                        encoder_latency,
                        net,
                        total,
                    )
                }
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
            let mut summary = None;
            if since_last_report > FULL_REPORT_INTERVAL {
                self.last_full_report_instant = now;

                let interval_secs = since_last_report.as_secs_f32();

                summary = Some(StatisticsSummary {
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
                });

                self.video_packets_partial_sum = 0;
                self.video_bytes_partial_sum = 0;
            }

            let packet_bits = frame.video_packet_bytes as f32 * 8.0;
            let throughput_bps =
                packet_bits / Duration::max(network_latency, EPS_INTERVAL).as_secs_f32();
            let bitrate_bps = packet_bits
                / Duration::max(self.last_frame_present_interval, EPS_INTERVAL).as_secs_f32();

            if !is_desktop {
                self.steer_vsync_phase(now, client_stats.video_decoder_queue);
                self.latency_log.record_matched(
                    now,
                    total_pipeline_latency,
                    game_time_latency,
                    server_compositor_latency,
                    encoder_latency,
                    network_latency,
                    client_stats.video_decode,
                    client_stats.video_decoder_queue,
                    client_stats.rendering,
                    client_stats.vsync_queue,
                    server_fps,
                    client_fps,
                );
            }

            // todo: use target timestamp in nanoseconds. the dashboard needs to use the first
            // timestamp as the graph time origin.
            let graph = Some(GraphStatistics {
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
            });

            StatisticsReport {
                network_latency,
                game_latency: game_time_latency,
                summary,
                graph,
            }
        } else {
            self.motion_to_photon_latency_average
                .submit_sample(client_stats.total_pipeline_latency);
            self.latency_log
                .record_unmatched(now, client_stats.total_pipeline_latency);
            StatisticsReport {
                network_latency: Duration::ZERO,
                game_latency: Duration::ZERO,
                summary: None,
                graph: None,
            }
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

        // update the last vsync if it's too old; use `<=` so an exact tick hit returns one full
        // period rather than `Duration::ZERO` (which consumers treat as "no VSync info").
        while self.last_vsync_time + self.frame_interval <= now {
            self.last_vsync_time += self.frame_interval;
        }

        (self.last_vsync_time + self.frame_interval).saturating_duration_since(now)
    }

    /// Gently steers the server's VSync grid toward the client's actual refresh phase using
    /// `video_decoder_queue` feedback. Frames sitting too long in the client's decoder queue
    /// nudge the server later; frames arriving with tight margin nudge it earlier.
    fn steer_vsync_phase(&mut self, now: Instant, decoder_queue: Duration) {
        if self.frame_interval.is_zero() || decoder_queue > self.frame_interval {
            return;
        }
        while self.last_vsync_time + self.frame_interval <= now {
            self.last_vsync_time += self.frame_interval;
        }
        if decoder_queue > VSYNC_PHASE_TARGET_QUEUE + VSYNC_PHASE_DEADBAND {
            let excess = decoder_queue - VSYNC_PHASE_TARGET_QUEUE;
            let step = Duration::from_secs_f32(excess.as_secs_f32() * VSYNC_PHASE_LATE_GAIN)
                .min(VSYNC_PHASE_MAX_LATE_STEP);
            self.last_vsync_time += step;
            if self.last_vsync_time > now {
                self.last_vsync_time -= self.frame_interval;
            }
        } else if decoder_queue + VSYNC_PHASE_DEADBAND < VSYNC_PHASE_TARGET_QUEUE {
            let deficit = VSYNC_PHASE_TARGET_QUEUE - decoder_queue;
            let step = Duration::from_secs_f32(deficit.as_secs_f32() * VSYNC_PHASE_EARLY_GAIN)
                .min(VSYNC_PHASE_MAX_EARLY_STEP);
            if let Some(earlier) = self.last_vsync_time.checked_sub(step) {
                self.last_vsync_time = earlier;
            }
            while self.last_vsync_time + self.frame_interval <= now {
                self.last_vsync_time += self.frame_interval;
            }
        }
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
        let report = stats.report_statistics(ClientStatistics {
            target_timestamp: ts,
            frame_interval: Duration::from_millis(11),
            video_decode: Duration::from_millis(3),
            video_decoder_queue: Duration::from_millis(1),
            rendering: Duration::from_millis(1),
            vsync_queue: Duration::from_millis(4),
            total_pipeline_latency: Duration::from_millis(9),
        });
        let net = report.network_latency;
        assert!(
            net >= Duration::from_millis(8),
            "expected round-trip minus 5 ms client dwell >= 8 ms, got {net:?}"
        );
    }

    #[test]
    fn latency_log_window_formats_stage_averages_and_resets() {
        let start = Instant::now();
        let mut window = LatencyLogWindow::new(start);
        window.record_matched(
            start + Duration::from_secs(1),
            Duration::from_millis(40),
            Duration::from_millis(6),
            Duration::from_millis(1),
            Duration::from_millis(5),
            Duration::from_millis(3),
            Duration::from_millis(8),
            Duration::from_millis(1),
            Duration::from_millis(4),
            Duration::from_millis(12),
            90.0,
            90.0,
        );
        window.record_matched(
            start + Duration::from_secs(2),
            Duration::from_millis(44),
            Duration::from_millis(8),
            Duration::from_millis(1),
            Duration::from_millis(5),
            Duration::from_millis(3),
            Duration::from_millis(8),
            Duration::from_millis(1),
            Duration::from_millis(4),
            Duration::from_millis(14),
            90.0,
            90.0,
        );
        let summary = window.maybe_flush(start + LATENCY_LOG_INTERVAL).unwrap();
        assert!(summary.contains("total 42.0 ms (max 44.0)"));
        assert!(summary.contains(
            "game 7.0, comp 1.0, enc 5.0, net 3.0, dec 8.0, dec_q 1.0, render 4.0, vsync 13.0 ms"
        ));
        assert_eq!(window.count, 0);
    }

    #[test]
    fn steer_vsync_phase_shifts_later_on_excess_queue_and_earlier_on_tight_margin() {
        let period = Duration::from_micros(11_111);
        let mut stats = StatisticsManager::new(16, period, 0.0);
        let base = stats.last_vsync_time;
        let now = base + Duration::from_millis(5);

        // Excess queue (5.0 ms > 1.5 ms target) shifts last_vsync_time later.
        stats.steer_vsync_phase(now, Duration::from_millis(5));
        let shifted_later = stats.last_vsync_time;
        assert!(shifted_later > base);
        assert!(shifted_later - base <= VSYNC_PHASE_MAX_LATE_STEP);

        // Within deadband (1.5 ms) produces no shift.
        stats.steer_vsync_phase(now, VSYNC_PHASE_TARGET_QUEUE);
        assert_eq!(stats.last_vsync_time, shifted_later);

        // Tight margin (0.2 ms < 1.5 ms target) shifts last_vsync_time earlier.
        stats.steer_vsync_phase(now, Duration::from_micros(200));
        assert!(stats.last_vsync_time < shifted_later);

        // Outlier stall (> frame_interval) is ignored.
        let before_stall = stats.last_vsync_time;
        stats.steer_vsync_phase(now, Duration::from_millis(30));
        assert_eq!(stats.last_vsync_time, before_stall);
    }
}
