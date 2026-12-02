//! How the desktop bitrate is shared between streams. The source looked at most recently gets
//! the most per pixel, and each source looked at before it gets `falloff` times the one after.
//! A picture that is not being looked at and uses little of its share lends the rest.

use balvr_common::parking_lot::Mutex;
use balvr_packets::StreamSourceId;
use balvr_session::DesktopFocusBitrateConfig;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// Sources remembered in look order. A source further back ranks with the never-seen ones.
const REMEMBERED: usize = 16;

/// A picture lending its share keeps this many times what it uses, so a small change on it still
/// fits.
const LEND_HEADROOM: f64 = 2.0;

/// A lending picture that uses this much of what it keeps gets its whole share back.
const LEND_RECALL: f64 = 0.7;

/// Weight of the newest measurement in the usage average.
const USAGE_SMOOTHING: f64 = 0.5;

/// Sources by how recently they were looked at, newest first. A look counts once it has rested
/// on a source for the look time. A click or scroll counts at once.
#[derive(Default)]
pub struct Attention {
    order: Vec<StreamSourceId>,
    /// Source under the gaze now, and when the gaze arrived on it.
    resting: Option<(StreamSourceId, Instant)>,
}

impl Attention {
    /// The headset reports what is under the gaze. A repeat of the same source keeps its start.
    pub fn look(&mut self, source: Option<StreamSourceId>, now: Instant) {
        self.resting = match (source, self.resting) {
            (Some(source), Some((resting, since))) if resting == source => Some((source, since)),
            (Some(source), _) => Some((source, now)),
            (None, _) => None,
        };
    }

    /// A click or scroll on `source`. It moves first without waiting for the look time.
    pub fn touch(&mut self, source: StreamSourceId) {
        self.promote(source);
    }

    /// Moves the source under the gaze first once the gaze has rested there for `look_time`.
    /// True when the order changed.
    pub fn settle(&mut self, now: Instant, look_time: Duration) -> bool {
        match self.resting {
            Some((source, since)) if now.saturating_duration_since(since) >= look_time => {
                self.promote(source)
            }
            _ => false,
        }
    }

    /// Position in look order. Every source never looked at shares the position after the last.
    pub fn position(&self, source: StreamSourceId) -> usize {
        self.order
            .iter()
            .position(|looked| *looked == source)
            .unwrap_or(self.order.len())
    }

    /// The source the eyes are on now, or the one looked at most recently when they are off
    /// every panel.
    pub fn watched(&self) -> Option<StreamSourceId> {
        self.resting
            .map(|(source, _)| source)
            .or_else(|| self.order.first().copied())
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn promote(&mut self, source: StreamSourceId) -> bool {
        if self.order.first() == Some(&source) {
            return false;
        }
        self.order.retain(|looked| *looked != source);
        self.order.insert(0, source);
        self.order.truncate(REMEMBERED);
        true
    }
}

/// What one stream's share is computed from.
#[derive(Clone, Copy, Debug)]
pub struct StreamDemand {
    /// Encoded pixels per second.
    pub pixel_rate: f64,
    /// `Attention::position` of the stream's source. Only the order between streams matters.
    pub look: usize,
    /// Bits per second the stream sent lately. `None` until measured.
    pub used_bps: Option<f64>,
    /// What the stream was given last time. `None` for a new stream.
    pub granted_bps: Option<u64>,
    /// Scales the stream's weight by how near its panels are to the gaze, from `gaze_weight`.
    pub gaze: f64,
    /// The stream is not being encoded, so it takes no bitrate.
    pub paused: bool,
}

/// How much of its weight a stream keeps when its nearest panel is `gaze_deg` from where the
/// eyes look: half at `halving_deg`, a third at twice that, and so on.
pub fn gaze_weight(gaze_deg: f32, halving_deg: f32) -> f64 {
    1.0 / (1.0 + f64::from(gaze_deg.max(0.0)) / f64::from(halving_deg.max(1.0)))
}

/// How long a stream stays out of view before it pauses, and how long its gaze angle stays
/// larger before the stream's bitrate follows. Coming into view and nearing the gaze count at
/// once, so a glance or the edge of a turn does not move the bitrate back and forth.
const SIGHT_HOLD: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
enum Visibility {
    InView,
    OutOfView { since: Instant },
    Paused,
}

/// How the headset sees a stream's panels, held so brief changes do not move its bitrate.
pub struct StreamSight {
    visibility: Visibility,
    /// Degrees from the gaze to the stream's nearest panel, at least as near as reported in the
    /// last `SIGHT_HOLD`.
    pub gaze_deg: f32,
    held_since: Instant,
}

impl StreamSight {
    pub fn new(now: Instant) -> Self {
        Self {
            visibility: Visibility::InView,
            gaze_deg: 0.0,
            held_since: now,
        }
    }

    /// True when no panel of the stream has been in view for `SIGHT_HOLD`.
    pub fn is_paused(&self) -> bool {
        matches!(self.visibility, Visibility::Paused)
    }

    /// Takes what the headset reports. `pause` allows pausing at all. True when paused state
    /// changed.
    pub fn update(&mut self, in_view: bool, gaze_deg: f32, pause: bool, now: Instant) -> bool {
        let was_paused = self.is_paused();
        self.visibility = if in_view || !pause {
            Visibility::InView
        } else {
            match self.visibility {
                Visibility::InView => Visibility::OutOfView { since: now },
                Visibility::OutOfView { since }
                    if now.saturating_duration_since(since) >= SIGHT_HOLD =>
                {
                    Visibility::Paused
                }
                other => other,
            }
        };
        if gaze_deg <= self.gaze_deg || now.saturating_duration_since(self.held_since) >= SIGHT_HOLD
        {
            self.gaze_deg = gaze_deg;
            self.held_since = now;
        }
        self.is_paused() != was_paused
    }
}

/// Splits `total_bps` into `out`, one entry per demand. Without `focus` the split follows pixel
/// rate alone. With it, every picture first gets the minimum, and the rest goes by pixel rate
/// times `falloff` to the power of how many shown sources were looked at more recently, times
/// its gaze weight. A paused stream gets nothing and leaves its share to the others.
/// `max_bps` is the most one stream's decoder takes. A picture that would get more holds that,
/// and the others split what is left the same way, so the excess moves down the look order.
pub fn split_bitrate(
    total_bps: u64,
    max_bps: Option<u64>,
    demands: &[StreamDemand],
    focus: Option<&DesktopFocusBitrateConfig>,
    out: &mut Vec<u64>,
) {
    /// Marks a stream whose bitrate is not settled yet.
    const FREE: u64 = u64::MAX;

    out.clear();
    let active = demands.iter().filter(|demand| !demand.paused).count();
    if active == 0 {
        out.resize(demands.len(), 0);
        return;
    }
    let total = total_bps as f64;
    let count = active as f64;
    let cap = max_bps
        .filter(|max| *max > 0)
        .map_or(f64::INFINITY, |max| max as f64);
    let falloff = focus.map_or(1.0, |focus| f64::from(focus.falloff.clamp(0.01, 1.0)));
    let floor = focus
        .map_or(0.0, |focus| focus.min_bitrate_mbps as f64 * 1e6)
        .min(total / count)
        .min(cap);
    let lend = focus.is_some_and(|focus| focus.lend_unused);

    let rank = |index: usize| look_rank(demands, index);
    let weight = |index: usize| {
        let demand = &demands[index];
        if demand.paused {
            return 0.0;
        }
        demand.pixel_rate.max(1.0)
            * falloff.powi(rank(index).min(i32::MAX as usize) as i32)
            * demand.gaze.clamp(1e-3, 1.0)
    };
    let weight_sum: f64 = (0..demands.len()).map(weight).sum();
    let share =
        |index: usize| (floor + (total - floor * count) * weight(index) / weight_sum).min(cap);

    // What a lending picture keeps. The picture looked at most recently never lends.
    let kept = |index: usize| -> Option<f64> {
        if !lend || rank(index) == 0 {
            return None;
        }
        let demand = &demands[index];
        let used = demand.used_bps?;
        if demand
            .granted_bps
            .is_some_and(|granted| used >= granted as f64 * LEND_RECALL)
        {
            return None;
        }
        let keep = (used * LEND_HEADROOM).max(floor);
        (keep < share(index)).then_some(keep)
    };

    // Paused pictures take nothing and lending ones hold what they keep. The rest split what is
    // left by weight; any that would pass the decoder limit hold the limit, and the others split
    // again.
    out.extend((0..demands.len()).map(|index| {
        if demands[index].paused {
            0
        } else {
            kept(index).map_or(FREE, |keep| keep as u64)
        }
    }));
    loop {
        let (mut settled, mut free_count, mut free_weight) = (0.0, 0.0, 0.0);
        for (index, &bps) in out.iter().enumerate() {
            if bps == FREE {
                free_count += 1.0;
                free_weight += weight(index);
            } else {
                settled += bps as f64;
            }
        }
        if free_count == 0.0 {
            return;
        }
        let spare = (total - settled - floor * free_count).max(0.0);
        let portion = |index: usize| floor + spare * weight(index) / free_weight;
        let mut limited = false;
        for (index, bps) in out.iter_mut().enumerate() {
            if *bps == FREE && portion(index) > cap {
                *bps = cap as u64;
                limited = true;
            }
        }
        if !limited {
            for (index, bps) in out.iter_mut().enumerate() {
                if *bps == FREE {
                    *bps = portion(index) as u64;
                }
            }
            return;
        }
    }
}

/// How many shown sources were looked at more recently than stream `index`'s. Streams that
/// share a look position share a rank, so 0 is every stream tied for most recent.
pub fn look_rank(demands: &[StreamDemand], index: usize) -> usize {
    let look = demands[index].look;
    (0..demands.len())
        .filter(|&other| {
            let earlier = demands[other].look;
            earlier < look && demands[..other].iter().all(|seen| seen.look != earlier)
        })
        .count()
}

/// The frame rate an encoder should spread its bitrate over. An encoder budgets each frame as its
/// bitrate divided by this, so a stream that encodes fewer frames than `cap` gets bigger ones. Not
/// under half of `cap`, so a still picture that starts moving overshoots by at most twice its
/// bitrate until the next measurement. `cap` before the stream has been measured.
pub fn budget_fps(measured_fps: Option<f64>, cap: f32) -> f32 {
    let cap = cap.max(1.0);
    measured_fps.map_or(cap, |fps| (fps as f32).clamp(cap * 0.5, cap))
}

/// What each stream has sent since the last sample. The video sink adds to it.
#[derive(Default)]
pub struct StreamBytes(Mutex<BTreeMap<u8, Sent>>);

#[derive(Default)]
struct Sent {
    bytes: u64,
    frames: u32,
}

impl StreamBytes {
    /// `frame_complete` is the last packet of one encoded picture.
    pub fn add(&self, stream: u8, bytes: usize, frame_complete: bool) {
        let mut sent = self.0.lock();
        let sent = sent.entry(stream).or_default();
        sent.bytes += bytes as u64;
        sent.frames += u32::from(frame_complete);
    }
}

#[derive(Clone, Copy)]
struct StreamUsage {
    bps: f64,
    fps: f64,
}

/// Bits and frames per second each stream sent lately, from `StreamBytes` samples.
pub struct UsageMeter {
    since: Instant,
    streams: BTreeMap<u8, StreamUsage>,
}

impl UsageMeter {
    pub fn new(now: Instant) -> Self {
        Self {
            since: now,
            streams: BTreeMap::new(),
        }
    }

    /// Folds in what was sent since the last sample. A stream that sent nothing is at zero. A
    /// frame rate that rose is taken at once, so a picture that starts moving gets a frame-sized
    /// budget on the next split; one that fell is averaged.
    pub fn sample(&mut self, bytes: &StreamBytes, now: Instant) {
        let seconds = now.saturating_duration_since(self.since).as_secs_f64();
        self.since = now;
        let mut sent = bytes.0.lock();
        if seconds <= 0.0 {
            return;
        }
        for usage in self.streams.values_mut() {
            usage.bps *= 1.0 - USAGE_SMOOTHING;
            usage.fps *= 1.0 - USAGE_SMOOTHING;
        }
        for (&stream, sent) in sent.iter_mut() {
            let now_bps = sent.bytes as f64 * 8.0 / seconds;
            let now_fps = f64::from(sent.frames) / seconds;
            *sent = Sent::default();
            self.streams
                .entry(stream)
                .and_modify(|usage| {
                    usage.bps += now_bps * USAGE_SMOOTHING;
                    usage.fps = (usage.fps + now_fps * USAGE_SMOOTHING).max(now_fps);
                })
                .or_insert(StreamUsage {
                    bps: now_bps,
                    fps: now_fps,
                });
        }
    }

    /// Forgets every stream, so none lends until it has been measured again. An IDR or a new
    /// encoder is sized by the whole share, not by a static picture's trickle.
    pub fn forget(&mut self, bytes: &StreamBytes, now: Instant) {
        self.since = now;
        self.streams.clear();
        bytes.0.lock().clear();
    }

    pub fn used_bps(&self, stream: u8) -> Option<f64> {
        self.streams.get(&stream).map(|usage| usage.bps)
    }

    pub fn used_fps(&self, stream: u8) -> Option<f64> {
        self.streams.get(&stream).map(|usage| usage.fps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MBPS: u64 = 1_000_000;

    fn focus(falloff: f32, min_bitrate_mbps: u64, lend_unused: bool) -> DesktopFocusBitrateConfig {
        DesktopFocusBitrateConfig {
            falloff,
            look_time_ms: 300,
            min_bitrate_mbps,
            lend_unused,
            background_fps: 30.0,
            pause_out_of_view: true,
            gaze_halving_deg: 20.0,
        }
    }

    fn demand(pixel_rate: f64, look: usize) -> StreamDemand {
        StreamDemand {
            pixel_rate,
            look,
            used_bps: None,
            granted_bps: None,
            gaze: 1.0,
            paused: false,
        }
    }

    #[test]
    fn a_stream_pauses_only_after_staying_out_of_view_and_resumes_at_once() {
        let start = Instant::now();
        let mut sight = StreamSight::new(start);
        assert!(!sight.update(false, 90.0, true, start));
        assert!(!sight.update(false, 90.0, true, start + SIGHT_HOLD / 2));
        assert!(sight.update(false, 90.0, true, start + SIGHT_HOLD));
        assert!(sight.is_paused());
        // Back in view, even for a moment, it runs again.
        assert!(sight.update(true, 60.0, true, start + SIGHT_HOLD * 2));
        assert!(!sight.is_paused());
        // Never paused when pausing is off.
        let mut kept = StreamSight::new(start);
        assert!(!kept.update(false, 90.0, false, start + SIGHT_HOLD * 3));
        assert!(!kept.is_paused());
    }

    #[test]
    fn the_gaze_angle_follows_a_nearer_gaze_at_once_and_a_farther_one_after_a_hold() {
        let start = Instant::now();
        let mut sight = StreamSight::new(start);
        sight.update(true, 40.0, true, start + SIGHT_HOLD);
        assert_eq!(sight.gaze_deg, 40.0);
        sight.update(true, 10.0, true, start + SIGHT_HOLD * 2);
        assert_eq!(sight.gaze_deg, 10.0);
        // A glance away keeps the nearer angle until it lasts.
        let away = start + SIGHT_HOLD * 2;
        sight.update(true, 50.0, true, away + SIGHT_HOLD / 2);
        assert_eq!(sight.gaze_deg, 10.0);
        sight.update(true, 50.0, true, away + SIGHT_HOLD);
        assert_eq!(sight.gaze_deg, 50.0);
    }

    #[test]
    fn a_paused_stream_takes_nothing_and_leaves_its_share() {
        let config = focus(1.0, 10, false);
        let paused = StreamDemand {
            paused: true,
            ..demand(1.0, 0)
        };
        // Without the paused one's floor, the two visible ones split the whole budget.
        let shares = split(
            100 * MBPS,
            &[demand(1.0, 1), paused, demand(1.0, 2)],
            Some(&config),
        );
        assert_eq!(shares[1], 0);
        assert_eq!(shares[0] + shares[2], 100 * MBPS);
        assert_eq!(shares[0], shares[2]);
        // Nothing to give when every stream is paused.
        assert_eq!(
            split(100 * MBPS, &[paused, paused], Some(&config)),
            vec![0, 0]
        );
    }

    #[test]
    fn a_stream_far_from_the_gaze_gets_less_per_pixel() {
        let config = focus(1.0, 0, false);
        assert!((gaze_weight(20.0, 20.0) - 0.5).abs() < 1e-9);
        assert!((gaze_weight(40.0, 20.0) - 1.0 / 3.0).abs() < 1e-9);
        let beside = StreamDemand {
            gaze: gaze_weight(20.0, 20.0),
            ..demand(1.0, 0)
        };
        // Same picture size and look order: the stream 20° away gets half the looked-at one's.
        let shares = split(90 * MBPS, &[demand(1.0, 0), beside], Some(&config));
        assert_eq!(shares, vec![60 * MBPS, 30 * MBPS]);
    }

    fn split(
        total: u64,
        demands: &[StreamDemand],
        focus: Option<&DesktopFocusBitrateConfig>,
    ) -> Vec<u64> {
        split_limited(total, None, demands, focus)
    }

    fn split_limited(
        total: u64,
        max_bps: Option<u64>,
        demands: &[StreamDemand],
        focus: Option<&DesktopFocusBitrateConfig>,
    ) -> Vec<u64> {
        let mut out = Vec::new();
        split_bitrate(total, max_bps, demands, focus, &mut out);
        out
    }

    /// Shares match `expected_mbps` to a few bits per second of float rounding.
    fn assert_shares(shares: &[u64], expected_mbps: &[f64]) {
        assert_eq!(shares.len(), expected_mbps.len(), "{shares:?}");
        for (share, expected) in shares.iter().zip(expected_mbps) {
            assert!(
                (*share as f64 - expected * 1e6).abs() <= 2.0,
                "{shares:?} {expected_mbps:?}"
            );
        }
    }

    #[test]
    fn without_focus_the_split_follows_pixel_rate() {
        let full = 1920.0 * 1080.0 * 60.0;
        // Look order is ignored when focus is off.
        let demands = [
            demand(full, 2),
            demand(full / 2.0, 0),
            demand(full / 4.0, 1),
        ];
        assert_shares(
            &split(100 * MBPS, &demands, None),
            &[400.0 / 7.0, 200.0 / 7.0, 100.0 / 7.0],
        );
        assert!(split(100 * MBPS, &[], None).is_empty());
    }

    #[test]
    fn each_source_looked_at_earlier_gets_falloff_times_the_next() {
        let rate = 2560.0 * 1440.0 * 90.0;
        // Positions 0, 3, 7: sources between them are no longer shown and do not count.
        let demands = [demand(rate, 3), demand(rate, 0), demand(rate, 7)];
        let shares = split(700 * MBPS, &demands, Some(&focus(0.5, 0, false)));
        assert_shares(&shares, &[200.0, 400.0, 100.0]);

        // Two sources never looked at share a rank.
        let unseen = [demand(rate, 0), demand(rate, 1), demand(rate, 1)];
        let shares = split(400 * MBPS, &unseen, Some(&focus(0.5, 0, false)));
        assert_shares(&shares, &[200.0, 100.0, 100.0]);
    }

    #[test]
    fn bitrate_past_the_decoder_limit_moves_down_the_look_order() {
        let demands = [
            demand(1.0, 0),
            demand(1.0, 1),
            demand(1.0, 2),
            demand(1.0, 3),
        ];
        let config = focus(0.5, 0, false);
        // 320 for the first is past 220. The other three split the remaining 380 at 4:2:1.
        let shares = split_limited(600 * MBPS, Some(220 * MBPS), &demands, Some(&config));
        assert_shares(
            &shares,
            &[220.0, 380.0 * 4.0 / 7.0, 380.0 * 2.0 / 7.0, 380.0 / 7.0],
        );

        // Every picture at the limit leaves the rest unused rather than overfeed a decoder.
        let shares = split_limited(900 * MBPS, Some(220 * MBPS), &demands[..3], Some(&config));
        assert_shares(&shares, &[220.0, 220.0, 220.0]);
    }

    #[test]
    fn the_minimum_comes_first_and_never_exceeds_an_even_split() {
        let rate = 1.0;
        let demands = [demand(rate, 0), demand(rate, 1), demand(rate, 2)];
        let shares = split(370 * MBPS, &demands, Some(&focus(0.5, 10, false)));
        // 30 Mbps of minimums, then 340 split 4:2:1.
        assert_shares(
            &shares,
            &[
                10.0 + 340.0 * 4.0 / 7.0,
                10.0 + 340.0 * 2.0 / 7.0,
                10.0 + 340.0 / 7.0,
            ],
        );

        let starved = split(20 * MBPS, &demands, Some(&focus(0.5, 10, false)));
        assert_shares(&starved, &[20.0 / 3.0; 3]);
    }

    #[test]
    fn an_idle_background_picture_lends_to_the_one_looked_at() {
        let rate = 1.0;
        let config = focus(0.5, 10, true);
        let mut background = demand(rate, 1);
        background.used_bps = Some(4.0 * MBPS as f64);
        background.granted_bps = Some(300 * MBPS);
        let looked = StreamDemand {
            used_bps: Some(1.0),
            granted_bps: Some(600 * MBPS),
            ..demand(rate, 0)
        };
        let shares = split(900 * MBPS, &[looked, background], Some(&config));
        // Keeps twice its use, but not under the minimum. The looked-at picture lends nothing,
        // even though it is idle too.
        assert_shares(&shares, &[890.0, 10.0]);

        // Using most of what it kept, it gets its whole share back.
        background.used_bps = Some(8.0 * MBPS as f64);
        background.granted_bps = Some(10 * MBPS);
        let shares = split(900 * MBPS, &[looked, background], Some(&config));
        let full_shares = [10.0 + 880.0 * 2.0 / 3.0, 10.0 + 880.0 / 3.0];
        assert_shares(&shares, &full_shares);

        // Lending off, use does not matter.
        background.granted_bps = Some(300 * MBPS);
        background.used_bps = Some(0.0);
        let shares = split(
            900 * MBPS,
            &[looked, background],
            Some(&focus(0.5, 10, false)),
        );
        assert_shares(&shares, &full_shares);
    }

    #[test]
    fn a_look_counts_after_the_look_time_and_a_click_at_once() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let start = Instant::now();
        let look_time = Duration::from_millis(300);
        let mut attention = Attention::default();
        assert_eq!(attention.position(monitor), 0);

        attention.look(Some(window), start);
        assert!(!attention.settle(start + Duration::from_millis(200), look_time));
        // The same source again keeps the time the gaze arrived.
        attention.look(Some(window), start + Duration::from_millis(250));
        assert!(attention.settle(start + Duration::from_millis(300), look_time));
        assert_eq!(attention.position(window), 0);
        assert_eq!(attention.position(monitor), 1);

        // A glance that leaves before the look time does not count.
        attention.look(Some(monitor), start + Duration::from_millis(400));
        attention.look(None, start + Duration::from_millis(500));
        assert!(!attention.settle(start + Duration::from_secs(2), look_time));
        assert_eq!(attention.position(window), 0);

        // While the eyes rest on a source, `watched` is that source before the look order
        // settles; once they leave every panel, it stays the one looked at most recently.
        attention.look(Some(monitor), start + Duration::from_millis(600));
        assert_eq!(attention.watched(), Some(monitor));
        assert_eq!(attention.position(window), 0);
        attention.look(None, start + Duration::from_millis(700));
        assert_eq!(attention.watched(), Some(window));

        attention.touch(monitor);
        assert_eq!(attention.position(monitor), 0);
        assert_eq!(attention.position(window), 1);
    }

    #[test]
    fn usage_is_averaged_per_stream_and_forgotten_on_request() {
        let start = Instant::now();
        let bytes = StreamBytes::default();
        let mut meter = UsageMeter::new(start);
        for _ in 0..5 {
            bytes.add(2, 25_000, true);
        }
        meter.sample(&bytes, start + Duration::from_millis(250));
        assert_eq!(meter.used_bps(2), Some(4_000_000.0));
        assert_eq!(meter.used_fps(2), Some(20.0));
        // A quiet stream decays toward zero.
        meter.sample(&bytes, start + Duration::from_millis(500));
        assert_eq!(meter.used_bps(2), Some(2_000_000.0));
        assert_eq!(meter.used_fps(2), Some(10.0));
        assert_eq!(meter.used_bps(3), None);
        // A frame rate that rose is taken at once. Only a frame's last packet counts as a frame.
        for _ in 0..10 {
            bytes.add(2, 1, false);
            bytes.add(2, 1, true);
        }
        meter.sample(&bytes, start + Duration::from_millis(750));
        assert_eq!(meter.used_fps(2), Some(40.0));

        bytes.add(2, 1, true);
        meter.forget(&bytes, start + Duration::from_millis(800));
        assert_eq!(meter.used_bps(2), None);
        assert_eq!(meter.used_fps(2), None);
        meter.sample(&bytes, start + Duration::from_millis(1050));
        assert_eq!(meter.used_bps(2), None);
    }

    #[test]
    fn the_budget_rate_follows_what_was_encoded_within_half_the_cap() {
        assert_eq!(budget_fps(None, 90.0), 90.0);
        assert_eq!(budget_fps(Some(70.0), 90.0), 70.0);
        // A still picture is budgeted as if half the cap, so motion cannot overshoot far.
        assert_eq!(budget_fps(Some(2.0), 90.0), 45.0);
        assert_eq!(budget_fps(Some(200.0), 30.0), 30.0);
    }
}
