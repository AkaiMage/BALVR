use balvr_common::{SlidingWindowAverage, info};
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
/// Minimum wait between decoder-saturation backoffs so a burst of IDR requests does not collapse
/// bitrate multiple times before the reduced target reaches the client.
const DECODER_SATURATION_COOLDOWN: Duration = Duration::from_secs(2);
/// Hold upward decoder-cap recovery after a saturation IDR so the decoder drains cleanly.
const DECODER_SATURATION_RECOVERY_HOLD: Duration = Duration::from_secs(5);
/// Backoff applied to `dynamic_decoder_max_bps` when the client saturates its hardware decoder.
const DECODER_SATURATION_BACKOFF: f32 = 0.85;
/// Minimum recent average decode latency before an IDR request is attributed to decoder
/// saturation rather than cold start or pure network packet loss.
const DECODER_SATURATION_MIN_LATENCY: Duration = Duration::from_millis(10);
/// Minimum ratio of actual sent bitrate to `dynamic_decoder_max_bps` required before probing the
/// decoder cap upward, so low-FPS or static stretches do not falsely raise it back into saturation.
const DECODER_RECOVERY_MIN_UTILIZATION: f32 = 0.75;
const IDLE_UTILIZATION_RATIO: f32 = 0.65;
/// The latency of the link without the stream's own queue is a low percentile of the samples
/// over this window. A latency the bitrate cannot lower, such as a Wi-Fi route or another sender
/// on the link, joins the floor once it has lasted most of the window, so only time above the
/// floor counts as the stream's queue. The window outlasts the queue a backoff drains.
const LATENCY_FLOOR_WINDOW: Duration = Duration::from_secs(5);
const LATENCY_FLOOR_PERCENTILE: usize = 10;
const MAX_LATENCY_SAMPLES: usize = 1024;
/// Shortest time a frame is credited with on the wire, so a frame at the floor latency does not
/// read as an endless link.
const MIN_TRANSMISSION: Duration = Duration::from_millis(1);
/// On congestion everything sent drops to this fraction of what the link carried.
const CONGESTION_BACKOFF: f32 = 0.85;
/// After a backoff the next one waits while the queue drains: at least this long, and after it
/// as long as the queue is below what it was at the backoff. A queue growing past
/// `CONGESTION_GROWTH` times that backs off again at once.
const CONGESTION_HOLD: Duration = Duration::from_secs(1);
const CONGESTION_GROWTH: f32 = 1.5;
/// From this fraction of what the link carried when it last congested, the climb slows to
/// `SLOW_STEP_UP_FACTOR` per update.
const SLOW_CLIMB_FROM: f32 = 0.8;
const SLOW_STEP_UP_FACTOR: f32 = 1.04;
/// Least share of the link a foveal inset that follows Adaptive bitrate keeps while the picture
/// is below its own ceiling.
const INSET_MIN_SHARE: f32 = 0.25;
/// Inset pictures go out before their frame's H.264 pictures. This many wait to join their frame.
const PENDING_INSETS: usize = 8;
/// Adaptive bitrate logs what held the picture down this often.
const REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// What Adaptive bitrate did since the last log line.
struct ActiveAdaptiveReport {
    since: Instant,
    updates: u32,
    picture_lowest_bps: f32,
    picture_sum_bps: f32,
    inset_sum_bps: f32,
    link_sum_bps: f32,
    queueing_sum: Duration,
    backoffs: u32,
    holds: u32,
    decoder_caps: u32,
    encoder_caps: u32,
    encoder_saturation_sum: f32,
    frame_sum: Duration,
}

impl ActiveAdaptiveReport {
    fn new(since: Instant) -> Self {
        Self {
            since,
            updates: 0,
            picture_lowest_bps: f32::INFINITY,
            picture_sum_bps: 0.0,
            inset_sum_bps: 0.0,
            link_sum_bps: 0.0,
            queueing_sum: Duration::ZERO,
            backoffs: 0,
            holds: 0,
            decoder_caps: 0,
            encoder_caps: 0,
            encoder_saturation_sum: 0.0,
            frame_sum: Duration::ZERO,
        }
    }
}

pub struct DynamicEncoderParams {
    pub bitrate_bps: f32,
    pub framerate: f32,
    /// The foveal inset's bitrate when Adaptive bitrate sets it. None keeps the inset's setting.
    pub foveal_inset_bitrate_bps: Option<f32>,
}

/// The foveal inset sent beside the H.264 picture over the same link.
#[derive(Clone, Copy)]
pub struct FovealInsetBudget {
    /// The inset's set bitrate, which is also the most it gets when it follows Adaptive bitrate.
    pub max_bps: f32,
    /// Adaptive bitrate splits the link between the inset and the picture.
    pub follows_adaptive: bool,
}

struct LinkProbes {
    bytes: SlidingWindowAverage<f32>,
    latency: SlidingWindowAverage<Duration>,
}

enum AdaptiveLinkState {
    ColdStart,
    /// Grace window after resuming from a client display pause (e.g. double-tap passthrough)
    /// during which transient wake-up latency spikes are ignored and the pre-pause bitrate is held.
    ResumeGrace {
        until: Instant,
        probes: Option<LinkProbes>,
    },
    Probing {
        probes: LinkProbes,
        /// Everything sent when the link last congested.
        congested_total_bps: Option<f32>,
    },
    CongestionHold {
        probes: LinkProbes,
        backoff_at: Instant,
        backoff_queueing: Duration,
        congested_total_bps: f32,
    },
}

impl AdaptiveLinkState {
    fn take_probes(&mut self) -> Option<LinkProbes> {
        match std::mem::replace(self, Self::ColdStart) {
            Self::ColdStart => None,
            Self::ResumeGrace { probes, .. } => probes,
            Self::Probing { probes, .. } | Self::CongestionHold { probes, .. } => Some(probes),
        }
    }

    fn is_in_resume_grace(&mut self, now: Instant) -> bool {
        if let Self::ResumeGrace { until, .. } = *self {
            if now < until {
                return true;
            }
            let probes = self.take_probes();
            *self = match probes {
                Some(probes) => Self::Probing {
                    probes,
                    congested_total_bps: None,
                },
                None => Self::ColdStart,
            };
        }
        false
    }

    fn has_probes(&self) -> bool {
        matches!(self, Self::Probing { .. } | Self::CongestionHold { .. })
    }
}

#[derive(Clone, Copy)]
enum DecoderLimiterState {
    Uncapped {
        overstep_count: usize,
    },
    Capped {
        max_bps: f32,
        overstep_count: usize,
        last_saturation: Option<Instant>,
    },
}

impl DecoderLimiterState {
    fn max_bps(self) -> f32 {
        match self {
            Self::Uncapped { .. } => f32::MAX,
            Self::Capped { max_bps, .. } => max_bps,
        }
    }

    fn capped_bps(self) -> Option<f32> {
        match self {
            Self::Uncapped { .. } => None,
            Self::Capped { max_bps, .. } => Some(max_bps),
        }
    }

    fn overstep_count_mut(&mut self) -> &mut usize {
        match self {
            Self::Uncapped { overstep_count } | Self::Capped { overstep_count, .. } => {
                overstep_count
            }
        }
    }

    fn last_saturation(self) -> Option<Instant> {
        match self {
            Self::Uncapped { .. } => None,
            Self::Capped {
                last_saturation, ..
            } => last_saturation,
        }
    }
}

pub struct BitrateManager {
    max_history_size: usize,
    nominal_frame_interval: Duration,
    frame_interval_average: SlidingWindowAverage<Duration>,
    /// Time between presented frames, measured whether or not the encoder follows the frame rate.
    present_interval_average: SlidingWindowAverage<Duration>,
    /// Bytes each frame put on the wire: its H.264 pictures and its foveal inset.
    packet_bytes_history: VecDeque<(Duration, usize)>,
    // Capacity probes exclude tiny idle skip-frames on an unloaded link, so static desktop
    // windows do not poison the bandwidth estimate or collapse bitrate before a scroll.
    link_state: AdaptiveLinkState,
    network_latency_average: SlidingWindowAverage<Duration>,
    latency_samples: VecDeque<(Instant, Duration)>,
    latency_scratch: Vec<Duration>,
    latency_floor: Option<Duration>,
    encoder_latency_average: SlidingWindowAverage<Duration>,
    decoder_latency_average: SlidingWindowAverage<Duration>,
    decoder_limiter: DecoderLimiterState,
    last_frame_instant: Instant,
    last_update_instant: Instant,
    /// H.264 bytes only: the decoder limiter and the idle check are about the picture.
    sent_bytes_since_update: usize,
    decoder_max_bitrate_bps: Option<f32>,
    last_requested_bps: Option<f32>,
    foveal_inset: Option<FovealInsetBudget>,
    pending_inset_bytes: VecDeque<(Duration, usize)>,
    inset_bytes_since_update: usize,
    inset_bps_average: Option<f32>,
    /// The inset's last target when it follows Adaptive bitrate, else what it was measured at.
    last_inset_bps: Option<f32>,
    previous_config: Option<BitrateConfig>,
    update_needed: bool,
    report: Option<ActiveAdaptiveReport>,
}

impl BitrateManager {
    pub fn new(max_history_size: usize, initial_framerate: f32) -> Self {
        let now = Instant::now();
        Self::new_at(now, max_history_size, initial_framerate)
    }

    fn new_at(now: Instant, max_history_size: usize, initial_framerate: f32) -> Self {
        let history = max_history_size.max(8);
        let fast_window = history.clamp(8, 32);
        Self {
            max_history_size: history,
            nominal_frame_interval: Duration::from_secs_f32(1.0 / initial_framerate.max(1.0)),
            frame_interval_average: SlidingWindowAverage::new(
                Duration::from_secs_f32(1.0 / initial_framerate.max(1.0)),
                history,
            ),
            present_interval_average: SlidingWindowAverage::new(
                Duration::from_secs_f32(1.0 / initial_framerate.max(1.0)),
                fast_window,
            ),
            packet_bytes_history: VecDeque::new(),
            link_state: AdaptiveLinkState::ColdStart,
            network_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                fast_window,
            ),
            latency_samples: VecDeque::new(),
            latency_scratch: Vec::new(),
            latency_floor: None,
            encoder_latency_average: SlidingWindowAverage::new(Duration::from_millis(5), history),
            decoder_latency_average: SlidingWindowAverage::new(
                Duration::from_millis(5),
                fast_window,
            ),
            decoder_limiter: DecoderLimiterState::Uncapped { overstep_count: 0 },
            last_frame_instant: now,
            last_update_instant: now,
            sent_bytes_since_update: 0,
            decoder_max_bitrate_bps: None,
            last_requested_bps: None,
            foveal_inset: None,
            pending_inset_bytes: VecDeque::new(),
            inset_bytes_since_update: 0,
            inset_bps_average: None,
            last_inset_bps: None,
            previous_config: None,
            update_needed: true,
            report: None,
        }
    }

    fn report_mut(&mut self, now: Instant) -> &mut ActiveAdaptiveReport {
        self.report
            .get_or_insert_with(|| ActiveAdaptiveReport::new(now))
    }

    /// Adds one Adaptive update to the report and logs it every `REPORT_INTERVAL`.
    fn note_report(&mut self, now: Instant, picture_bps: f32, inset_bps: f32) {
        let report = self.report_mut(now);
        report.picture_lowest_bps = report.picture_lowest_bps.min(picture_bps);
        report.updates += 1;
        report.picture_sum_bps += picture_bps;
        report.inset_sum_bps += inset_bps;

        let elapsed = now.saturating_duration_since(report.since);
        if elapsed < REPORT_INTERVAL {
            return;
        }
        let report = self.report.take().unwrap();
        let updates = report.updates as f32;
        info!(
            "Adaptive bitrate over {:.0} s: picture {:.0} Mbps average ({:.0} lowest), foveal \
             inset {:.0} Mbps, link estimate {:.0} Mbps; latency floor {:.1} ms, queueing \
             {:.1} ms average; {} congestion backoffs, {} updates held; decoder latency capped \
             {} updates; encoder latency capped {} updates (encode takes {:.2} of a {:.1} ms \
             frame)",
            elapsed.as_secs_f32(),
            report.picture_sum_bps / updates / 1e6,
            report.picture_lowest_bps / 1e6,
            report.inset_sum_bps / updates / 1e6,
            report.link_sum_bps / updates / 1e6,
            self.latency_floor.unwrap_or_default().as_secs_f32() * 1e3,
            report.queueing_sum.as_secs_f32() * 1e3 / updates,
            report.backoffs,
            report.holds,
            report.decoder_caps,
            report.encoder_caps,
            report.encoder_saturation_sum / updates,
            report.frame_sum.as_secs_f32() * 1e3 / updates,
        );
    }

    /// Caps adaptive bitrate at the client's hardware decoder rating when the user has not set a
    /// manual maximum bitrate, so fast links (USB / Wi-Fi 6E) do not overdrive the decoder.
    pub fn with_decoder_limit(mut self, max_bitrate_bps: Option<u64>) -> Self {
        self.decoder_max_bitrate_bps = max_bitrate_bps.map(|bps| bps as f32);
        self
    }

    /// The stream carries a foveal inset beside the picture.
    pub fn with_foveal_inset(mut self, inset: Option<FovealInsetBudget>) -> Self {
        self.foveal_inset = inset;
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
        self.report_frame_present_at(Instant::now(), config);
    }

    fn report_frame_present_at(
        &mut self,
        now: Instant,
        config: &Switch<BitrateAdaptiveFramerateConfig>,
    ) {
        let interval = now.saturating_duration_since(self.last_frame_instant);
        self.last_frame_instant = now;
        self.present_interval_average
            .submit_sample(interval.min(Duration::from_secs(1)));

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
        let inset_bytes = self
            .pending_inset_bytes
            .iter()
            .position(|&(inset_timestamp, _)| inset_timestamp == timestamp)
            .and_then(|index| self.pending_inset_bytes.remove(index))
            .map_or(0, |(_, bytes)| bytes);
        self.packet_bytes_history
            .push_back((timestamp, size_bytes + inset_bytes));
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

    /// A foveal inset picture went out. It shares the link with the picture, so its bytes count
    /// toward its frame's size, which is what that frame's network latency carried.
    pub fn report_foveal_inset_sent(&mut self, timestamp: Duration, size_bytes: usize) {
        self.inset_bytes_since_update = self.inset_bytes_since_update.saturating_add(size_bytes);
        for (history_timestamp, bytes) in self.packet_bytes_history.iter_mut().rev() {
            if *history_timestamp == timestamp {
                *bytes += size_bytes;
                return;
            }
            if *history_timestamp < timestamp {
                break;
            }
        }
        self.pending_inset_bytes.push_back((timestamp, size_bytes));
        while self.pending_inset_bytes.len() > PENDING_INSETS {
            self.pending_inset_bytes.pop_front();
        }
    }

    fn prune_latency_samples(&mut self, now: Instant) {
        while let Some(&(at, _)) = self.latency_samples.front() {
            if self.latency_samples.len() > MAX_LATENCY_SAMPLES
                || now.saturating_duration_since(at) > LATENCY_FLOOR_WINDOW
            {
                self.latency_samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn note_latency(&mut self, now: Instant, latency: Duration) {
        self.latency_samples.push_back((now, latency));
        self.prune_latency_samples(now);
        self.latency_floor = Some(
            self.latency_floor
                .map_or(latency, |floor| floor.min(latency)),
        );
    }

    /// Moves the floor to the window's low percentile, which lets it rise to a lasting latency.
    fn refresh_latency_floor(&mut self, now: Instant) {
        self.prune_latency_samples(now);
        if self.latency_samples.is_empty() {
            return;
        }
        self.latency_scratch.clear();
        self.latency_scratch
            .extend(self.latency_samples.iter().map(|&(_, latency)| latency));
        let index = self.latency_scratch.len() * LATENCY_FLOOR_PERCENTILE / 100;
        let (_, floor, _) = self.latency_scratch.select_nth_unstable(index);
        self.latency_floor = Some(*floor);
    }

    /// How much of `latency` is the stream's own queue rather than the link's floor.
    fn queueing_delay(&self, latency: Duration) -> Duration {
        latency.saturating_sub(self.latency_floor.unwrap_or(latency))
    }

    fn is_network_congested(&self, config: &BitrateMode, latency: Duration) -> bool {
        if let BitrateMode::Adaptive {
            max_network_latency_ms: Switch::Enabled(max_ms),
            ..
        } = config
        {
            return latency > Duration::from_millis(*max_ms);
        }
        self.queueing_delay(latency) > self.nominal_frame_interval.max(Duration::from_millis(12))
    }

    /// What the picture is sending, for the decoder limiter. The inset has its own decoder.
    fn estimated_active_bps(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.last_update_instant);
        let sent_bps = if elapsed >= Duration::from_millis(50) && self.sent_bytes_since_update > 0 {
            self.sent_bytes_since_update as f32 * 8.0 / elapsed.as_secs_f32()
        } else {
            0.0
        };
        if let Some(last_bps) = self.last_requested_bps.filter(|&b| b > 0.0) {
            if sent_bps > 0.0 {
                sent_bps.clamp(last_bps * 0.5, last_bps * 1.25)
            } else {
                last_bps
            }
        } else if sent_bps > 0.0 {
            sent_bps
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
        if network_latency.is_zero() || self.link_state.is_in_resume_grace(now) {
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
        self.note_latency(now, network_latency);

        let nominal_s = self.nominal_frame_interval.as_secs_f32().max(1e-4);
        let frame_rate_bps = size_bytes as f32 * 8.0 / nominal_s;
        let inst_throughput_bps = size_bytes as f32 * 8.0 / network_latency.as_secs_f32().max(1e-5);
        let congested = self.is_network_congested(config, network_latency);
        let last_total_bps =
            self.last_requested_bps.unwrap_or(0.0) + self.last_inset_bps.unwrap_or(0.0);

        let accept_probe = !self.link_state.has_probes()
            || congested
            || self.last_requested_bps.is_none_or(|b| b <= 0.0)
            || frame_rate_bps >= last_total_bps * IDLE_UTILIZATION_RATIO
            || inst_throughput_bps >= last_total_bps;
        if accept_probe {
            match &mut self.link_state {
                AdaptiveLinkState::ColdStart => {
                    let window = self.max_history_size.clamp(8, 48);
                    self.link_state = AdaptiveLinkState::Probing {
                        probes: LinkProbes {
                            bytes: SlidingWindowAverage::new(size_bytes as f32, window),
                            latency: SlidingWindowAverage::new(network_latency, window),
                        },
                        congested_total_bps: None,
                    };
                }
                AdaptiveLinkState::Probing { probes, .. }
                | AdaptiveLinkState::CongestionHold { probes, .. } => {
                    probes.bytes.submit_sample(size_bytes as f32);
                    probes.latency.submit_sample(network_latency);
                }
                AdaptiveLinkState::ResumeGrace { .. } => unreachable!(),
            }
        }

        if let BitrateMode::Adaptive {
            decoder_latency_limiter: Switch::Enabled(limiter),
            ..
        } = config
        {
            let max_decoder = Duration::from_millis(limiter.max_decoder_latency_ms);
            if decoder_latency > max_decoder {
                let max_decoder_s = max_decoder.as_secs_f32().max(1e-4);
                let ratio = decoder_latency.as_secs_f32() / max_decoder_s;
                let weight = if ratio >= 1.5 {
                    5
                } else if ratio >= 1.25 {
                    2
                } else {
                    1
                };
                *self.decoder_limiter.overstep_count_mut() += weight;

                if *self.decoder_limiter.overstep_count_mut()
                    >= limiter.latency_overstep_frames.max(1)
                {
                    let active_bps = self.estimated_active_bps(now);
                    let base_bps = f32::min(self.decoder_limiter.max_bps(), active_bps);
                    let severity =
                        (max_decoder_s / decoder_latency.as_secs_f32().max(1e-4)).clamp(0.70, 0.99);
                    let factor =
                        f32::min(limiter.latency_overstep_multiplier, severity).clamp(0.70, 0.99);
                    let new_max = (base_bps * factor).max(MIN_ADAPTIVE_BITRATE_BPS);
                    let last_saturation = self.decoder_limiter.last_saturation();
                    self.decoder_limiter = DecoderLimiterState::Capped {
                        max_bps: new_max,
                        overstep_count: 0,
                        last_saturation,
                    };
                    self.update_needed = true;
                }
            } else {
                let count = self.decoder_limiter.overstep_count_mut();
                *count = count.saturating_sub(1);
            }
        }
    }

    /// Resets transient congestion and throughput accumulators after a temporary client display
    /// pause (e.g. double-tap system passthrough) and holds the current bitrate steady for a brief
    /// grace period while the client decoder and transport drain back to steady state.
    pub fn on_video_resume(&mut self) {
        let now = Instant::now();
        let fast_window = self.max_history_size.clamp(8, 32);
        let baseline_net = self.latency_floor.unwrap_or(Duration::from_millis(5));
        self.network_latency_average = SlidingWindowAverage::new(baseline_net, fast_window);
        self.decoder_latency_average =
            SlidingWindowAverage::new(Duration::from_millis(5), fast_window);
        self.last_update_instant = now;
        self.last_frame_instant = now;
        self.sent_bytes_since_update = 0;
        self.inset_bytes_since_update = 0;
        self.packet_bytes_history.clear();
        self.pending_inset_bytes.clear();
        let probes = self.link_state.take_probes();
        self.link_state = AdaptiveLinkState::ResumeGrace {
            until: now + Duration::from_secs(2),
            probes,
        };
        *self.decoder_limiter.overstep_count_mut() = 0;
        self.update_needed = false;
    }

    /// Called when the client requests an IDR frame. On an uncongested link where the hardware
    /// decoder is already under heavy load, treat the IDR request as decoder input-queue
    /// saturation and back off `dynamic_decoder_max_bps` immediately instead of waiting for
    /// decoder-latency averages to cross the threshold.
    pub fn report_decoder_saturation(&mut self, config: &BitrateMode) {
        self.report_decoder_saturation_at(Instant::now(), config);
    }

    fn report_decoder_saturation_at(&mut self, now: Instant, config: &BitrateMode) {
        if self.link_state.is_in_resume_grace(now) {
            return;
        }
        let BitrateMode::Adaptive {
            decoder_latency_limiter: Switch::Enabled(_),
            ..
        } = config
        else {
            return;
        };

        if self
            .decoder_limiter
            .last_saturation()
            .is_some_and(|at| now.saturating_duration_since(at) < DECODER_SATURATION_COOLDOWN)
        {
            return;
        }

        if self.is_network_congested(config, self.network_latency_average.get_average())
            || self.decoder_latency_average.get_average() < DECODER_SATURATION_MIN_LATENCY
        {
            return;
        }

        let active_bps = self.estimated_active_bps(now);
        let base_bps = f32::min(self.decoder_limiter.max_bps(), active_bps);
        let new_max = (base_bps * DECODER_SATURATION_BACKOFF).max(MIN_ADAPTIVE_BITRATE_BPS);
        self.decoder_limiter = DecoderLimiterState::Capped {
            max_bps: new_max,
            overstep_count: 0,
            last_saturation: Some(now),
        };
        self.update_needed = true;
        info!(
            "Decoder saturation IDR: capping adaptive bitrate at {:.0} Mbps (decode avg {:.1} ms)",
            new_max / 1e6,
            self.decoder_latency_average.get_average().as_secs_f32() * 1e3,
        );
    }

    /// Splits `total_bps` of link between the picture and an inset that follows Adaptive bitrate.
    /// The inset gets what is left once the picture reaches `picture_ceiling_bps`, at least
    /// `INSET_MIN_SHARE` of the link and at most its set bitrate.
    fn inset_share(total_bps: f32, picture_ceiling_bps: f32, inset: FovealInsetBudget) -> f32 {
        let least = (total_bps * INSET_MIN_SHARE)
            .max(MIN_ADAPTIVE_BITRATE_BPS)
            .min(inset.max_bps);
        (total_bps - picture_ceiling_bps).clamp(least, inset.max_bps)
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
        if self.link_state.is_in_resume_grace(now) {
            self.last_update_instant = now;
            self.sent_bytes_since_update = 0;
            self.inset_bytes_since_update = 0;
            return None;
        }
        if self.previous_config.as_ref() != Some(config) {
            self.previous_config = Some(config.clone());
        } else if !self.update_needed
            && (now < self.last_update_instant + UPDATE_INTERVAL
                || matches!(config.mode, BitrateMode::ConstantMbps(_)))
        {
            return None;
        }

        let elapsed = now.saturating_duration_since(self.last_update_instant);
        let (actual_sent_bps, inset_sent_bps) = if elapsed >= Duration::from_millis(20) {
            let elapsed_s = elapsed.as_secs_f32();
            (
                self.sent_bytes_since_update as f32 * 8.0 / elapsed_s,
                self.inset_bytes_since_update as f32 * 8.0 / elapsed_s,
            )
        } else {
            (0.0, 0.0)
        };
        if self.foveal_inset.is_some() && elapsed >= Duration::from_millis(20) {
            self.inset_bps_average =
                Some(self.inset_bps_average.map_or(inset_sent_bps, |average| {
                    0.5 * average + 0.5 * inset_sent_bps
                }));
        }
        self.last_update_instant = now;
        self.sent_bytes_since_update = 0;
        self.inset_bytes_since_update = 0;
        self.update_needed = false;

        let frame_interval = if config.adapt_to_framerate.enabled() {
            self.frame_interval_average.get_average()
        } else {
            self.nominal_frame_interval
        };

        let mut bitrate_directives = BitrateDirectives::default();
        // What a fixed inset is sending: its measurement once there is one, else its setting.
        let fixed_inset_bps = self
            .foveal_inset
            .map_or(0.0, |inset| self.inset_bps_average.unwrap_or(inset.max_bps));
        let mut inset_target_bps = None;

        let bitrate_bps = match &config.mode {
            BitrateMode::ConstantMbps(bitrate_mbps) => {
                let bps = *bitrate_mbps as f32 * 1e6;
                self.last_requested_bps = Some(bps);
                self.last_inset_bps = (fixed_inset_bps > 0.0).then_some(fixed_inset_bps);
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
                let prev_bps = self
                    .last_requested_bps
                    .filter(|&b| b > 0.0)
                    .unwrap_or(initial_bps);
                let following_inset = self.foveal_inset.filter(|inset| inset.follows_adaptive);
                let prev_inset_bps = following_inset.map(|inset| {
                    self.last_inset_bps
                        .filter(|&b| b > 0.0)
                        .unwrap_or_else(|| inset.max_bps.min(prev_bps * 0.5))
                });
                let picture_ceiling_bps = ceiling_bps.min(self.decoder_limiter.max_bps());
                // The link's total split into (picture, following inset target).
                let split = |total_bps: f32| match following_inset {
                    Some(inset) => {
                        let inset_bps = Self::inset_share(total_bps, picture_ceiling_bps, inset);
                        (total_bps - inset_bps, Some(inset_bps))
                    }
                    None => (total_bps - fixed_inset_bps, None),
                };
                self.refresh_latency_floor(now);

                // What the link carries for the picture, for limiters that scale it.
                let mut link_picture_bps = None;
                let has_probe_samples = self.link_state.has_probes();
                let mut throughput_bps = match &self.link_state {
                    AdaptiveLinkState::ColdStart | AdaptiveLinkState::ResumeGrace { .. } => {
                        inset_target_bps = prev_inset_bps;
                        prev_bps
                    }
                    AdaptiveLinkState::Probing { probes, .. }
                    | AdaptiveLinkState::CongestionHold { probes, .. } => {
                        let floor = self.latency_floor.unwrap_or_default();
                        let transmission = probes
                            .latency
                            .get_average()
                            .saturating_sub(floor)
                            .max(MIN_TRANSMISSION);
                        let link_bps = probes.bytes.get_average() * 8.0 * saturation_multiplier
                            / transmission.as_secs_f32();
                        bitrate_directives.scaled_calculated_throughput_bps = Some(link_bps);
                        link_picture_bps = Some(split(link_bps).0.max(MIN_ADAPTIVE_BITRATE_BPS));

                        let net_avg = self.network_latency_average.get_average();
                        let queueing = self.queueing_delay(net_avg);
                        let congested = self.is_network_congested(&config.mode, net_avg);
                        {
                            let report = self.report_mut(now);
                            report.queueing_sum += queueing;
                            report.link_sum_bps += link_bps;
                        }

                        if congested && !max_network_latency_ms.enabled() {
                            let held = matches!(
                                self.link_state,
                                AdaptiveLinkState::CongestionHold {
                                    backoff_at,
                                    backoff_queueing,
                                    ..
                                } if (now.saturating_duration_since(backoff_at) < CONGESTION_HOLD
                                    || queueing < backoff_queueing)
                                    && queueing.as_secs_f32()
                                        <= backoff_queueing.as_secs_f32() * CONGESTION_GROWTH
                            );
                            if held {
                                // The last backoff is still draining the queue.
                                self.report_mut(now).holds += 1;
                                inset_target_bps = prev_inset_bps;
                                prev_bps
                            } else {
                                // Back off from what the link carried, not from the last request, and
                                // only once per hold: a latency the bitrate cannot lower is not cut
                                // again every update, and joins the floor instead.
                                self.report_mut(now).backoffs += 1;
                                let carried_bps = actual_sent_bps + inset_sent_bps;
                                let carried_bps = if carried_bps > 0.0 {
                                    carried_bps
                                } else {
                                    prev_bps + prev_inset_bps.unwrap_or(fixed_inset_bps)
                                };
                                let total_bps = carried_bps * CONGESTION_BACKOFF;
                                let probes = self.link_state.take_probes().unwrap();
                                self.link_state = AdaptiveLinkState::CongestionHold {
                                    probes,
                                    backoff_at: now,
                                    backoff_queueing: queueing,
                                    congested_total_bps: carried_bps,
                                };
                                bitrate_directives.network_latency_limiter_bps = Some(total_bps);
                                let (picture_bps, inset_bps) = split(total_bps);
                                inset_target_bps = inset_bps;
                                picture_bps
                            }
                        } else {
                            if !congested
                                && let AdaptiveLinkState::CongestionHold {
                                    congested_total_bps,
                                    ..
                                } = self.link_state
                            {
                                let probes = self.link_state.take_probes().unwrap();
                                self.link_state = AdaptiveLinkState::Probing {
                                    probes,
                                    congested_total_bps: Some(congested_total_bps),
                                };
                            }
                            let congested_level = match self.link_state {
                                AdaptiveLinkState::Probing {
                                    congested_total_bps,
                                    ..
                                } => congested_total_bps,
                                AdaptiveLinkState::CongestionHold {
                                    congested_total_bps,
                                    ..
                                } => Some(congested_total_bps),
                                _ => None,
                            };
                            // Without congestion nothing comes down: the estimate only leads the
                            // climb. A still picture's small frames or latency samples left from a
                            // drained queue would otherwise pull it under what the link carries.
                            let prev_total_bps =
                                prev_bps + prev_inset_bps.unwrap_or(fixed_inset_bps);
                            let total_bps = if congested {
                                link_bps
                            } else {
                                link_bps.max(prev_total_bps)
                            };
                            // Near where the link last congested the climb probes gently, so it does
                            // not overshoot into a queue of its own; far below it climbs quickly.
                            let (step_factor, step_add_bps) = if congested_level
                                .is_some_and(|level| prev_total_bps >= level * SLOW_CLIMB_FROM)
                            {
                                (SLOW_STEP_UP_FACTOR, 0.0)
                            } else {
                                (MAX_STEP_UP_FACTOR, MAX_STEP_UP_ADD_BPS)
                            };
                            let (picture_bps, inset_bps) = split(total_bps);
                            inset_target_bps = inset_bps.map(|inset_bps| {
                                let prev = prev_inset_bps.unwrap_or(inset_bps);
                                inset_bps.min(prev * step_factor + step_add_bps)
                            });
                            picture_bps.min(prev_bps * step_factor + step_add_bps)
                        }
                    }
                };

                if let Switch::Enabled(limiter) = decoder_latency_limiter {
                    let max_decoder_s = limiter.max_decoder_latency_ms as f32 / 1000.0;
                    if let DecoderLimiterState::Capped {
                        ref mut max_bps,
                        overstep_count,
                        last_saturation,
                    } = self.decoder_limiter
                    {
                        let recovery_held = last_saturation.is_some_and(|at| {
                            now.saturating_duration_since(at) < DECODER_SATURATION_RECOVERY_HOLD
                        });
                        if *max_bps < ceiling_bps
                            && !recovery_held
                            && overstep_count == 0
                            && self.decoder_latency_average.get_average().as_secs_f32()
                                < max_decoder_s * 0.6
                            && prev_bps >= *max_bps * 0.9
                            && actual_sent_bps >= *max_bps * DECODER_RECOVERY_MIN_UTILIZATION
                        {
                            *max_bps = (*max_bps * DECODER_RECOVERY_FACTOR).min(ceiling_bps);
                        }
                    }
                    if let Some(capped_bps) = self.decoder_limiter.capped_bps() {
                        if capped_bps < throughput_bps.min(ceiling_bps) {
                            self.report_mut(now).decoder_caps += 1;
                        }
                        throughput_bps = f32::min(throughput_bps, capped_bps);
                        bitrate_directives.decoder_latency_limiter_bps = Some(capped_bps);
                    }
                }

                if has_probe_samples && let Switch::Enabled(max_ms) = max_network_latency_ms {
                    let net_s = self
                        .network_latency_average
                        .get_average()
                        .as_secs_f32()
                        .max(1e-4);
                    let max_s = *max_ms as f32 / 1000.0;
                    let max_bps = prev_bps * (max_s / net_s);
                    bitrate_directives.network_latency_limiter_bps = Some(max_bps);
                    if net_s > max_s {
                        throughput_bps = f32::min(throughput_bps, max_bps);
                    }
                }

                if let Switch::Enabled(limiter) = encoder_latency_limiter {
                    // The encoder keeps up while it finishes a frame before the next arrives, so
                    // its latency is weighed against the frames the game actually presents. The
                    // cap scales what the link carries, not this update's target: a latency fewer
                    // bits cannot shorten, like a GPU busy with the game, caps once instead of
                    // cutting again every update.
                    let frame_s = self
                        .nominal_frame_interval
                        .max(self.present_interval_average.get_average())
                        .as_secs_f32()
                        .max(1e-4);
                    let saturation =
                        self.encoder_latency_average.get_average().as_secs_f32() / frame_s;
                    {
                        let report = self.report_mut(now);
                        report.encoder_saturation_sum += saturation;
                        report.frame_sum += Duration::from_secs_f32(frame_s);
                    }
                    if saturation > 0.0 {
                        let max_bps = link_picture_bps.unwrap_or(throughput_bps)
                            * limiter.max_saturation_multiplier
                            / saturation;
                        bitrate_directives.encoder_latency_limiter_bps = Some(max_bps);
                        if saturation > limiter.max_saturation_multiplier
                            && max_bps < throughput_bps
                        {
                            self.report_mut(now).encoder_caps += 1;
                            throughput_bps = max_bps;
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
                    throughput_bps =
                        f32::max(throughput_bps, MIN_ADAPTIVE_BITRATE_BPS.min(ceiling_bps));
                }

                let inset_bps = inset_target_bps.unwrap_or(fixed_inset_bps);
                self.last_requested_bps = Some(throughput_bps);
                self.last_inset_bps = (inset_bps > 0.0).then_some(inset_bps);
                self.note_report(now, throughput_bps, inset_bps);
                throughput_bps
            }
        };

        bitrate_directives.requested_bitrate_bps = bitrate_bps;
        if self.foveal_inset.is_some() {
            bitrate_directives.foveal_inset_bps = Some(self.last_inset_bps.unwrap_or(0.0));
        }

        Some((
            DynamicEncoderParams {
                bitrate_bps,
                framerate: 1.0 / f32::min(frame_interval.as_secs_f32().max(1e-4), 1.0),
                foveal_inset_bitrate_bps: inset_target_bps,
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

    /// A link that sends one frame per 90 Hz interval: each frame waits behind the backlog, then
    /// takes its size over the link rate, on top of a latency the bitrate cannot change.
    struct Link {
        bps: f32,
        base: Duration,
        backlog_s: f32,
    }

    /// Runs `seconds` of 90 Hz frames through `mgr`, sending what it last asked for. A fixed
    /// inset sends `fixed_inset_bps`; a following one sends its target. Returns each update's
    /// (picture, inset) bitrates.
    fn simulate(
        mgr: &mut BitrateManager,
        cfg: &BitrateConfig,
        now: &mut Instant,
        ts: &mut Duration,
        link: &mut Link,
        seconds: f32,
        fixed_inset_bps: Option<f32>,
    ) -> Vec<(f32, f32)> {
        let game = Game {
            frame_interval: Duration::from_micros(11_111),
            encoder_latency: Duration::from_millis(2),
        };
        simulate_game(mgr, cfg, now, ts, link, &game, seconds, fixed_inset_bps)
    }

    /// How often the game hands the streamer a frame, and how long encoding one takes.
    struct Game {
        frame_interval: Duration,
        encoder_latency: Duration,
    }

    #[allow(clippy::too_many_arguments)]
    fn simulate_game(
        mgr: &mut BitrateManager,
        cfg: &BitrateConfig,
        now: &mut Instant,
        ts: &mut Duration,
        link: &mut Link,
        game: &Game,
        seconds: f32,
        fixed_inset_bps: Option<f32>,
    ) -> Vec<(f32, f32)> {
        let interval = game.frame_interval;
        let mut updates = Vec::new();
        let (mut picture_bps, mut inset_bps) = (
            mgr.last_requested_bps.unwrap_or(0.0),
            mgr.last_inset_bps.unwrap_or(0.0),
        );
        for _ in 0..(seconds / interval.as_secs_f32()) as usize {
            *now += interval;
            *ts += interval;
            mgr.report_frame_present_at(*now, &cfg.adapt_to_framerate);
            if let Some((params, _)) = mgr.get_encoder_params_at(*now, cfg) {
                picture_bps = params.bitrate_bps;
                inset_bps = params
                    .foveal_inset_bitrate_bps
                    .or(fixed_inset_bps)
                    .unwrap_or(0.0);
                updates.push((picture_bps, inset_bps));
            }
            // The encoders are set for 90 frames a second, so each frame gets a ninetieth.
            let picture_bytes = (picture_bps / 8.0 / 90.0) as usize;
            let inset_bytes = (inset_bps / 8.0 / 90.0) as usize;
            if inset_bytes > 0 {
                mgr.report_foveal_inset_sent(*ts, inset_bytes);
            }
            mgr.report_frame_encoded(*ts, game.encoder_latency, picture_bytes);

            let transmission_s = (picture_bytes + inset_bytes) as f32 * 8.0 / link.bps;
            let latency = link.base + Duration::from_secs_f32(link.backlog_s + transmission_s);
            link.backlog_s = (link.backlog_s + transmission_s - interval.as_secs_f32()).max(0.0);
            mgr.report_frame_latencies_at(*now, &cfg.mode, *ts, latency, Duration::from_millis(5));
        }
        updates
    }

    #[test]
    fn a_game_that_slows_the_gpu_keeps_the_bitrate_the_link_carries() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 256, 90.0).with_decoder_limit(Some(220_000_000));
        let mut usb = Link {
            bps: 2000e6,
            base: Duration::from_millis(2),
            backlog_s: 0.0,
        };
        simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut usb, 5.0, None);
        // A heavy world: 30 frames a second, and the busy GPU takes 35 ms to encode each one.
        // Fewer bits would not encode it any sooner.
        let laggy = Game {
            frame_interval: Duration::from_micros(33_333),
            encoder_latency: Duration::from_millis(35),
        };
        let updates = simulate_game(
            &mut mgr, &cfg, &mut now, &mut ts, &mut usb, &laggy, 20.0, None,
        );
        let lowest = updates
            .iter()
            .map(|&(picture, _)| picture)
            .fold(f32::MAX, f32::min);
        assert!(
            lowest >= 150e6,
            "a busy GPU drained the bitrate to {lowest}"
        );
    }

    fn average(values: impl Iterator<Item = f32>) -> f32 {
        let (sum, count) = values.fold((0.0, 0), |(sum, count), value| (sum + value, count + 1));
        sum / count.max(1) as f32
    }

    #[test]
    fn a_lasting_wifi_latency_does_not_drain_the_bitrate() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 256, 90.0).with_decoder_limit(Some(220_000_000));
        // 20 ms the bitrate cannot lower, on a link with room for the decoder's whole rating.
        let mut link = Link {
            bps: 600e6,
            base: Duration::from_millis(20),
            backlog_s: 0.0,
        };
        let updates = simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut link, 10.0, None);
        let lowest = updates
            .iter()
            .map(|&(picture, _)| picture)
            .fold(f32::MAX, f32::min);
        let last = updates.last().unwrap().0;
        assert!(lowest >= 100e6, "the bitrate drained to {lowest}");
        assert!(last >= 200e6, "expected the decoder's 220 Mbps, got {last}");

        // The route gets 25 ms slower mid-stream and stays that way.
        link.base += Duration::from_millis(25);
        let updates = simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut link, 15.0, None);
        let lowest = updates
            .iter()
            .map(|&(picture, _)| picture)
            .fold(f32::MAX, f32::min);
        let last = updates.last().unwrap().0;
        assert!(
            lowest >= 60e6,
            "a lasting slower route drained the bitrate to {lowest}"
        );
        assert!(last >= 200e6, "expected a return to 220 Mbps, got {last}");
    }

    #[test]
    fn a_saturated_link_backs_off_from_what_it_carried_without_draining() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 256, 90.0).with_decoder_limit(Some(220_000_000));
        let mut link = Link {
            bps: 100e6,
            base: Duration::from_millis(5),
            backlog_s: 0.0,
        };
        simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut link, 5.0, None);
        let settled = simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut link, 10.0, None);
        let lowest = settled
            .iter()
            .map(|&(picture, _)| picture)
            .fold(f32::MAX, f32::min);
        let mean = average(settled.iter().map(|&(picture, _)| picture));
        assert!(lowest >= 40e6, "the bitrate drained to {lowest}");
        assert!(
            (50e6..=110e6).contains(&mean),
            "expected the bitrate to settle around the 100 Mbps link, got {mean}"
        );
        assert!(
            link.backlog_s < 0.1,
            "the queue kept growing to {} s",
            link.backlog_s
        );
    }

    #[test]
    fn a_fixed_inset_leaves_the_picture_what_it_does_not_use() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 256, 90.0)
            .with_decoder_limit(Some(220_000_000))
            .with_foveal_inset(Some(FovealInsetBudget {
                max_bps: 150e6,
                follows_adaptive: false,
            }));
        let mut link = Link {
            bps: 250e6,
            base: Duration::from_millis(8),
            backlog_s: 0.0,
        };
        simulate(
            &mut mgr,
            &cfg,
            &mut now,
            &mut ts,
            &mut link,
            5.0,
            Some(150e6),
        );
        let settled = simulate(
            &mut mgr,
            &cfg,
            &mut now,
            &mut ts,
            &mut link,
            10.0,
            Some(150e6),
        );
        let picture = average(settled.iter().map(|&(picture, _)| picture));
        assert!(
            (20e6..=130e6).contains(&picture),
            "expected the picture near the 100 Mbps the inset leaves, got {picture}"
        );
        assert!(link.backlog_s < 0.1, "the queue kept growing");
        let measured = mgr.inset_bps_average.unwrap();
        assert!(
            (measured - 150e6).abs() < 10e6,
            "the inset should be measured near 150 Mbps, got {measured}"
        );
    }

    #[test]
    fn a_following_inset_takes_the_rest_of_a_fast_link_and_a_share_of_a_slow_one() {
        let inset = Some(FovealInsetBudget {
            max_bps: 600e6,
            follows_adaptive: true,
        });
        let cfg = adaptive_config(Switch::Disabled);

        // USB: the picture reaches the decoder's rating and the inset its setting.
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let mut mgr = BitrateManager::new_at(now, 256, 90.0)
            .with_decoder_limit(Some(220_000_000))
            .with_foveal_inset(inset);
        let mut usb = Link {
            bps: 2000e6,
            base: Duration::from_millis(2),
            backlog_s: 0.0,
        };
        let updates = simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut usb, 10.0, None);
        let (picture, inset_bps) = *updates.last().unwrap();
        assert!((picture - 220e6).abs() < 1e6, "picture {picture}");
        assert!((inset_bps - 600e6).abs() < 1e6, "inset {inset_bps}");

        // Wi-Fi: both fit the link, the picture first, the inset keeping its share.
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let mut mgr = BitrateManager::new_at(now, 256, 90.0)
            .with_decoder_limit(Some(220_000_000))
            .with_foveal_inset(inset);
        let mut wifi = Link {
            bps: 300e6,
            base: Duration::from_millis(8),
            backlog_s: 0.0,
        };
        simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut wifi, 5.0, None);
        let settled = simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut wifi, 10.0, None);
        let picture = average(settled.iter().map(|&(picture, _)| picture));
        let inset_bps = average(settled.iter().map(|&(_, inset)| inset));
        assert!(picture >= 120e6, "picture {picture}");
        assert!((40e6..=150e6).contains(&inset_bps), "inset {inset_bps}");
        assert!(
            picture + inset_bps <= 300e6 * 1.1,
            "together {} past the 300 Mbps link",
            picture + inset_bps
        );
        assert!(wifi.backlog_s < 0.1, "the queue kept growing");
    }

    #[test]
    fn decoder_saturation_idr_backs_off_immediately_and_ignores_idle_or_congested_links() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 32, 90.0).with_decoder_limit(Some(200_000_000));
        let mut usb = Link {
            bps: 2000e6,
            base: Duration::from_millis(2),
            backlog_s: 0.0,
        };
        // Ramp to 200 Mbps with fast 5 ms decode latency (like H.264).
        simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut usb, 3.0, None);
        assert!((mgr.last_requested_bps.unwrap() - 200e6).abs() < 1e6);

        // An IDR request while decode latency is low (5 ms) must NOT cap the decoder.
        mgr.report_decoder_saturation_at(now, &cfg.mode);
        assert_eq!(mgr.decoder_limiter.max_bps(), f32::MAX);

        // Push decode latency to 16 ms (heavy VPU load, still below 30 ms limiter) on uncongested USB.
        for _ in 0..32 {
            now += Duration::from_millis(11);
            ts += Duration::from_millis(11);
            mgr.report_frame_encoded(ts, Duration::from_millis(2), 275_000);
            mgr.report_frame_latencies_at(
                now,
                &cfg.mode,
                ts,
                Duration::from_millis(3),
                Duration::from_millis(16),
            );
        }

        // IDR request now indicates decoder saturation: immediate 0.85x backoff with cooldown.
        mgr.report_decoder_saturation_at(now, &cfg.mode);
        let (capped, _) = mgr.get_encoder_params_at(now, &cfg).unwrap();
        assert!(
            (150e6..=180e6).contains(&capped.bitrate_bps),
            "expected immediate ~170 Mbps cap after saturation IDR, got {}",
            capped.bitrate_bps
        );

        // A second IDR inside the 2 s cooldown must not compound the backoff.
        let first_cap = mgr.decoder_limiter.max_bps();
        mgr.report_decoder_saturation_at(now + Duration::from_millis(500), &cfg.mode);
        assert_eq!(mgr.decoder_limiter.max_bps(), first_cap);

        // Once cooldown passes, an IDR during network congestion must still be ignored.
        now += DECODER_SATURATION_COOLDOWN + Duration::from_millis(100);
        for _ in 0..32 {
            now += Duration::from_millis(11);
            ts += Duration::from_millis(11);
            mgr.report_frame_encoded(ts, Duration::from_millis(2), 200_000);
            mgr.report_frame_latencies_at(
                now,
                &cfg.mode,
                ts,
                Duration::from_millis(40),
                Duration::from_millis(16),
            );
        }
        mgr.report_decoder_saturation_at(now, &cfg.mode);
        assert_eq!(mgr.decoder_limiter.max_bps(), first_cap);
    }

    #[test]
    fn low_fps_stretch_does_not_falsely_raise_decoder_cap() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let cfg = adaptive_config(Switch::Disabled);
        let mut mgr = BitrateManager::new_at(now, 32, 90.0).with_decoder_limit(Some(200_000_000));
        let mut usb = Link {
            bps: 2000e6,
            base: Duration::from_millis(2),
            backlog_s: 0.0,
        };
        simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut usb, 3.0, None);

        // Trigger a decoder cap down from 200 Mbps to ~150 Mbps.
        for _ in 0..6 {
            now += Duration::from_millis(11);
            ts += Duration::from_millis(11);
            mgr.report_frame_encoded(ts, Duration::from_millis(2), 275_000);
            mgr.report_frame_latencies_at(
                now,
                &cfg.mode,
                ts,
                Duration::from_millis(3),
                Duration::from_millis(45),
            );
        }
        let (capped, _) = mgr.get_encoder_params_at(now, &cfg).unwrap();
        let cap_before_low_fps = mgr.decoder_limiter.max_bps();
        assert!(
            cap_before_low_fps < 190e6,
            "expected backoff, got {cap_before_low_fps}"
        );
        assert!(capped.bitrate_bps <= cap_before_low_fps + 1.0);

        // Drop to 30 FPS (1/3 of 90 Hz -> actual sent bitrate is ~1/3 of requested) with cool 8 ms
        // decode latency for 6 seconds: the decoder cap must NOT climb while underloaded.
        let low_fps = Game {
            frame_interval: Duration::from_micros(33_333),
            encoder_latency: Duration::from_millis(2),
        };
        simulate_game(
            &mut mgr, &cfg, &mut now, &mut ts, &mut usb, &low_fps, 6.0, None,
        );
        assert_eq!(
            mgr.decoder_limiter.max_bps(),
            cap_before_low_fps,
            "low-FPS stretch falsely raised dynamic_decoder_max_bps from {cap_before_low_fps} to {}",
            mgr.decoder_limiter.max_bps()
        );

        // Once full 90 FPS returns and decodes comfortably fast (5 ms), the cap recovers.
        simulate(&mut mgr, &cfg, &mut now, &mut ts, &mut usb, 3.0, None);
        assert!(
            mgr.decoder_limiter.max_bps() > cap_before_low_fps * 1.1,
            "expected recovery at full 90 FPS above {cap_before_low_fps}, got {}",
            mgr.decoder_limiter.max_bps()
        );
    }

    #[test]
    fn severe_decoder_latency_spike_backs_off_faster_than_nominal_overstep_count() {
        let mut now = Instant::now();
        let mut ts = Duration::ZERO;
        let mut cfg = adaptive_config(Switch::Disabled);
        if let BitrateMode::Adaptive {
            decoder_latency_limiter: Switch::Enabled(limiter),
            ..
        } = &mut cfg.mode
        {
            limiter.latency_overstep_frames = 90;
        }
        let mut mgr = BitrateManager::new_at(now, 32, 90.0).with_decoder_limit(Some(200_000_000));
        mgr.get_encoder_params_at(now, &cfg).unwrap();

        // 48 ms (> 1.5x 30 ms) is weighted 5x, so 18 frames (~0.2 s) must trigger backoff
        // instead of waiting all 90 frames (1.0 s).
        for _ in 0..18 {
            now += Duration::from_millis(11);
            ts += Duration::from_millis(11);
            mgr.report_frame_encoded(ts, Duration::from_millis(2), 200_000);
            mgr.report_frame_latencies_at(
                now,
                &cfg.mode,
                ts,
                Duration::from_millis(2),
                Duration::from_millis(48),
            );
        }
        assert!(
            mgr.decoder_limiter.max_bps() < f32::MAX,
            "severe 48 ms decode spike should back off in 18 frames, not wait for 90"
        );
    }
}
