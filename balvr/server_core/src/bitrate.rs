use balvr_common::SlidingWindowAverage;
use balvr_events::BitrateDirectives;
use balvr_session::{
    BitrateAdaptiveFramerateConfig, BitrateConfig, BitrateMode, settings_schema::Switch,
};
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    time::{Duration, Instant},
};

const UPDATE_INTERVAL: Duration = Duration::from_millis(250);
const MIN_ADAPTIVE_BITRATE_BPS: f32 = 5_000_000.0;
const DEFAULT_INITIAL_BITRATE_BPS: f32 = 80_000_000.0;
const MAX_STEP_UP_FACTOR: f32 = 1.25;
const MAX_STEP_UP_ADD_BPS: f32 = 5_000_000.0;
const DECODER_RECOVERY_FACTOR: f32 = 1.03;
const IDLE_UTILIZATION_RATIO: f32 = 0.65;

pub struct DynamicEncoderParams {
    pub bitrate_bps: f32,
    pub framerate: f32,
}

pub struct BitrateManager {
    max_history_size: usize,
    nominal_frame_interval: Duration,
    frame_interval_average: SlidingWindowAverage<Duration>,
    packet_bytes_history: VecDeque<(Duration, usize)>,
    // Capacity probes exclude tiny idle skip-frames on an unloaded link, so static desktop
    // windows do not poison the bandwidth estimate or collapse bitrate before a scroll.
    probe_bytes_average: SlidingWindowAverage<f32>,
    probe_latency_average: SlidingWindowAverage<Duration>,
    network_latency_average: SlidingWindowAverage<Duration>,
    encoder_latency_average: SlidingWindowAverage<Duration>,
    decoder_latency_average: SlidingWindowAverage<Duration>,
    decoder_latency_overstep_count: usize,
    last_frame_instant: Instant,
    last_update_instant: Instant,
    sent_bytes_since_update: usize,
    dynamic_decoder_max_bps: f32,
    decoder_max_bitrate_bps: Option<f32>,
    last_requested_bps: f32,
    has_probe_samples: bool,
    previous_config: Option<BitrateConfig>,
    update_needed: bool,
}

impl BitrateManager {
    pub fn new(max_history_size: usize, initial_framerate: f32) -> Self {
        let now = Instant::now();
        Self::new_at(now, max_history_size, initial_framerate)
    }

    fn new_at(now: Instant, max_history_size: usize, initial_framerate: f32) -> Self {
        let history = max_history_size.max(8);
        let fast_window = history.clamp(8, 32);
        let probe_window = history.clamp(8, 48);
        Self {
            max_history_size: history,
            nominal_frame_interval: Duration::from_secs_f32(1.0 / initial_framerate.max(1.0)),
            frame_interval_average: SlidingWindowAverage::new(
                Duration::from_secs_f32(1.0 / initial_framerate.max(1.0)),
                history,
            ),
            packet_bytes_history: VecDeque::new(),
            probe_bytes_average: SlidingWindowAverage::new(50_000.0, probe_window),
            probe_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                probe_window,
            ),
            network_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                fast_window,
            ),
            encoder_latency_average: SlidingWindowAverage::new(Duration::from_millis(5), history),
            decoder_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                fast_window,
            ),
            decoder_latency_overstep_count: 0,
            last_frame_instant: now,
            last_update_instant: now,
            sent_bytes_since_update: 0,
            dynamic_decoder_max_bps: f32::MAX,
            decoder_max_bitrate_bps: None,
            last_requested_bps: 0.0,
            has_probe_samples: false,
            previous_config: None,
            update_needed: true,
        }
    }

    /// Caps adaptive bitrate at the client's hardware decoder rating when the user has not set a
    /// manual maximum bitrate, so fast links (USB / Wi-Fi 6E) do not overdrive the decoder.
    pub fn with_decoder_limit(mut self, max_bitrate_bps: Option<u64>) -> Self {
        self.decoder_max_bitrate_bps = max_bitrate_bps.map(|bps| bps as f32);
        self
    }

    /// The stream moved to a new frame rate. The measured frame interval catches up on its own as
    /// new frames are presented; the nominal one is what the bitrate is budgeted against until then.
    pub fn set_framerate(&mut self, framerate: f32) {
        self.nominal_frame_interval = Duration::from_secs_f32(1.0 / framerate.max(1.0));
        self.update_needed = true;
    }

    // Note: This is used to calculate the framerate/frame interval. The frame present is the most
    // accurate event for this use.
    pub fn report_frame_present(&mut self, config: &Switch<BitrateAdaptiveFramerateConfig>) {
        let now = Instant::now();

        let interval = now.saturating_duration_since(self.last_frame_instant);
        self.last_frame_instant = now;

        if let Some(config) = config.as_option() {
            let avg_s = self.frame_interval_average.get_average().as_secs_f32();
            if avg_s > 0.0 {
                let interval_ratio = interval.as_secs_f32() / avg_s;
                self.frame_interval_average.submit_sample(interval);

                if interval_ratio > config.framerate_reset_threshold_multiplier
                    || interval_ratio < 1.0 / config.framerate_reset_threshold_multiplier
                {
                    self.frame_interval_average
                        .retain(NonZeroUsize::new(5).unwrap());
                    self.update_needed = true;
                }
            }
        }
    }

    pub fn report_frame_encoded(
        &mut self,
        timestamp: Duration,
        encoder_latency: Duration,
        size_bytes: usize,
    ) {
        self.encoder_latency_average.submit_sample(encoder_latency);
        self.sent_bytes_since_update = self.sent_bytes_since_update.saturating_add(size_bytes);
        self.packet_bytes_history.push_back((timestamp, size_bytes));
        while self.packet_bytes_history.len() > self.max_history_size {
            self.packet_bytes_history.pop_front();
        }
    }

    /// Another picture of an already reported frame: the second eye, or another desktop stream.
    pub fn add_frame_bytes(&mut self, timestamp: Duration, size_bytes: usize) {
        self.sent_bytes_since_update = self.sent_bytes_since_update.saturating_add(size_bytes);
        if let Some((_, bytes)) = self
            .packet_bytes_history
            .iter_mut()
            .rev()
            .find(|(history_timestamp, _)| *history_timestamp == timestamp)
        {
            *bytes += size_bytes;
        }
    }

    fn is_network_congested(&self, config: &BitrateMode, latency: Duration) -> bool {
        if let BitrateMode::Adaptive {
            max_network_latency_ms: Switch::Enabled(max_ms),
            ..
        } = config
        {
            return latency > Duration::from_millis(*max_ms);
        }
        latency > self.nominal_frame_interval.max(Duration::from_millis(12))
    }

    fn estimated_active_bps(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.last_update_instant);
        let sent_bps = if elapsed >= Duration::from_millis(50) && self.sent_bytes_since_update > 0 {
            self.sent_bytes_since_update as f32 * 8.0 / elapsed.as_secs_f32()
        } else {
            0.0
        };
        let probe_bps = if self.has_probe_samples {
            self.probe_bytes_average.get_average() * 8.0
                / self.nominal_frame_interval.as_secs_f32().max(1e-4)
        } else {
            0.0
        };
        let measured = sent_bps.max(probe_bps);
        if self.last_requested_bps > 0.0 {
            if measured > 0.0 {
                measured.clamp(self.last_requested_bps * 0.5, self.last_requested_bps * 1.25)
            } else {
                self.last_requested_bps
            }
        } else if measured > 0.0 {
            measured
        } else {
            DEFAULT_INITIAL_BITRATE_BPS
        }
    }

    // decoder_latency is used to learn a suitable maximum bitrate bound to avoid decoder runaway
    // latency
    pub fn report_frame_latencies(
        &mut self,
        config: &BitrateMode,
        timestamp: Duration,
        network_latency: Duration,
        decoder_latency: Duration,
    ) {
        self.report_frame_latencies_at(
            Instant::now(),
            config,
            timestamp,
            network_latency,
            decoder_latency,
        );
    }

    fn report_frame_latencies_at(
        &mut self,
        now: Instant,
        config: &BitrateMode,
        timestamp: Duration,
        network_latency: Duration,
        decoder_latency: Duration,
    ) {
        if network_latency.is_zero() {
            return;
        }

        // Unreliable statistics packets or multi-stream desktop decodes can arrive out of order;
        // remove the matching timestamp without discarding newer in-flight frames.
        let Some(pos) = self
            .packet_bytes_history
            .iter()
            .position(|&(history_timestamp, _)| history_timestamp == timestamp)
        else {
            return;
        };
        let (_, size_bytes) = self.packet_bytes_history.remove(pos).unwrap();

        self.network_latency_average.submit_sample(network_latency);
        self.decoder_latency_average.submit_sample(decoder_latency);

        let nominal_s = self.nominal_frame_interval.as_secs_f32().max(1e-4);
        let frame_rate_bps = size_bytes as f32 * 8.0 / nominal_s;
        let inst_throughput_bps =
            size_bytes as f32 * 8.0 / network_latency.as_secs_f32().max(1e-5);
        let congested = self.is_network_congested(config, network_latency);

        if !self.has_probe_samples
            || congested
            || self.last_requested_bps <= 0.0
            || frame_rate_bps >= self.last_requested_bps * IDLE_UTILIZATION_RATIO
            || inst_throughput_bps >= self.last_requested_bps
        {
            if !self.has_probe_samples {
                let window = self.max_history_size.clamp(8, 48);
                self.probe_bytes_average = SlidingWindowAverage::new(size_bytes as f32, window);
                self.probe_latency_average = SlidingWindowAverage::new(network_latency, window);
                self.has_probe_samples = true;
            } else {
                self.probe_bytes_average.submit_sample(size_bytes as f32);
                self.probe_latency_average.submit_sample(network_latency);
            }
        }

        if let BitrateMode::Adaptive {
            decoder_latency_limiter: Switch::Enabled(limiter),
            ..
        } = config
        {
            let max_decoder = Duration::from_millis(limiter.max_decoder_latency_ms);
            if decoder_latency > max_decoder {
                self.decoder_latency_overstep_count += 1;

                if self.decoder_latency_overstep_count >= limiter.latency_overstep_frames.max(1) {
                    let active_bps = self.estimated_active_bps(now);
                    let base_bps = f32::min(self.dynamic_decoder_max_bps, active_bps);
                    let severity = (max_decoder.as_secs_f32()
                        / decoder_latency.as_secs_f32().max(1e-4))
                    .clamp(0.70, 0.99);
                    let factor = f32::min(limiter.latency_overstep_multiplier, severity)
                        .clamp(0.70, 0.99);
                    self.dynamic_decoder_max_bps =
                        (base_bps * factor).max(MIN_ADAPTIVE_BITRATE_BPS);
                    self.update_needed = true;
                    self.decoder_latency_overstep_count = 0;
                }
            } else {
                self.decoder_latency_overstep_count =
                    self.decoder_latency_overstep_count.saturating_sub(1);
            }
        }
    }

    pub fn get_encoder_params(
        &mut self,
        config: &BitrateConfig,
    ) -> Option<(DynamicEncoderParams, BitrateDirectives)> {
        self.get_encoder_params_at(Instant::now(), config)
    }

    fn get_encoder_params_at(
        &mut self,
        now: Instant,
        config: &BitrateConfig,
    ) -> Option<(DynamicEncoderParams, BitrateDirectives)> {
        if self.previous_config.as_ref() != Some(config) {
            self.previous_config = Some(config.clone());
        } else if !self.update_needed
            && (now < self.last_update_instant + UPDATE_INTERVAL
                || matches!(config.mode, BitrateMode::ConstantMbps(_)))
        {
            return None;
        }

        let elapsed = now.saturating_duration_since(self.last_update_instant);
        let actual_sent_bps = if elapsed >= Duration::from_millis(20) {
            self.sent_bytes_since_update as f32 * 8.0 / elapsed.as_secs_f32()
        } else {
            0.0
        };
        self.last_update_instant = now;
        self.sent_bytes_since_update = 0;
        self.update_needed = false;

        let frame_interval = if config.adapt_to_framerate.enabled() {
            self.frame_interval_average.get_average()
        } else {
            self.nominal_frame_interval
        };

        let mut bitrate_directives = BitrateDirectives::default();

        let bitrate_bps = match &config.mode {
            BitrateMode::ConstantMbps(bitrate_mbps) => {
                let bps = *bitrate_mbps as f32 * 1e6;
                self.last_requested_bps = bps;
                bps
            }
            BitrateMode::Adaptive {
                saturation_multiplier,
                max_throughput_mbps,
                min_throughput_mbps,
                max_network_latency_ms,
                encoder_latency_limiter,
                decoder_latency_limiter,
            } => {
                let ceiling_bps = if let Switch::Enabled(max) = max_throughput_mbps {
                    *max as f32 * 1e6
                } else if let Some(decoder_max_bps) = self.decoder_max_bitrate_bps {
                    decoder_max_bps
                } else {
                    f32::MAX
                };
                let initial_bps = if ceiling_bps < f32::MAX {
                    (ceiling_bps * 0.5)
                        .clamp(30_000_000.0, 150_000_000.0)
                        .min(ceiling_bps)
                } else {
                    DEFAULT_INITIAL_BITRATE_BPS
                };
                let prev_bps = if self.last_requested_bps > 0.0 {
                    self.last_requested_bps
                } else {
                    initial_bps
                };

                let mut throughput_bps = if !self.has_probe_samples {
                    prev_bps
                } else {
                    let probe_bytes = self.probe_bytes_average.get_average();
                    let probe_latency_s =
                        self.probe_latency_average.get_average().as_secs_f32().max(1e-4);
                    let raw_throughput_bps =
                        probe_bytes * 8.0 * saturation_multiplier / probe_latency_s;
                    bitrate_directives.scaled_calculated_throughput_bps = Some(raw_throughput_bps);

                    let net_avg = self.network_latency_average.get_average();
                    let congested = self.is_network_congested(&config.mode, net_avg);
                    let under_utilized = elapsed >= Duration::from_millis(50)
                        && actual_sent_bps < prev_bps * IDLE_UTILIZATION_RATIO;

                    let target_bps = if !congested && under_utilized {
                        // Static / quiet content did not fill the encoder's budget while the
                        // network stayed healthy: hold headroom ready for sudden motion.
                        if actual_sent_bps >= prev_bps * 0.5 {
                            raw_throughput_bps.max(prev_bps)
                        } else {
                            prev_bps
                        }
                    } else {
                        raw_throughput_bps
                    };
                    let max_step_up = prev_bps * MAX_STEP_UP_FACTOR + MAX_STEP_UP_ADD_BPS;
                    target_bps.min(max_step_up)
                };

                if let Switch::Enabled(limiter) = decoder_latency_limiter {
                    let max_decoder_s = limiter.max_decoder_latency_ms as f32 / 1000.0;
                    if self.dynamic_decoder_max_bps < ceiling_bps
                        && self.decoder_latency_overstep_count == 0
                        && self.decoder_latency_average.get_average().as_secs_f32()
                            < max_decoder_s * 0.6
                        && prev_bps >= self.dynamic_decoder_max_bps * 0.9
                    {
                        self.dynamic_decoder_max_bps =
                            (self.dynamic_decoder_max_bps * DECODER_RECOVERY_FACTOR)
                                .min(ceiling_bps);
                    }
                    throughput_bps = f32::min(throughput_bps, self.dynamic_decoder_max_bps);
                    if self.dynamic_decoder_max_bps < f32::MAX {
                        bitrate_directives.decoder_latency_limiter_bps =
                            Some(self.dynamic_decoder_max_bps);
                    }
                }

                if self.has_probe_samples {
                    let net_avg = self.network_latency_average.get_average();
                    let net_s = net_avg.as_secs_f32().max(1e-4);
                    if let Switch::Enabled(max_ms) = max_network_latency_ms {
                        let max_s = *max_ms as f32 / 1000.0;
                        let max_bps = prev_bps * (max_s / net_s);
                        bitrate_directives.network_latency_limiter_bps = Some(max_bps);
                        if net_s > max_s {
                            throughput_bps = f32::min(throughput_bps, max_bps);
                        }
                    } else if self.is_network_congested(&config.mode, net_avg) {
                        let budget_s = self
                            .nominal_frame_interval
                            .max(Duration::from_millis(12))
                            .as_secs_f32();
                        throughput_bps = f32::min(throughput_bps, prev_bps * (budget_s / net_s));
                    }
                }

                if let Switch::Enabled(limiter) = encoder_latency_limiter {
                    let saturation = self.encoder_latency_average.get_average().as_secs_f32()
                        / self.nominal_frame_interval.as_secs_f32().max(1e-4);
                    if saturation > 0.0 {
                        let max_bps =
                            throughput_bps * limiter.max_saturation_multiplier / saturation;
                        bitrate_directives.encoder_latency_limiter_bps = Some(max_bps);
                        if saturation > limiter.max_saturation_multiplier {
                            throughput_bps = f32::min(throughput_bps, max_bps);
                        }
                    }
                }

                if let Switch::Enabled(max) = max_throughput_mbps {
                    let max_bps = *max as f32 * 1e6;
                    throughput_bps = f32::min(throughput_bps, max_bps);
                    bitrate_directives.manual_max_throughput_bps = Some(max_bps);
                } else if let Some(decoder_max_bps) = self.decoder_max_bitrate_bps {
                    throughput_bps = f32::min(throughput_bps, decoder_max_bps);
                    bitrate_directives.manual_max_throughput_bps = Some(decoder_max_bps);
                }
                if let Switch::Enabled(min) = min_throughput_mbps {
                    let min_bps = *min as f32 * 1e6;
                    throughput_bps = f32::max(throughput_bps, min_bps);
                    bitrate_directives.manual_min_throughput_bps = Some(min_bps);
                } else {
                    throughput_bps = f32::max(throughput_bps, MIN_ADAPTIVE_BITRATE_BPS.min(ceiling_bps));
                }

                self.last_requested_bps = throughput_bps;
                throughput_bps
            }
        };

        bitrate_directives.requested_bitrate_bps = bitrate_bps;

        Some((
            DynamicEncoderParams {
                bitrate_bps,
                framerate: 1.0 / f32::min(frame_interval.as_secs_f32().max(1e-4), 1.0),
            },
            bitrate_directives,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_session::{DecoderLatencyLimiter, EncoderLatencyLimiter};

    fn adaptive_config(max_mbps: Switch<u64>) -> BitrateConfig {
        BitrateConfig {
            mode: BitrateMode::Adaptive {
                saturation_multiplier: 0.95,
                max_throughput_mbps: max_mbps,
                min_throughput_mbps: Switch::Disabled,
                max_network_latency_ms: Switch::Disabled,
                encoder_latency_limiter: Switch::Enabled(EncoderLatencyLimiter {
                    max_saturation_multiplier: 0.9,
                }),
                decoder_latency_limiter: Switch::Enabled(DecoderLatencyLimiter {
                    max_decoder_latency_ms: 30,
                    latency_overstep_frames: 5,
                    latency_overstep_multiplier: 0.95,
                }),
            },
            adapt_to_framerate: Switch::Disabled,
            history_size: 32,
            image_corruption_fix: false,
        }
    }

    #[test]
    fn still_desktop_frames_hold_bitrate_instead_of_collapsing_before_motion() {
        let mut now = Instant::now();
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 32, 90.0).with_decoder_limit(Some(220_000_000));

        // Initial cold-start bitrate is half the 220 Mbps decoder ceiling (110 Mbps).
        let (init, _) = mgr.get_encoder_params_at(now, &cfg).unwrap();
        assert!((init.bitrate_bps - 110e6).abs() < 1e3);

        // Ramp up during active scrolling (~220 KB frames at 90 Hz, 2.5 ms network RTT) to 220 Mbps.
        let mut ts = Duration::from_millis(10);
        for _ in 0..6 {
            for _ in 0..22 {
                now += Duration::from_millis(11);
                ts += Duration::from_millis(11);
                mgr.report_frame_encoded(ts, Duration::from_millis(2), 240_000);
                mgr.report_frame_latencies_at(
                    now,
                    &cfg.mode,
                    ts,
                    Duration::from_micros(2500),
                    Duration::from_millis(5),
                );
            }
            mgr.get_encoder_params_at(now + Duration::from_millis(10), &cfg);
            now += Duration::from_millis(10);
        }
        let (peaked, _) = mgr
            .get_encoder_params_at(now + UPDATE_INTERVAL, &cfg)
            .unwrap();
        now += UPDATE_INTERVAL;
        assert!(
            (peaked.bitrate_bps - 220e6).abs() < 1e5,
            "expected ramp to 220 Mbps decoder limit, got {}",
            peaked.bitrate_bps
        );

        // Sit on a static desktop for 5 seconds sending tiny 2 KB P-frames with healthy 2 ms RTT.
        for _ in 0..20 {
            for _ in 0..5 {
                now += Duration::from_millis(50);
                ts += Duration::from_millis(50);
                mgr.report_frame_encoded(ts, Duration::from_millis(1), 2_000);
                mgr.report_frame_latencies_at(
                    now,
                    &cfg.mode,
                    ts,
                    Duration::from_millis(2),
                    Duration::from_millis(3),
                );
            }
            if let Some((held, _)) = mgr.get_encoder_params_at(now, &cfg) {
                assert!(
                    held.bitrate_bps >= 215e6,
                    "static desktop collapsed bitrate to {}",
                    held.bitrate_bps
                );
            }
        }
    }

    #[test]
    fn decoder_latency_limiter_steps_down_in_bps_and_recovers_when_cool() {
        let mut now = Instant::now();
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 32, 90.0).with_decoder_limit(Some(220_000_000));
        mgr.get_encoder_params_at(now, &cfg).unwrap();

        // Send 200 KB frames at 90 Hz (~144 Mbps), then hit 40 ms decode latency (> 30 ms limit).
        let mut ts = Duration::from_millis(10);
        for _ in 0..6 {
            now += Duration::from_millis(11);
            ts += Duration::from_millis(11);
            mgr.report_frame_encoded(ts, Duration::from_millis(2), 200_000);
            mgr.report_frame_latencies_at(
                now,
                &cfg.mode,
                ts,
                Duration::from_millis(2),
                Duration::from_millis(40),
            );
        }
        let (throttled, directives) = mgr.get_encoder_params_at(now, &cfg).unwrap();
        // Must step down in bits/sec (~80..130 Mbps), NEVER bytes/frame (~200 kbps)!
        assert!(
            throttled.bitrate_bps >= 50e6 && throttled.bitrate_bps <= 140e6,
            "expected bps backoff around 80..140 Mbps, got {}",
            throttled.bitrate_bps
        );
        assert!(directives.decoder_latency_limiter_bps.is_some());

        // Once decode latency drops back to 5 ms (< 18 ms), the ceiling gradually recovers.
        let mut recovered = throttled.bitrate_bps;
        for _ in 0..8 {
            for _ in 0..22 {
                now += Duration::from_millis(11);
                ts += Duration::from_millis(11);
                mgr.report_frame_encoded(ts, Duration::from_millis(2), 180_000);
                mgr.report_frame_latencies_at(
                    now,
                    &cfg.mode,
                    ts,
                    Duration::from_millis(2),
                    Duration::from_millis(5),
                );
            }
            now += Duration::from_millis(20);
            if let Some((next, _)) = mgr.get_encoder_params_at(now, &cfg) {
                recovered = next.bitrate_bps;
            }
        }
        assert!(
            recovered > throttled.bitrate_bps * 1.15,
            "expected recovery above {}, got {}",
            throttled.bitrate_bps,
            recovered
        );
    }

    #[test]
    fn network_congestion_cuts_bitrate_even_when_frames_are_small_and_out_of_order() {
        let mut now = Instant::now();
        let cfg = adaptive_config(Switch::Enabled(200));
        let mut mgr = BitrateManager::new_at(now, 32, 90.0);
        let (init, _) = mgr.get_encoder_params_at(now, &cfg).unwrap();
        assert!((init.bitrate_bps - 100e6).abs() < 1e3);

        // Encode two frames and report latencies out of order (T2 before T1) with 30 ms Wi-Fi stall.
        let t1 = Duration::from_millis(10);
        let t2 = Duration::from_millis(21);
        mgr.report_frame_encoded(t1, Duration::from_millis(2), 15_000);
        mgr.report_frame_encoded(t2, Duration::from_millis(2), 15_000);
        now += Duration::from_millis(30);
        mgr.report_frame_latencies_at(
            now,
            &cfg.mode,
            t2,
            Duration::from_millis(30),
            Duration::from_millis(4),
        );
        // T1 must still be in packet_bytes_history even though T2 arrived first.
        mgr.report_frame_latencies_at(
            now,
            &cfg.mode,
            t1,
            Duration::from_millis(30),
            Duration::from_millis(4),
        );
        now += UPDATE_INTERVAL;
        let (backed_off, _) = mgr.get_encoder_params_at(now, &cfg).unwrap();
        assert!(
            backed_off.bitrate_bps < 50e6,
            "expected congestion backoff < 50 Mbps, got {}",
            backed_off.bitrate_bps
        );
    }
}
