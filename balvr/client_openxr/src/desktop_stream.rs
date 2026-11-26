//! A desktop session: panels drawn as geometry into the eye view, so a cross shows the nearer
//! surface, and a transparent projection layer on top with the panel menu and controller rays.
//! The virtual keyboard is one of those surfaces, so a panel in front of it covers it and one
//! behind it does not.
//!
//! The eye view is the same pose and field the ray overlay uses. A tighter frustum is an opaque
//! card on Pico, which hides passthrough. Empty pixels stay alpha 0.

use crate::{
    desktop_keyboard,
    desktop_panel::{DesktopPanel, KeyboardView, MenuFrame, PanelPicture},
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext, InteractionSourcesConfig},
    quick_menu::{QuickMenu, QuickMenuAction, QuickMenuState},
    toast_banner::ToastBanner,
    wrist_watch::{WatchTelemetry, WristWatch},
};
use balvr_client_core::{
    ClientCoreContext,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSink, VideoDecoderSource},
};
use balvr_common::{
    BalvrFoveatedEncodingParams, Fov, Pose, RelaxedAtomic, ViewParams,
    anyhow::{Result, anyhow},
    error,
    glam::{UVec2, Vec2, Vec3},
    info,
    parking_lot::{Mutex, RwLock},
};
use balvr_graphics::{
    CrtBaker, CrtEffect, CrtTarget, DecodedFrame, DesktopFrameBatcher, DesktopOverlayRenderer,
    DesktopPictureBlitter, DesktopPictureTarget, FoveatedFrame, GpuPassTimer, GraphicsContext,
    MenuQuad, OverlaySurface, PanelColor, PanelEffect, PanelGeometry, PanelSurface,
    PanelSwapchainImage, PointerRay, QuadMaskParams, QuadPlaneMasker, view_params_for_panel,
};
use balvr_packets::{
    DesktopGaze, DesktopPlayerState, DesktopShowSource, DesktopSourceDetail, DesktopStreamConfig,
    DesktopStreams, StreamSourceId,
};
use balvr_session::{CodecType, MediacodecProperty};
use balvr_system_info::Platform;
use openxr as xr;
use std::{
    collections::{HashMap, VecDeque},
    mem::{self, ManuallyDrop},
    ops::{Deref, DerefMut},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Builds and drops desktop decoders on a thread of its own. Each takes 40 to 90 ms on the Pico
/// 4, and on the render thread a stream's size change froze the panels for about 120 ms.
struct DecoderWorker {
    jobs: Option<mpsc::Sender<DecoderJob>>,
    built: mpsc::Receiver<BuiltDecoder>,
    thread: Option<JoinHandle<()>>,
}

enum DecoderJob {
    Build {
        stream: u8,
        config: VideoDecoderConfig,
    },
    Retire(VideoDecoderSource),
}

struct BuiltDecoder {
    stream: u8,
    config: VideoDecoderConfig,
    sink: VideoDecoderSink,
    source: VideoDecoderSource,
}

impl DecoderWorker {
    fn new(core_context: Arc<ClientCoreContext>, report_stats: bool) -> Self {
        let (jobs, queue) = mpsc::channel::<DecoderJob>();
        let (built_sender, built) = mpsc::channel();
        let thread = thread::spawn(move || {
            for job in queue {
                match job {
                    DecoderJob::Build { stream, config } => {
                        let ctx = Arc::clone(&core_context);
                        let (sink, source) = video_decoder::create_decoder(
                            config.clone(),
                            move |result: Result<Duration>| match result {
                                Ok(timestamp) => {
                                    if report_stats {
                                        ctx.report_frame_decoded(timestamp);
                                    }
                                }
                                Err(error) => ctx.report_fatal_decoder_error(&error.to_string()),
                            },
                        );
                        // With the stream context gone, the decoder drops here.
                        let _ = built_sender.send(BuiltDecoder {
                            stream,
                            config,
                            sink,
                            source,
                        });
                    }
                    DecoderJob::Retire(source) => drop(source),
                }
            }
        });
        Self {
            jobs: Some(jobs),
            built,
            thread: Some(thread),
        }
    }

    fn build(&self, stream: u8, config: VideoDecoderConfig) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(DecoderJob::Build { stream, config });
        }
    }

    /// Drops `source` on the worker, or here if the worker is gone.
    fn retire(&self, source: VideoDecoderSource) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(DecoderJob::Retire(source));
        }
    }
}

impl Drop for DecoderWorker {
    fn drop(&mut self) {
        // Closing the queue ends the thread after what is queued. Waiting for it means every
        // decoder of this context is gone before a new stream starts building its own.
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            balvr_common::join_or_detach(thread, Duration::from_secs(2), "desktop decoders");
        }
    }
}

/// Which of the frames arriving for a stream its decoder is given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Feed {
    Feeding,
    /// Nothing until a key frame. The decoder is new, and frames before its first key frame
    /// refer to pictures it never had.
    AwaitingKeyFrame,
    /// Nothing: the stream's encoder changed codec, and a decoder for it is on its way.
    Parked,
}

impl Feed {
    /// Whether a frame goes to the decoder. A key frame starts a decoder waiting for one.
    fn admit(&mut self, key_frame: bool) -> bool {
        match self {
            Feed::Feeding => true,
            Feed::AwaitingKeyFrame if key_frame => {
                *self = Feed::Feeding;
                true
            }
            Feed::AwaitingKeyFrame | Feed::Parked => false,
        }
    }
}

/// One desktop stream's picture, at the stream's picture size.
struct StreamPicture {
    size: UVec2,
    /// How the stream squeezes each of its views; the target stays at `size`, the copy
    /// un-squeezes.
    foveation: Option<BalvrFoveatedEncodingParams>,
    /// Views across and down the foveated stream's frames hold, each squeezed alike. [1, 1]
    /// without foveation, whose frames are the picture as it is.
    views: UVec2,
    target: DesktopPictureTarget,
    /// With frame blending, the picture `target` replaced, once the stream first blends. Copies
    /// then alternate between the two: each goes into the older one, which becomes `target`, so
    /// fading from the last picture costs no copy of its own.
    previous: Option<DesktopPictureTarget>,
    mip_levels: u32,
    /// A decoded picture has been copied in, so the eye pass can sample it.
    ready: bool,
    /// How many pictures have been copied in, so a CRT drawn from an older one is drawn again.
    copies: u64,
    blend: FrameBlend,
}

impl StreamPicture {
    /// The size of the pictures the decoder outputs for this one, before decoder padding.
    fn decoded_size(&self) -> UVec2 {
        self.foveation.map_or(self.size, |params| {
            self.views * UVec2::from_array(params.encoded_view_resolution)
        })
    }
}

/// Shortest frame interval a stream's rate is measured in.
const BLEND_MIN_INTERVAL: f32 = 0.005;
/// A longer gap between pictures is a pause, as a desktop that does not change sends none, and
/// not a frame rate. The picture after it shows at once.
const BLEND_MAX_INTERVAL: f32 = 0.25;
/// A stream starts blending once its frames come more than this many display frames apart, on
/// average: below 45 fps on a 90 Hz display. 60 fps content, whose frames land alternately one
/// and two display frames apart, averages 1.5 and so never starts.
const BLEND_START_DISPLAY_FRAMES: f32 = 2.0;
/// A blending stream stops once its frames come less than this many display frames apart, on
/// average. Pictures are taken once a display frame, so a stream at 30 fps sometimes shows two
/// in a row; the gap between the limits keeps that from stopping and restarting it.
const BLEND_STOP_DISPLAY_FRAMES: f32 = 1.5;
/// Weight of each new interval in the smoothed one.
const BLEND_SMOOTHING: f32 = 0.25;
/// How often the streams that blend are logged, when they changed. A stream whose content
/// changes in bursts, a picture and its settling frames, starts and stops several times a second.
const BLEND_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// When a stream's pictures arrive, and whether the one shown fades in from the one before. A
/// stream streamed slower than the display, such as a panel not looked at, steps in peripheral
/// vision; fading over the measured interval hides that, a source frame late.
#[derive(Default)]
struct FrameBlend {
    arrived: Option<Instant>,
    /// Seconds between the last two pictures, 0 after a pause or before there are two.
    last: f32,
    /// `last` smoothed over several pictures, 0 until measured.
    smoothed: f32,
    /// The stream arrives slow enough to blend, with hysteresis.
    slow: bool,
    /// The latest picture fades in from the one before it.
    fading: bool,
}

impl FrameBlend {
    fn arrive(&mut self, now: Instant) {
        if let Some(arrived) = self.arrived {
            let interval = now.saturating_duration_since(arrived).as_secs_f32();
            if interval > BLEND_MAX_INTERVAL {
                self.last = 0.0;
            } else {
                self.last = interval.max(BLEND_MIN_INTERVAL);
                self.smoothed = if self.smoothed > 0.0 {
                    self.smoothed + (self.last - self.smoothed) * BLEND_SMOOTHING
                } else {
                    self.last
                };
            }
        }
        self.arrived = Some(now);
    }

    /// Whether the stream arrives slower than the display, a frame every `display_interval`
    /// seconds, judged on the smoothed interval: it starts above `BLEND_START_DISPLAY_FRAMES`
    /// and stops below `BLEND_STOP_DISPLAY_FRAMES`.
    fn blending(&mut self, display_interval: f32) -> bool {
        let frames = if self.slow {
            BLEND_STOP_DISPLAY_FRAMES
        } else {
            BLEND_START_DISPLAY_FRAMES
        };
        self.slow = self.smoothed > display_interval * frames;
        self.slow
    }

    /// Whether the latest picture has one before it to fade from: not after a pause.
    fn follows(&self) -> bool {
        self.last > 0.0
    }

    /// The weight of the latest picture against the one before at `now`: 0 as it arrives, 1
    /// one smoothed interval later, when the next is due. 1 when it does not fade.
    fn weight(&self, now: Instant) -> f32 {
        match self.arrived {
            Some(arrived) if self.fading && self.smoothed > 0.0 => {
                let age = now.saturating_duration_since(arrived).as_secs_f32();
                (age / self.smoothed).clamp(0.0, 1.0)
            }
            _ => 1.0,
        }
    }
}

/// Frames a stream's decoder may still hold. Older centers are dropped, so a decoder that skips
/// frames does not grow the queue.
const MAX_PENDING_CENTERS: usize = 64;

/// The center each frame given to a foveated stream's decoder was squeezed around, in
/// timestamp order, and the center of the last frame copied out.
#[derive(Default)]
struct FrameCenters {
    pending: VecDeque<(Duration, Vec2)>,
    last: Option<Vec2>,
}

impl FrameCenters {
    fn push(&mut self, timestamp: Duration, center: Vec2) {
        if self.pending.len() >= MAX_PENDING_CENTERS {
            self.pending.pop_front();
        }
        self.pending.push_back((timestamp, center));
    }

    /// The center of the decoded frame of `timestamp`, or the last one known. Decoders output in
    /// timestamp order, so earlier entries are frames they dropped.
    fn take(&mut self, timestamp: Duration) -> Option<Vec2> {
        while let Some(&(pushed, center)) = self.pending.front() {
            if pushed > timestamp {
                break;
            }
            self.pending.pop_front();
            if pushed == timestamp {
                self.last = Some(center);
                break;
            }
        }
        self.last
    }
}

/// A panel's CRT for one eye, drawn from that eye's part of its stream's picture, and what it
/// was drawn from.
struct CrtBake {
    target: CrtTarget,
    /// The CRT drawn from the stream's previous picture, with the same input otherwise, while
    /// `fades`. Swapped with `target` when the next picture is drawn, as the pictures are.
    previous: Option<CrtTarget>,
    drawn: Option<CrtInput>,
    /// `previous` holds the stream's previous picture, and the panel fades from it.
    fades: bool,
}

struct PendingCrtBake {
    key: (u64, usize),
    stream: u8,
    uv: [f32; 4],
    color: PanelColor,
    crt: CrtEffect,
    bake_previous: bool,
}

/// Everything a CRT is drawn from. The same input draws the same CRT again.
#[derive(PartialEq)]
struct CrtInput {
    picture: u64,
    copies: u64,
    uv: [f32; 4],
    color: PanelColor,
    crt: CrtEffect,
}

/// Whether a decoded buffer of `buffer` pixels holds a frame of the `pending` picture rather than
/// of the `shown` one. Decoders may pad the buffer beyond the picture on the right and bottom, so
/// it belongs to the picture it covers with the least padding. A buffer of unknown size, or one
/// that covers neither, goes to the pending picture, which the stream has moved to.
fn holds_pending(buffer: Option<UVec2>, shown: UVec2, pending: UVec2) -> bool {
    let Some(buffer) = buffer else {
        return true;
    };
    let padding = |picture: UVec2| {
        (buffer.x >= picture.x && buffer.y >= picture.y)
            .then(|| (buffer.x - picture.x) + (buffer.y - picture.y))
    };
    match (padding(pending), padding(shown)) {
        (Some(pending), Some(shown)) => pending <= shown,
        (None, Some(_)) => false,
        _ => true,
    }
}

/// One button row is drawn this many pixels tall, so menu text is not a handful of eye-buffer pixels.
/// A row spans about 25 to 45 display pixels at the starting distance. The compositor reads the whole
/// menu texture every frame without mipmaps, so a denser one costs frames while the menu is open.
const MENU_ROW_PX: f32 = 64.0;
const MENU_MAX_EDGE: u32 = 4096;
const MENU_MIN_EDGE: u32 = 64;
/// Keeps the menu quad in front of the picture it covers.
const MENU_LAYER_OFFSET_M: f32 = 0.02;
/// The tick in the controller when a key of the virtual keyboard goes down.
const KEY_CLICK: Duration = Duration::from_millis(12);
const KEY_CLICK_AMPLITUDE: f32 = 0.35;
/// The looked-at source is sent again this often while it stays the same.
const LOOK_RESEND: Duration = Duration::from_secs(1);
/// How long the eyes rest near a new point before it is sent as where they rest, so the path of a
/// saccade is not sent, only where it lands. A saccade's samples are several degrees apart, far
/// more than counts as resting, so this holds back only the landing: about two samples of a 90 Hz
/// tracker. Until the foveated region follows, the eyes see the squeezed periphery.
const GAZE_DWELL: Duration = Duration::from_millis(20);
/// How often a point that keeps moving past a saccade is sent as it goes.
const SWEEP_INTERVAL: Duration = Duration::from_millis(50);
/// Longest a saccade carries the eyes before they land. A point still moving after this is carried
/// by a head turn or by the eyes following something.
const SACCADE_TIME: Duration = Duration::from_millis(80);
/// Long sides a source's stream is asked for. Steps of about 1.5× keep a stream within two thirds
/// of what its panel can show, with few encoder rebuilds as the panel moves.
const DETAIL_STEPS: [u32; 5] = [960, 1280, 1920, 2560, 3840];
/// In-VR overlay panels cap at 2560p long side (1440p) for crisp readable text without pushing
/// a 4K desktop decoder alongside 90 Hz stereo VR + PyroWave foveal inset.
const OVERLAY_DETAIL_STEPS: [u32; 4] = [960, 1280, 1920, 2560];
/// Radii the eyes see sharply, in thousandths of a source's long side, a source's stream is
/// told. Steps of 1.25× keep the region the PC keeps at full resolution within a fifth of what
/// the panel needs, with few encoder rebuilds as the panel moves.
const FOVEA_STEPS: [u32; 13] = [25, 31, 39, 49, 61, 76, 95, 119, 149, 186, 233, 291, 364];
/// Stream pixels a panel gets per degree its long edge spans. The starting panel, 51° wide, keeps
/// the 2560 it was always streamed at, where desktop text looked right. One stream pixel per
/// display pixel left that panel at 960, and text was too blurry to read.
const DETAIL_PX_PER_DEGREE: f32 = 50.0;
/// A step down waits until the panel needs this fraction of the lower step or less, for
/// `DETAIL_DROP_DELAY`, so walking past a panel does not rebuild its stream twice.
const DETAIL_DROP_FRACTION: f32 = 0.8;
const DETAIL_DROP_DELAY: Duration = Duration::from_secs(2);
/// A step down that comes only from looking away waits longer than one from the panel's span, so
/// looking between panels does not keep rebuilding their streams.
const GAZE_DETAIL_DROP_DELAY: Duration = Duration::from_secs(5);
/// Deepest mip chains built for stream pictures and baked CRTs. `1/32` covers shrunk panels and
/// CRT glow (`lod + 4.0`) while skipping the tiny `1/64..1x1` passes on tile GPUs.
const MAX_PICTURE_MIP_LEVELS: u32 = 6;
const MAX_CRT_MIP_LEVELS: u32 = 5;
/// Long-side caps a CRT panel's baked texture steps between as the panel or gaze moves.
const CRT_STEPS: [u32; 5] = [640, 960, 1280, 1920, 2560];

/// The smallest step of `ladder` that holds `value`, or the largest.
fn ladder_step(ladder: &[u32], value: f32) -> u32 {
    ladder
        .iter()
        .copied()
        .find(|&step| step as f32 >= value)
        .unwrap_or(ladder[ladder.len() - 1])
}

/// Each item's step on a ladder, with when it first could have dropped one.
struct DetailSteps<K = StreamSourceId> {
    ladder: &'static [u32],
    steps: HashMap<K, (u32, Option<Instant>)>,
}

impl<K: Copy + Eq + std::hash::Hash> DetailSteps<K> {
    fn new(ladder: &'static [u32]) -> Self {
        Self {
            ladder,
            steps: HashMap::new(),
        }
    }

    /// Moves each item toward what it needs, in the ladder's unit: up at once, down only after the
    /// drop delay well below the lower step. Each entry is `(key, value, full)`, where `full` is
    /// what it would need with the eyes on it; a drop that `full` would not take waits
    /// `GAZE_DETAIL_DROP_DELAY`. True when a step changed or an item came or went.
    fn update(&mut self, needed: &[(K, f32, f32)], now: Instant) -> bool {
        let mut changed = self.steps.len() != needed.len()
            || needed.iter().any(|(key, ..)| !self.steps.contains_key(key));
        self.steps
            .retain(|key, _| needed.iter().any(|(shown, ..)| shown == key));
        for &(key, pixels, full) in needed {
            let wanted = ladder_step(self.ladder, pixels);
            let Some((step, lower_since)) = self.steps.get_mut(&key) else {
                self.steps.insert(key, (wanted, None));
                continue;
            };
            if wanted > *step {
                (*step, *lower_since) = (wanted, None);
                changed = true;
                continue;
            }
            let lower = ladder_step(self.ladder, pixels / DETAIL_DROP_FRACTION);
            if lower >= *step {
                *lower_since = None;
                continue;
            }
            let span_lower = ladder_step(self.ladder, full.max(pixels) / DETAIL_DROP_FRACTION);
            let delay = if span_lower < *step {
                DETAIL_DROP_DELAY
            } else {
                GAZE_DETAIL_DROP_DELAY
            };
            if now - *lower_since.get_or_insert(now) >= delay {
                (*step, *lower_since) = (lower, None);
                changed = true;
            }
        }
        changed
    }

    fn list(&self) -> Vec<(K, u32)> {
        self.steps
            .iter()
            .map(|(&key, &(step, _))| (key, step))
            .collect()
    }

    fn step(&self, key: K) -> Option<u32> {
        self.steps.get(&key).map(|&(step, _)| step)
    }
}

/// Timed GPU passes, by index into the timer.
const TIMED_COPY: &str = "picture copy + mipmaps";
const TIMED_PANELS: &str = "panel eyes";
const TIMED_MENU: &str = "menu";
const TIMED_CRT: &str = "crt bake";
const TIMED_COPY_PASS: usize = 0;
const TIMED_PANELS_PASS: usize = 1;
const TIMED_MENU_PASS: usize = 2;
const TIMED_CRT_PASS: usize = 3;

/// The panel menu's picture, drawn inside `PanelGeometry` so it stays locked to its panel.
struct MenuPicture {
    target: DesktopPictureTarget,
    size: UVec2,
    painted: Option<(Vec<MenuQuad>, Vec<String>)>,
}

/// The keyboard's picture. Moving or resizing it does not redraw: the quads are in canvas meters.
struct KeyboardPicture {
    target: DesktopPictureTarget,
    size: UVec2,
    painted_generation: Option<u64>,
}

/// OpenXR `CompositionLayerQuad` backing swapchain for a non-overlapping flat desktop panel.
/// Reused across static frames with zero GPU work; updated via a single `vkCmdCopyImage` only
/// when `StreamPicture::copies` advances.
struct QuadSwapchain {
    swapchain: AppSwapchain,
    images: Vec<u64>,
    size: UVec2,
    last_copies: u64,
}

/// OpenXR `CompositionLayerQuad` backing swapchain for an alpha-masked BSP piece of a flat panel
/// (up to 4 half-space clip planes, updated only when the desktop frame or clip planes change).
struct QuadMaskSwapchain {
    swapchain: AppSwapchain,
    images: Vec<u64>,
    size: UVec2,
    last_copies: u64,
    last_params: QuadMaskParams,
}

/// Metadata for a panel (or BSP-clipped piece) promoted to an OpenXR Quad or Cylinder layer.
struct PromotedQuad {
    stream: u8,
    pose: Pose,
    width_m: f32,
    height_m: f32,
    curve: f32,
    size: UVec2,
    /// `None` => opaque `quad_targets[&stream]`; `Some(slot)` => masked `quad_mask_targets[&(stream, slot)]`.
    mask_slot: Option<u8>,
}

/// Maximum number of OpenXR quad layers submitted simultaneously. On Pico 4 Enterprise / Adreno
/// 650, each extra OpenXR layer adds ~1.1 ms ATWGPU; capping at 4 layers keeps total ATWGPU well
/// inside the 11.1 ms 90 Hz budget (covering up to 4 flat panels, or a 3-layer intersecting pair
/// + 1 extra panel, or a 3-panel single-split BSP).
const MAX_PROMOTED_QUADS: usize = 4;

/// Maximum promoted OpenXR quad/cylinder layers for pinned in-VR overlay panels (leaves room for
/// the VR projection layer and optional passthrough layer within Pico 4's 4-layer 90 Hz budget).
const MAX_VR_PROMOTED_QUADS: usize = 2;

/// Unused clip plane sentinel: `dist = 1.0 + 0 + 0 = +1.0 => alpha = 1.0`.
const UNUSED_CLIP_PLANE: [f32; 4] = [1.0, 0.0, 0.0, 0.0];

/// Optional cylinder half-space clip `(cyl_x, cyl_y, [radius, sign, bias])`.
type CylClip = ([f32; 4], [f32; 4], [f32; 3]);

/// A 3D surface piece belonging to `panel_idx`, clipped by up to 3 flat planes + 1 cylinder.
struct BspPiece {
    panel_idx: usize,
    planes: Vec<[f32; 4]>,
    cyl: Option<CylClip>,
    poly: Vec<Vec3>,
}

/// Splitter surface used at a BSP node: either a flat plane or a concave cylinder.
enum BspSplitter {
    Plane {
        c: Vec3,
        n: Vec3,
    },
    Cylinder {
        axis_origin: Vec3,
        e1: Vec3,
        e2: Vec3,
        radius: f32,
        sign: f32,
    },
}

impl BspSplitter {
    fn signed_dist(&self, p: Vec3) -> f32 {
        match *self {
            Self::Plane { c, n } => (p - c).dot(n),
            Self::Cylinder {
                axis_origin,
                e1,
                e2,
                radius,
                sign,
            } => {
                let rel = p - axis_origin;
                let qx = rel.dot(e1);
                let qy = rel.dot(e2);
                sign * (radius - (qx * qx + qy * qy).sqrt())
            }
        }
    }
}

/// Clips a 3D perimeter polygon against a splitter's half-space (`signed_dist >= 0` when
/// `keep_front` is true, `<= 0` when false).
fn clip_poly_splitter(poly: &[Vec3], splitter: &BspSplitter, keep_front: bool) -> Vec<Vec3> {
    let mut out = Vec::with_capacity(poly.len() + 2);
    let sign = if keep_front { 1.0 } else { -1.0 };
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        let da = splitter.signed_dist(a) * sign;
        let db = splitter.signed_dist(b) * sign;
        if da >= 0.0 {
            out.push(a);
        }
        if (da >= 0.0) != (db >= 0.0) {
            let t = (da / (da - db)).clamp(0.0, 1.0);
            out.push(a.lerp(b, t));
        }
    }
    out
}

/// Samples 3D perimeter points of a flat or curved panel matching `panel_geometry.glsl` exactly
/// (4 corners when flat; 5 top + 5 bottom arc points when curved).
fn panel_surface_points(center: Vec3, right: Vec3, up: Vec3, curve: f32) -> Vec<Vec3> {
    if curve <= 1e-4 {
        return quad_corners(center, right, up).to_vec();
    }
    let normal = right.cross(up).normalize_or_zero();
    let half_w = right.length();
    let mut pts = Vec::with_capacity(10);
    // Bottom edge left -> right, then top edge right -> left (CCW perimeter).
    for &s in &[-1.0_f32, -0.5, 0.0, 0.5, 1.0] {
        let angle = s * curve;
        let x = angle.sin() / curve;
        let z = (1.0 - angle.cos()) / curve;
        pts.push(center + right * x - up + normal * (z * half_w));
    }
    for &s in &[1.0_f32, 0.5, 0.0, -0.5, -1.0] {
        let angle = s * curve;
        let x = angle.sin() / curve;
        let z = (1.0 - angle.cos()) / curve;
        pts.push(center + right * x + up + normal * (z * half_w));
    }
    pts
}

/// Recursively builds a back-to-front BSP ordering for an arbitrary set of flat AND curved 3D
/// panel pieces, supporting flat↔flat, flat↔curved, and curved↔curved diagonal intersections!
/// Returns `false` if any splitter slices between both eyes, a piece exceeds 3 flat planes or 1
/// cylinder clip, or total output layers exceed `budget`.
fn build_bsp(
    mut pieces: Vec<BspPiece>,
    eye0: Vec3,
    eye1: Vec3,
    panel_geom: &[(Vec3, Vec3, Vec3, f32, [ScreenBox; 2])],
    budget: usize,
    out: &mut Vec<BspPiece>,
) -> bool {
    if pieces.is_empty() {
        return true;
    }
    if out.len() + pieces.len() > budget {
        return false;
    }
    if pieces.len() == 1 {
        out.push(pieces.pop().unwrap());
        return true;
    }

    // Pick a splitter whose surface has both eyes clearly on the same side, preferring fewer
    // splits (and flat splitters over cylinder splitters on ties).
    const EPS: f32 = 0.001;
    let mut best_root: Option<(usize, usize, bool, BspSplitter)> = None;
    for (idx, cand) in pieces.iter().enumerate() {
        let (c_r, r_r, u_r, curve_r, _) = panel_geom[cand.panel_idx];
        let mut n = r_r.cross(u_r).normalize_or_zero();
        if n.length_squared() < 1e-6 {
            continue;
        }
        let (is_cyl, splitter) = if curve_r <= 1e-4 {
            let e0 = (eye0 - c_r).dot(n);
            let e1 = (eye1 - c_r).dot(n);
            if e0.abs() < 0.02 || e1.abs() < 0.02 || e0 * e1 <= 0.0 {
                continue;
            }
            if e0 < 0.0 {
                n = -n;
            }
            (false, BspSplitter::Plane { c: c_r, n })
        } else {
            let radius = r_r.length() / curve_r;
            let axis_origin = c_r + n * radius;
            let axis_dir = u_r.normalize_or_zero();
            let e1 = n;
            let e2 = axis_dir.cross(e1).normalize_or_zero();
            if e2.length_squared() < 1e-6 {
                continue;
            }
            let raw = |p: Vec3| {
                let rel = p - axis_origin;
                let qx = rel.dot(e1);
                let qy = rel.dot(e2);
                radius - (qx * qx + qy * qy).sqrt()
            };
            let e0 = raw(eye0);
            let e1_d = raw(eye1);
            if e0.abs() < 0.02 || e1_d.abs() < 0.02 || e0 * e1_d <= 0.0 {
                continue;
            }
            let sign = if e0 > 0.0 { 1.0 } else { -1.0 };
            (
                true,
                BspSplitter::Cylinder {
                    axis_origin,
                    e1,
                    e2,
                    radius,
                    sign,
                },
            )
        };

        let mut splits = 0usize;
        for (j, other) in pieces.iter().enumerate() {
            if j == idx {
                continue;
            }
            let (mut has_f, mut has_b) = (false, false);
            for &v in &other.poly {
                let d = splitter.signed_dist(v);
                if d > EPS {
                    has_f = true;
                } else if d < -EPS {
                    has_b = true;
                }
            }
            if has_f && has_b {
                splits += 1;
            }
        }
        let better = best_root
            .as_ref()
            .is_none_or(|&(_, best_splits, best_cyl, _)| {
                (splits, is_cyl) < (best_splits, best_cyl)
            });
        if better {
            best_root = Some((idx, splits, is_cyl, splitter));
            if splits == 0 && !is_cyl {
                break;
            }
        }
    }
    let Some((root_idx, _, _, splitter)) = best_root else {
        return false;
    };
    let root = pieces.swap_remove(root_idx);
    let mut back = Vec::new();
    let mut front = Vec::new();

    for piece in pieces {
        let (mut has_f, mut has_b) = (false, false);
        for &v in &piece.poly {
            let d = splitter.signed_dist(v);
            if d > EPS {
                has_f = true;
            } else if d < -EPS {
                has_b = true;
            }
        }
        if has_f && !has_b {
            front.push(piece);
        } else if has_b && !has_f {
            back.push(piece);
        } else if !has_f && !has_b {
            back.push(piece);
        } else {
            let (c_p, r_p, u_p, curve_p, _) = panel_geom[piece.panel_idx];
            let n_p = r_p.cross(u_p).normalize_or_zero();
            let front_poly = clip_poly_splitter(&piece.poly, &splitter, true);
            let back_poly = clip_poly_splitter(&piece.poly, &splitter, false);

            match splitter {
                BspSplitter::Plane {
                    c: c_root,
                    n: n_root,
                } => {
                    if piece.planes.len() >= 3 {
                        return false;
                    }
                    let d0 = (c_p - c_root).dot(n_root);
                    let du = r_p.dot(n_root);
                    let dv = u_p.dot(n_root);
                    let dz = if curve_p > 1e-4 {
                        n_p.dot(n_root) * r_p.length()
                    } else {
                        0.0
                    };
                    if front_poly.len() >= 3 {
                        let mut f_planes = piece.planes.clone();
                        f_planes.push([d0, du, dv, dz]);
                        front.push(BspPiece {
                            panel_idx: piece.panel_idx,
                            planes: f_planes,
                            cyl: piece.cyl,
                            poly: front_poly,
                        });
                    }
                    if back_poly.len() >= 3 {
                        let mut b_planes = piece.planes;
                        if !b_planes.is_empty() || piece.cyl.is_some() {
                            b_planes.push([-d0 + 0.002, -du, -dv, -dz]);
                        }
                        back.push(BspPiece {
                            panel_idx: piece.panel_idx,
                            planes: b_planes,
                            cyl: piece.cyl,
                            poly: back_poly,
                        });
                    }
                }
                BspSplitter::Cylinder {
                    axis_origin,
                    e1,
                    e2,
                    radius,
                    sign,
                } => {
                    if piece.cyl.is_some() {
                        return false;
                    }
                    let p0 = c_p - axis_origin;
                    let pz = if curve_p > 1e-4 {
                        n_p * r_p.length()
                    } else {
                        Vec3::ZERO
                    };
                    let cyl_x = [p0.dot(e1), r_p.dot(e1), u_p.dot(e1), pz.dot(e1)];
                    let cyl_y = [p0.dot(e2), r_p.dot(e2), u_p.dot(e2), pz.dot(e2)];
                    if front_poly.len() >= 3 {
                        front.push(BspPiece {
                            panel_idx: piece.panel_idx,
                            planes: piece.planes.clone(),
                            cyl: Some((cyl_x, cyl_y, [radius, sign, 0.0])),
                            poly: front_poly,
                        });
                    }
                    if back_poly.len() >= 3 {
                        let b_cyl = if piece.planes.is_empty() {
                            None
                        } else {
                            Some((cyl_x, cyl_y, [radius, -sign, 0.002]))
                        };
                        back.push(BspPiece {
                            panel_idx: piece.panel_idx,
                            planes: piece.planes,
                            cyl: b_cyl,
                            poly: back_poly,
                        });
                    }
                }
            }
        }
    }

    if !build_bsp(back, eye0, eye1, panel_geom, budget, out) {
        return false;
    }
    if out.len() >= budget {
        return false;
    }
    out.push(root);
    build_bsp(front, eye0, eye1, panel_geom, budget, out)
}

/// Projects a world-space point (already in eye-local space with `-v.z > 0`) into OpenXR NDC.
fn project_local_ndc(eye: &ViewParams, v: Vec3) -> Vec2 {
    let inv_z = 1.0 / -v.z;
    let l = eye.fov.left.tan();
    let r = eye.fov.right.tan();
    let d = eye.fov.down.tan();
    let u = eye.fov.up.tan();
    Vec2::new(
        2.0 * (v.x * inv_z - l) / (r - l) - 1.0,
        2.0 * (v.y * inv_z - d) / (u - d) - 1.0,
    )
}

#[derive(Clone, Copy)]
struct ScreenBox {
    min: Vec2,
    max: Vec2,
}

impl ScreenBox {
    const EMPTY: Self = Self {
        min: Vec2::splat(f32::INFINITY),
        max: Vec2::splat(f32::NEG_INFINITY),
    };

    /// Computes the exact screen-space AABB of a 3D convex/perimeter polygon by clipping against
    /// the eye's near plane (`-z >= 0.05`) before projecting.
    fn from_poly(eye: &ViewParams, poly: &[Vec3]) -> Self {
        const NEAR: f32 = 0.05;
        let inv_rot = eye.pose.orientation.conjugate();
        let n = poly.len();
        if n == 0 {
            return Self::EMPTY;
        }
        let mut min = Vec2::splat(f32::INFINITY);
        let mut max = Vec2::splat(f32::NEG_INFINITY);
        let mut any = false;
        for i in 0..n {
            let a = inv_rot * (poly[i] - eye.pose.position);
            let b = inv_rot * (poly[(i + 1) % n] - eye.pose.position);
            let da = -a.z - NEAR;
            let db = -b.z - NEAR;
            if da >= 0.0 {
                let ndc = project_local_ndc(eye, a);
                min = min.min(ndc);
                max = max.max(ndc);
                any = true;
            }
            if (da >= 0.0) != (db >= 0.0) {
                let t = da / (da - db);
                let ndc = project_local_ndc(eye, a.lerp(b, t));
                min = min.min(ndc);
                max = max.max(ndc);
                any = true;
            }
        }
        if !any {
            return Self::EMPTY;
        }
        let pad = Vec2::splat(0.015);
        Self {
            min: min - pad,
            max: max + pad,
        }
    }

    fn overlaps(self, other: Self) -> bool {
        if self.min.x > self.max.x || other.min.x > other.max.x {
            return false;
        }
        self.min.x <= other.max.x
            && self.max.x >= other.min.x
            && self.min.y <= other.max.y
            && self.max.y >= other.min.y
    }
}

/// Quad corners in perimeter order (CCW) so polygon edge clipping is exact.
fn quad_corners(center: Vec3, right: Vec3, up: Vec3) -> [Vec3; 4] {
    [
        center - right - up,
        center + right - up,
        center + right + up,
        center - right + up,
    ]
}

/// Thin wrapper around a Vulkan OpenXR swapchain so `gfx_context.wait_idle()` runs before the
/// swapchain images are destroyed (avoiding destroying VkImages still referenced by in-flight
/// command buffers).
struct AppSwapchain {
    swapchain: ManuallyDrop<xr::Swapchain<xr::Vulkan>>,
    gfx_context: Rc<GraphicsContext>,
}

impl AppSwapchain {
    fn create(
        xr_session: &xr::Session<xr::Vulkan>,
        gfx_context: &Rc<GraphicsContext>,
        size: UVec2,
        format: i64,
    ) -> Result<Self> {
        Self::create_foveated(xr_session, gfx_context, size, format, None)
            .map(|(swapchain, _)| swapchain)
    }

    fn create_foveated(
        xr_session: &xr::Session<xr::Vulkan>,
        gfx_context: &Rc<GraphicsContext>,
        size: UVec2,
        format: i64,
        foveation: Option<&xr::FoveationProfileFB>,
    ) -> Result<(Self, bool)> {
        let (swapchain, foveated) =
            graphics::create_swapchain_foveated(xr_session, gfx_context, size, format, foveation)
                .map_err(|error| anyhow!("{error:?}"))?;
        Ok((
            Self {
                swapchain: ManuallyDrop::new(swapchain),
                gfx_context: Rc::clone(gfx_context),
            },
            foveated,
        ))
    }
}

impl Deref for AppSwapchain {
    type Target = xr::Swapchain<xr::Vulkan>;

    fn deref(&self) -> &Self::Target {
        &self.swapchain
    }
}

impl DerefMut for AppSwapchain {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.swapchain
    }
}

impl Drop for AppSwapchain {
    fn drop(&mut self) {
        self.gfx_context.wait_idle();
        // Safety: dropped once, here, and never used after.
        unsafe { ManuallyDrop::drop(&mut self.swapchain) };
    }
}

/// Decoder settings shared by every desktop stream.
struct DecoderSettings {
    force_software_decoder: bool,
    max_buffering_frames: f32,
    buffering_history_weight: f32,
    options: Vec<(String, MediacodecProperty)>,
}

/// The layers of one desktop frame, to submit after the passthrough layer in this order.
/// A promoted desktop panel submitted directly to the OpenXR compositor (flat Quad or curved
/// Cylinder) for single-resample sharpness and 0.00 ms app eye-buffer rendering.
pub enum DesktopLayer<'a> {
    Quad(xr::CompositionLayerQuad<'a, xr::Vulkan>),
    Cylinder(xr::CompositionLayerCylinderKHR<'a, xr::Vulkan>),
}

pub struct DesktopFrame<'a> {
    /// Panels drawn as geometry, with a depth buffer, so a cross shows the nearer surface.
    pub panels: Option<ProjectionLayerBuilder<'a>>,
    /// Promoted OpenXR Quad / Cylinder layers (submitted before `panels` so rays/menus draw on top).
    pub quads: Vec<DesktopLayer<'a>>,
    /// Controller rays, when there are any.
    pub overlay: Option<ProjectionLayerBuilder<'a>>,
}

struct CachedPanelLayer {
    views: [xr::View; 2],
    head_pos: Vec3,
    head_rot: balvr_common::glam::Quat,
    signature: u64,
}

enum PanelSubmit {
    None,
    Rendered,
    Cached([xr::View; 2]),
}

pub struct DesktopStreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::Vulkan>,
    gfx_context: Rc<GraphicsContext>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    format: i64,
    antialiasing: bool,
    /// A stream arriving slower than the display fades between its last two pictures.
    frame_blending: bool,
    /// When the streams that blend were last logged, and which they were.
    blend_report: (Instant, Vec<u8>),
    decoder_settings: DecoderSettings,
    /// Declared before `decoders` so in-flight GPU work finishes and pinned `DecodedFrame` leases
    /// are released before decoders tear down.
    frame_batcher: DesktopFrameBatcher,
    /// Declared before `decoder_worker`, so these drop first, then the worker finishes the
    /// drops queued on it before the context is gone.
    decoders: HashMap<u8, (VideoDecoderConfig, VideoDecoderSource)>,
    /// The config each stream's decoder has or is being built with.
    wanted_decoders: HashMap<u8, VideoDecoderConfig>,
    /// Shared with the receive callback, which feeds each stream's NALs to its decoder as far as
    /// the stream's `Feed` lets it.
    sinks: Arc<Mutex<HashMap<u8, (VideoDecoderSink, Feed)>>>,
    /// Shared with the receive callback, which records the center of each foveated frame it
    /// gives a decoder, for the copy of that frame to un-squeeze it.
    frame_centers: Arc<Mutex<HashMap<u8, FrameCenters>>>,
    /// Shared with the receive callback: when a stream's layout changes (`pending_pictures`),
    /// records `(created_at, first_idr_timestamp)` so `render` promotes the new layout on the
    /// exact IDR frame even when Android MediaCodec reuses a larger `AHardwareBuffer`.
    pending_keyframes: Arc<Mutex<HashMap<u8, (Instant, Option<Duration>)>>>,
    decoder_worker: DecoderWorker,
    pictures: HashMap<u8, StreamPicture>,
    /// A stream's picture at its new size, waiting for its first frame while the old one shows.
    pending_pictures: HashMap<u8, StreamPicture>,
    blitter: DesktopPictureBlitter,
    crt_baker: CrtBaker,
    /// Each CRT panel's picture, by panel id and eye. A panel showing both eyes the same part of
    /// its stream has only eye 0's, which both eyes show.
    crt_bakes: HashMap<(u64, usize), CrtBake>,
    crt_steps: DetailSteps<u64>,
    /// Declared before `overlay_swapchains` so Vulkan render targets and in-flight GPU work
    /// finish before `xrDestroySwapchain` destroys the underlying `VkImage`s.
    overlay: DesktopOverlayRenderer,
    #[allow(dead_code)]
    overlay_swapchains: [AppSwapchain; 2],
    /// Declared before `panel_swapchains` so GPU pipelines and image views drop before swapchains.
    panel_geometry: PanelGeometry,
    /// `load_existing = true` variant used in VR overlay mode only when no OpenXR quads are
    /// promoted so everything composites directly into `VR_PROJ` in 1 OpenXR layer.
    vr_panel_geometry: Option<PanelGeometry>,
    panel_images: [Vec<PanelSwapchainImage>; 2],
    /// Eye buffers the panels are drawn into, at the runtime's maximum view size.
    panel_swapchains: [AppSwapchain; 2],
    panel_resolution: UVec2,
    /// Declared before `quad_mask_targets` so Vulkan framebuffers/views drop before swapchains.
    quad_plane_masker: QuadPlaneMasker,
    /// Per-stream OpenXR `CompositionLayerQuad` swapchains for flat panels.
    quad_targets: HashMap<u8, QuadSwapchain>,
    /// Per-stream `(stream, piece_slot)` alpha-masked quad swapchains for N-panel BSP splits.
    quad_mask_targets: HashMap<(u8, u8), QuadMaskSwapchain>,
    /// Last logged promoted quad count so state transitions log once.
    last_promoted_quads: usize,
    /// Cached `panel_swapchains` projection layer for ATW skip-render when nothing changed.
    cached_panel_layer: Option<CachedPanelLayer>,
    /// Incremented whenever menu/watch/toast/keyboard textures are redrawn.
    ui_redraw_gen: u64,
    /// Last VR pre-encode occlusion quads sent to the PC server (in client STAGE space).
    last_vr_occlusion_quads: Vec<balvr_packets::VrOcclusionQuad>,
    /// Timestamp when `last_vr_occlusion_quads` was last transmitted.
    last_vr_occlusion_sent: Instant,
    /// Top-2 gaze-prioritized panel IDs assigned to headset OpenXR quad decoding in VR overlay mode.
    vr_headset_panel_ids: Vec<u64>,
    /// Candidate top-2 headset panel IDs awaiting gaze dwell before swapping.
    vr_pending_headset_ids: Option<(Vec<u64>, Instant)>,
    /// Panel selections currently active on the PC overlay sidecar (`DesktopSelect` sent).
    vr_sidecar_selected: HashMap<u64, StreamSourceId>,
    /// Demoted overflow panels in their brief grace period before closing their sidecar stream.
    vr_demoted_grace: HashMap<u64, Instant>,
    /// Last PC-composited VR overlay overflow panels sent to the PC server.
    last_vr_pc_overlay_panels: Vec<balvr_packets::VrPcOverlayPanel>,
    /// Timestamp when `last_vr_pc_overlay_panels` was last transmitted.
    last_vr_pc_overlay_sent: Instant,
    /// GPU time of the picture copies and the panel eye passes, logged every few seconds.
    gpu_timer: GpuPassTimer,
    panel: Arc<Mutex<DesktopPanel>>,
    /// The menu rendered into an offscreen target and drawn inside `PanelGeometry` (zero lag
    /// relative to panels, and no separate OpenXR quad or stereo ray layer needed).
    menu_picture: Option<MenuPicture>,
    /// Glanceable Wrist Watch HUD rendered into its own offscreen target (only redrawn when
    /// text/hover changes, ~1 Hz).
    watch_picture: Option<MenuPicture>,
    /// Floating Windows Toast Notification banner rendered into its own offscreen target (only
    /// redrawn when a new notification appears).
    toast_picture: Option<MenuPicture>,
    keyboard_picture: Option<KeyboardPicture>,
    input_thread: Option<JoinHandle<()>>,
    input_thread_running: Arc<RelaxedAtomic>,
    /// The refresh rate the input thread paces itself by, as `f32` bits.
    refresh_rate: Arc<AtomicU32>,
    /// True when running as an in-VR overlay host on top of a VR game session.
    overlay_mode: bool,
    /// When `overlay_mode` is true, whether Overlay Edit Mode is active (shows panels/rays and
    /// captures controller input from the VR game).
    overlay_edit_mode: Arc<std::sync::atomic::AtomicBool>,
    /// Universal BALVR Quick Menu (shared between VR Edit Mode and Desktop Mode).
    quick_menu: Arc<Mutex<QuickMenu>>,
    pending_quick_actions: Arc<Mutex<Vec<QuickMenuAction>>>,
    /// Desktop Dark Room mode (opaque dark background instead of passthrough; enables
    /// `Capture + L/R Trigger` passthrough flashlights in Desktop Mode).
    dark_room: Arc<std::sync::atomic::AtomicBool>,
    flashlights: [bool; 2],
    hand_grips: Arc<Mutex<[Option<Pose>; 2]>>,
    /// Glanceable Wrist Watch HUD state + background battery/tracker/FPS telemetry.
    wrist_watch: Arc<Mutex<WristWatch>>,
    watch_battery: Arc<Mutex<Option<(u8, bool)>>>,
    watch_trackers: Arc<Mutex<Vec<(&'static str, Option<u8>)>>>,
    watch_controllers: Arc<Mutex<[bool; 2]>>,
    live_fps: Arc<AtomicU32>,
    toast_banner: Mutex<ToastBanner>,
    last_vr_overlay_quad_count: usize,
    last_vr_overlay_had_panels_layer: bool,
    last_vr_overlay_drew_into_vr_proj: bool,
    /// Shared mirror of `last_vr_pc_overlay_panels` so `desktop_input_loop` can push grabbed
    /// panel pose updates at 270 Hz (eliminating 90-vs-90 beat-frequency drag microstutter).
    shared_pc_overlay_panels: Arc<Mutex<Vec<balvr_packets::VrPcOverlayPanel>>>,
}

impl DesktopStreamContext {
    /// `overlay_resolution` is the per-eye size of the ray layer.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        panel: Arc<Mutex<DesktopPanel>>,
        config: &DesktopStreamConfig,
        overlay_resolution: UVec2,
        panel_resolution: UVec2,
    ) -> Result<Self> {
        Self::new_inner(
            core_ctx,
            xr_session,
            gfx_ctx,
            interaction_ctx,
            panel,
            config,
            overlay_resolution,
            panel_resolution,
            false,
        )
    }

    /// Creates a lightweight in-VR overlay host that composites floating desktop panels on top of
    /// a running VR session without disturbing VR interaction sources or display refresh rate.
    #[allow(clippy::too_many_arguments)]
    pub fn new_overlay(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        panel: Arc<Mutex<DesktopPanel>>,
        overlay_resolution: UVec2,
        panel_resolution: UVec2,
        refresh_rate_hint: f32,
        enable_hdr: bool,
    ) -> Result<Self> {
        let session = balvr_session::SessionConfig::default();
        let config = DesktopStreamConfig {
            server_version: balvr_common::BALVR_VERSION.clone(),
            app: session.to_settings().app(),
            settings: session.to_desktop_settings(),
            negotiated_config: balvr_packets::DesktopNegotiatedConfig {
                refresh_rate_hint: refresh_rate_hint.min(60.0),
                game_audio_sample_rate: 48_000,
                codec: CodecType::Hevc,
                enable_hdr,
                encoding_gamma: 1.0,
                wired: true,
            },
        };
        Self::new_inner(
            core_ctx,
            xr_session,
            gfx_ctx,
            interaction_ctx,
            panel,
            &config,
            overlay_resolution,
            panel_resolution,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        panel: Arc<Mutex<DesktopPanel>>,
        config: &DesktopStreamConfig,
        overlay_resolution: UVec2,
        panel_resolution: UVec2,
        overlay_mode: bool,
    ) -> Result<Self> {
        if !overlay_mode {
            panel.lock().resync_panel_selections();
        }

        if !overlay_mode {
            // The panels need an aim, from a controller or a hand, and eye gaze. Nothing else is tracked.
            interaction_ctx
                .write()
                .select_sources(&InteractionSourcesConfig {
                    face_tracking: None,
                    eye_tracking: false,
                    body_tracking: None,
                    prefers_multimodal_input: false,
                });
        }

        let negotiated = &config.negotiated_config;
        let picture = &config.settings.picture;
        let xr_exts = xr_session.instance().exts();

        if !overlay_mode
            && xr_exts.fb_display_refresh_rate.is_some()
            && let Err(error) =
                xr_session.request_display_refresh_rate(negotiated.refresh_rate_hint)
        {
            error!("Failed to request display refresh rate: {error:?}");
        }

        let format = graphics::swapchain_format(&xr_session, negotiated.enable_hdr)
            .map_err(|error| anyhow!("{error:?}"))?;

        let platform = core_ctx.platform();
        let blitter = DesktopPictureBlitter::new(
            Rc::clone(&gfx_ctx),
            // Full-range SDR YCbCr that the driver converts as limited range. PyroWave uploads
            // full-range RGB and needs no fix.
            platform != Platform::SamsungGalaxyXR
                && !negotiated.enable_hdr
                && negotiated.codec != CodecType::Pyrowave,
            !((platform.is_pico() || platform == Platform::SamsungGalaxyXR)
                && negotiated.enable_hdr),
            negotiated.encoding_gamma,
        );

        let panel_resolution = if panel_resolution.x >= 16 && panel_resolution.y >= 16 {
            panel_resolution
        } else {
            overlay_resolution
        };
        let overlay_swapchains = [
            AppSwapchain::create(&xr_session, &gfx_ctx, overlay_resolution, format)?,
            AppSwapchain::create(&xr_session, &gfx_ctx, overlay_resolution, format)?,
        ];
        let overlay_images = |swapchain: &xr::Swapchain<xr::Vulkan>| -> Result<Vec<u64>> {
            swapchain
                .enumerate_images()
                .map_err(|error| anyhow!("{error:?}"))
        };
        // Adreno 650 (`vulkan.kona.so`) segfaults in `vkEndCommandBuffer` when combining
        // non-subsampled `D24_UNORM_S8_UINT` depth/stencil with `VK_EXT_fragment_density_map`,
        // while Pico's `XR_FB_foveation_vulkan` stays center-locked and blurs peripheral desktop
        // text. Skip swapchain FDM on Pico so every desktop monitor stays crisp wherever you look;
        // other headsets still use `XR_META_foveation_eye_tracked` when available.
        let panel_foveation = (!platform.is_pico())
            .then(|| {
                graphics::create_eye_tracked_foveation_profile(
                    &xr_session,
                    xr::FoveationLevelFB::HIGH,
                    false,
                )
            })
            .flatten();
        let (left_panels, left_foveated) = AppSwapchain::create_foveated(
            &xr_session,
            &gfx_ctx,
            panel_resolution,
            format,
            panel_foveation.as_ref(),
        )?;
        let (right_panels, right_foveated) = AppSwapchain::create_foveated(
            &xr_session,
            &gfx_ctx,
            panel_resolution,
            format,
            panel_foveation.as_ref(),
        )?;
        let panel_swapchains = [left_panels, right_panels];
        let panels_foveated = left_foveated && right_foveated;
        let panel_images = [
            graphics::enumerate_panel_swapchain_images(&panel_swapchains[0], left_foveated)
                .map_err(|error| anyhow!("{error:?}"))?,
            graphics::enumerate_panel_swapchain_images(&panel_swapchains[1], right_foveated)
                .map_err(|error| anyhow!("{error:?}"))?,
        ];
        let panel_geometry = PanelGeometry::new(Rc::clone(&gfx_ctx), format, None, false);
        let vr_panel_geometry =
            overlay_mode.then(|| PanelGeometry::new(Rc::clone(&gfx_ctx), format, None, true));
        let quad_plane_masker = QuadPlaneMasker::new(Rc::clone(&gfx_ctx), format);
        let crt_baker = CrtBaker::new(Rc::clone(&gfx_ctx));
        let frame_batcher = DesktopFrameBatcher::new(Rc::clone(&gfx_ctx));
        let gpu_timer = GpuPassTimer::new(
            Rc::clone(&gfx_ctx),
            &[TIMED_COPY, TIMED_PANELS, TIMED_MENU, TIMED_CRT],
        );
        let overlay = DesktopOverlayRenderer::new(
            Rc::clone(&gfx_ctx),
            overlay_resolution,
            [
                overlay_images(&overlay_swapchains[0])?,
                overlay_images(&overlay_swapchains[1])?,
            ],
            format,
        );
        // The keyboard's legends never change.
        overlay.set_labels(OverlaySurface::Keyboard, &desktop_keyboard::labels());

        if picture.antialiasing {
            info!("Desktop antialiasing: mipmapped panels");
        }
        if picture.frame_blending {
            info!("Desktop frame blending: slow streams fade between pictures");
        }
        if panels_foveated {
            info!(
                "Desktop panels draw at {}x{} with eye-tracked foveation",
                panel_resolution.x, panel_resolution.y
            );
        } else {
            info!(
                "Desktop panels draw at {}x{}",
                panel_resolution.x, panel_resolution.y
            );
        }

        let sinks = Arc::new(Mutex::new(HashMap::<u8, (VideoDecoderSink, Feed)>::new()));
        let frame_centers = Arc::new(Mutex::new(HashMap::<u8, FrameCenters>::new()));
        let pending_keyframes =
            Arc::new(Mutex::new(HashMap::<u8, (Instant, Option<Duration>)>::new()));
        core_ctx.set_desktop_decoder_input_callback(Box::new({
            let sinks = Arc::clone(&sinks);
            let frame_centers = Arc::clone(&frame_centers);
            let pending_keyframes = Arc::clone(&pending_keyframes);
            move |stream, timestamp, nal, key_frame, foveation_center| {
                let mut sinks = sinks.lock();
                let Some((sink, feed)) = sinks.get_mut(&stream) else {
                    return false;
                };
                // A skipped frame counts as taken: a decoder that needs a key frame asked for
                // one when it took over.
                if !feed.admit(key_frame) {
                    return true;
                }
                let submitted = sink.push_nal(timestamp, nal);
                if submitted {
                    if key_frame
                        && let Some((_, kf_ts @ None)) = pending_keyframes.lock().get_mut(&stream)
                    {
                        *kf_ts = Some(timestamp);
                    }
                    if let Some(center) = foveation_center {
                        frame_centers
                            .lock()
                            .entry(stream)
                            .or_default()
                            .push(timestamp, Vec2::from_array(center));
                    }
                }
                submitted
            }
        }));

        let stage_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::STAGE)
                .map_err(|error| anyhow!("{error:?}"))?,
        );
        let view_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::VIEW)
                .map_err(|error| anyhow!("{error:?}"))?,
        );
        let decoder_worker = DecoderWorker::new(Arc::clone(&core_ctx), !overlay_mode);

        let mut this = Self {
            core_context: core_ctx,
            xr_session,
            gfx_context: gfx_ctx,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            format,
            antialiasing: picture.antialiasing,
            frame_blending: picture.frame_blending,
            blend_report: (Instant::now(), Vec::new()),
            decoder_settings: DecoderSettings {
                force_software_decoder: picture.force_software_decoder,
                max_buffering_frames: picture.max_buffering_frames,
                buffering_history_weight: picture.buffering_history_weight,
                options: picture.mediacodec_extra_options.clone(),
            },
            frame_batcher,
            decoders: HashMap::new(),
            wanted_decoders: HashMap::new(),
            sinks,
            frame_centers,
            pending_keyframes,
            decoder_worker,
            pictures: HashMap::new(),
            pending_pictures: HashMap::new(),
            blitter,
            crt_baker,
            crt_bakes: HashMap::new(),
            crt_steps: DetailSteps::new(&CRT_STEPS),
            overlay_swapchains,
            overlay,
            panel_swapchains,
            panel_images,
            panel_resolution,
            quad_plane_masker,
            quad_targets: HashMap::new(),
            quad_mask_targets: HashMap::new(),
            last_promoted_quads: 0,
            cached_panel_layer: None,
            ui_redraw_gen: 0,
            last_vr_occlusion_quads: Vec::new(),
            last_vr_occlusion_sent: Instant::now() - Duration::from_secs(1),
            vr_headset_panel_ids: Vec::new(),
            vr_pending_headset_ids: None,
            vr_sidecar_selected: HashMap::new(),
            vr_demoted_grace: HashMap::new(),
            last_vr_pc_overlay_panels: Vec::new(),
            last_vr_pc_overlay_sent: Instant::now() - Duration::from_secs(1),
            panel_geometry,
            vr_panel_geometry,
            gpu_timer,
            panel,
            menu_picture: None,
            watch_picture: None,
            toast_picture: None,
            keyboard_picture: None,
            input_thread: None,
            input_thread_running: Arc::new(RelaxedAtomic::new(false)),
            refresh_rate: Arc::new(AtomicU32::new(negotiated.refresh_rate_hint.to_bits())),
            overlay_mode,
            overlay_edit_mode: Arc::new(std::sync::atomic::AtomicBool::new(!overlay_mode)),
            quick_menu: Arc::new(Mutex::new(QuickMenu::default())),
            pending_quick_actions: Arc::new(Mutex::new(Vec::new())),
            dark_room: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            flashlights: [false; 2],
            hand_grips: Arc::new(Mutex::new([None; 2])),
            wrist_watch: Arc::new(Mutex::new(WristWatch::default())),
            watch_battery: Arc::new(Mutex::new(None)),
            watch_trackers: Arc::new(Mutex::new(Vec::new())),
            watch_controllers: Arc::new(Mutex::new([false, false])),
            live_fps: Arc::new(AtomicU32::new(0)),
            toast_banner: Mutex::new(ToastBanner::default()),
            last_vr_overlay_quad_count: 0,
            last_vr_overlay_had_panels_layer: false,
            last_vr_overlay_drew_into_vr_proj: false,
            shared_pc_overlay_panels: Arc::new(Mutex::new(Vec::new())),
        };

        this.update_reference_space();

        Ok(this)
    }

    pub fn set_overlay_edit_mode(&mut self, active: bool) {
        if !self.overlay_mode {
            return;
        }
        self.overlay_edit_mode.store(active, Ordering::Relaxed);
        crate::capture_button::set_overlay_input_captured(active);
        if active {
            self.open_quick_menu();
        } else {
            self.close_quick_menu();
            self.panel.lock().close_menu();
        }
        let stream_active = active || self.panel.lock().has_pinned_panels();
        self.core_context.send_desktop_overlay_active(stream_active);
        if !stream_active {
            if !self.last_vr_occlusion_quads.is_empty() {
                self.last_vr_occlusion_quads.clear();
                self.last_vr_occlusion_sent = Instant::now();
                self.core_context.send_vr_occlusion_mask(Vec::new());
            }
            if !self.last_vr_pc_overlay_panels.is_empty() {
                self.last_vr_pc_overlay_panels.clear();
                self.shared_pc_overlay_panels.lock().clear();
                self.last_vr_pc_overlay_sent = Instant::now();
                self.core_context.send_vr_pc_overlay_panels(Vec::new());
            }
            self.vr_headset_panel_ids.clear();
            self.vr_pending_headset_ids = None;
            self.vr_sidecar_selected.clear();
            self.vr_demoted_grace.clear();
        }
        info!(
            "VR overlay edit mode: {} (stream active: {})",
            if active { "ON" } else { "OFF" },
            stream_active
        );
    }

    /// Sends the inset opaque stationary panel quads to the PC server so `composite.comp` can
    /// solid-black-fill VR game pixels behind them before grain/FFR/HEVC/PyroWave.
    /// Excludes any panel in `pc_composited_ids` so demoted/promoting PC-composited panels are
    /// never blacked out underneath before handoff completes.
    fn sync_vr_occlusion_mask(
        &mut self,
        pictures: &[PanelPicture],
        eye_views: &[ViewParams; 2],
        pc_composited_ids: &[u64],
    ) {
        const OCCLUSION_MARGIN_RAD: f32 = 2.5_f32.to_radians();
        const OCCLUSION_MIN_INSET_M: f32 = 0.02;
        const OCCLUSION_MIN_WIDTH_M: f32 = 0.08;
        const OCCLUSION_MIN_HEIGHT_M: f32 = 0.06;
        const MAX_OCCLUSION_QUADS: usize = 4;

        let head_pos = (eye_views[0].pose.position + eye_views[1].pose.position) * 0.5;
        let margin_tan = OCCLUSION_MARGIN_RAD.tan();
        let mut candidates: Vec<(f32, balvr_packets::VrOcclusionQuad)> = Vec::new();

        for p in pictures {
            if !p.in_view || !p.stationary || p.opacity < 0.999 || pc_composited_ids.contains(&p.id)
            {
                continue;
            }
            if !self.pictures.get(&p.stream).is_some_and(|pic| pic.ready) {
                continue;
            }
            let dist = (p.pose.position - head_pos).length().max(0.25);
            let inset = (dist * margin_tan).max(OCCLUSION_MIN_INSET_M);
            let (w, h) = if p.curve > 1e-3 {
                let radius = p.width_m / (2.0 * p.curve);
                let chord_w = 2.0 * radius * p.curve.sin();
                let sagitta = radius * (1.0 - p.curve.cos());
                (
                    chord_w - 2.0 * (inset + sagitta),
                    p.height_m - 2.0 * inset - sagitta,
                )
            } else {
                (p.width_m - 2.0 * inset, p.height_m - 2.0 * inset)
            };
            if w < OCCLUSION_MIN_WIDTH_M || h < OCCLUSION_MIN_HEIGHT_M {
                continue;
            }
            let score = (w * h) / (dist * dist);
            candidates.push((
                score,
                balvr_packets::VrOcclusionQuad {
                    position: p.pose.position.to_array(),
                    orientation: p.pose.orientation.normalize().to_array(),
                    size: [w, h],
                },
            ));
        }

        candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
        candidates.truncate(MAX_OCCLUSION_QUADS);
        let quads: Vec<balvr_packets::VrOcclusionQuad> =
            candidates.into_iter().map(|(_, q)| q).collect();

        let count_changed = quads.len() != self.last_vr_occlusion_quads.len();
        let pose_changed = !count_changed
            && quads
                .iter()
                .zip(self.last_vr_occlusion_quads.iter())
                .any(|(a, b)| {
                    let dp =
                        Vec3::from_array(a.position).distance_squared(Vec3::from_array(b.position));
                    let ds = (a.size[0] - b.size[0])
                        .abs()
                        .max((a.size[1] - b.size[1]).abs());
                    let dq = balvr_common::glam::Quat::from_array(a.orientation)
                        .dot(balvr_common::glam::Quat::from_array(b.orientation))
                        .abs();
                    dp > 0.005 * 0.005 || ds > 0.005 || dq < 0.9999
                });

        let should_send = count_changed
            || (pose_changed
                && self.last_vr_occlusion_sent.elapsed() >= Duration::from_millis(100));
        if should_send {
            self.last_vr_occlusion_quads = quads.clone();
            self.last_vr_occlusion_sent = Instant::now();
            self.core_context.send_vr_occlusion_mask(quads);
        }
    }

    /// Hybrid PC-Composited Overflow manager for VR overlay mode:
    /// - Keeps the top `MAX_VR_PROMOTED_QUADS` (2) gaze-nearest panels on the headset as native
    ///   OpenXR quads (with 8 deg angular hysteresis so glancing across seams never thrashes).
    /// - Routes overflow panels (#3..N) directly to PC-side Vulkan compositing (`VrPcOverlayPanels`)
    ///   with zero extra headset MediaCodec decoders or OpenXR layers.
    /// - Zero-blink handoff: newly promoted panels remain PC-composited until their headset stream
    ///   decodes its first keyframe (`ready == true`), and demoted panels wait briefly before
    ///   closing their sidecar stream so PC compositing is already live.
    ///
    /// Returns `(pc_owned_ids, pc_composited_ids)`:
    /// - `pc_owned_ids`: panels currently hidden from headset quad/geometry rendering.
    /// - `pc_composited_ids`: ALL panels currently sent in `VrPcOverlayPanels` (including demoted
    ///   panels still in their overlap grace window), which must be excluded from
    ///   `sync_vr_occlusion_mask` so the PC never blacks out a panel it is compositing.
    fn sync_vr_pc_overlay_panels(
        &mut self,
        all_panels: &[crate::desktop_panel::VrPanelDescriptor],
        pinned_only: bool,
        eye_views: &[ViewParams; 2],
    ) -> (Vec<u64>, Vec<u64>) {
        const HYSTERESIS_RAD: f32 = 12.0_f32.to_radians();
        const GAZE_SWAP_DWELL_MS: u64 = 200;
        const DEMOTE_HIDE_HEADSET_MS: u64 = 200;
        const DEMOTE_CLOSE_SIDECAR_MS: u64 = 350;
        const MAX_PC_OVERLAY_PANELS: usize = 8;
        /// Route ALL VR overlay panels to PC-side Vulkan compositing (0 headset desktop decoders),
        /// relying on the 512x512 4:4:4 PyroWave per-eye OpenXR Quads for foveal sharpness.
        const PURE_PC_VR_OVERLAY: bool = true;

        let now = Instant::now();
        let head_pos = (eye_views[0].pose.position + eye_views[1].pose.position) * 0.5;
        let head_rot = eye_views[0]
            .pose
            .orientation
            .slerp(eye_views[1].pose.orientation, 0.5)
            .normalize();
        let head_fwd = head_rot * -Vec3::Z;

        // Visible panels in current VR overlay mode (all panels in Edit Mode, pinned only in gameplay).
        let visible: Vec<&crate::desktop_panel::VrPanelDescriptor> = all_panels
            .iter()
            .filter(|p| !pinned_only || p.pinned)
            .collect();
        let visible_ids: Vec<u64> = visible.iter().map(|p| p.id).collect();

        // Pick candidate headset panels (up to `MAX_VR_PROMOTED_QUADS`) using an exact 3D
        // surface-overlap DAG + upward-closed SCC admission:
        // - Inside Plane 0 (PC-composited), a per-pixel R32F Z-buffer resolves all intersections.
        // - Inside Plane 1/2 (Headset), BSP / hardware Z-buffer resolves all intersections.
        // - Between Plane 0 and Plane 1/2, OpenXR always draws Headset ON TOP of PC; therefore the
        //   Headset set MUST be an upward-closed prefix of the screen-overlap depth DAG (no PC
        //   panel may ever sit in front of or intersect a Headset panel).
        let mut candidate_ids: Vec<u64> = Vec::with_capacity(MAX_VR_PROMOTED_QUADS);
        if PURE_PC_VR_OVERLAY {
            // Leave `candidate_ids` empty so every visible panel is PC-composited.
        } else if visible.len() <= MAX_VR_PROMOTED_QUADS {
            for p in &visible {
                candidate_ids.push(p.id);
            }
        } else {
            let n = visible.len();
            let eye0 = eye_views[0].pose.position;
            let eye1 = eye_views[1].pose.position;

            struct PanelSurf {
                poly: Vec<Vec3>,
                boxes: [ScreenBox; 2],
                splitter: Option<BspSplitter>,
            }
            let surfs: Vec<PanelSurf> = visible
                .iter()
                .map(|p| {
                    let orient = p.pose.orientation.normalize();
                    let right = orient * Vec3::X * (p.width_m * 0.5);
                    let up = orient * Vec3::Y * (p.height_m * 0.5);
                    let poly = panel_surface_points(p.pose.position, right, up, p.curve);
                    let boxes = [
                        ScreenBox::from_poly(&eye_views[0], &poly),
                        ScreenBox::from_poly(&eye_views[1], &poly),
                    ];
                    let mut normal = right.cross(up).normalize_or_zero();
                    let splitter = if normal.length_squared() < 1e-6 {
                        None
                    } else if p.curve <= 1e-4 {
                        let e0 = (eye0 - p.pose.position).dot(normal);
                        let e1 = (eye1 - p.pose.position).dot(normal);
                        if e0.abs() < 0.015 || e1.abs() < 0.015 || e0 * e1 <= 0.0 {
                            None
                        } else {
                            if e0 < 0.0 {
                                normal = -normal;
                            }
                            Some(BspSplitter::Plane {
                                c: p.pose.position,
                                n: normal,
                            })
                        }
                    } else {
                        let radius = right.length() / p.curve;
                        let axis_origin = p.pose.position + normal * radius;
                        let axis_dir = up.normalize_or_zero();
                        let e1_vec = normal;
                        let e2_vec = axis_dir.cross(e1_vec).normalize_or_zero();
                        if e2_vec.length_squared() < 1e-6 {
                            None
                        } else {
                            let raw = |pt: Vec3| {
                                let rel = pt - axis_origin;
                                let qx = rel.dot(e1_vec);
                                let qy = rel.dot(e2_vec);
                                radius - (qx * qx + qy * qy).sqrt()
                            };
                            let d0 = raw(eye0);
                            let d1 = raw(eye1);
                            if d0.abs() < 0.015 || d1.abs() < 0.015 || d0 * d1 <= 0.0 {
                                None
                            } else {
                                Some(BspSplitter::Cylinder {
                                    axis_origin,
                                    e1: e1_vec,
                                    e2: e2_vec,
                                    radius,
                                    sign: if d0 > 0.0 { 1.0 } else { -1.0 },
                                })
                            }
                        }
                    };
                    PanelSurf {
                        poly,
                        boxes,
                        splitter,
                    }
                })
                .collect();

            // Directed "requires" adjacency: `requires[i]` contains `j` iff `j` overlaps `i` on
            // screen and is in front of OR intersects `i` (so promoting `i` to Headset requires `j`
            // to also be on Headset). Intersecting pairs get bidirectional edges (atomic SCC).
            const DEPTH_EPS: f32 = 0.002;
            let mut requires: Vec<Vec<usize>> = vec![Vec::new(); n];
            for i in 0..n {
                for j in (i + 1)..n {
                    let overlaps = surfs[i].boxes[0].overlaps(surfs[j].boxes[0])
                        || surfs[i].boxes[1].overlaps(surfs[j].boxes[1]);
                    if !overlaps {
                        continue;
                    }
                    let classify = |s: &Option<BspSplitter>, poly: &[Vec3]| -> (bool, bool) {
                        let Some(sp) = s else {
                            return (true, true);
                        };
                        let (mut has_front, mut has_back) = (false, false);
                        for &pt in poly {
                            let d = sp.signed_dist(pt);
                            if d > DEPTH_EPS {
                                has_front = true;
                            } else if d < -DEPTH_EPS {
                                has_back = true;
                            }
                        }
                        (has_front, has_back)
                    };
                    // `j` relative to `i`'s surface, and `i` relative to `j`'s surface.
                    let (j_front_of_i, j_back_of_i) = classify(&surfs[i].splitter, &surfs[j].poly);
                    let (i_front_of_j, i_back_of_j) = classify(&surfs[j].splitter, &surfs[i].poly);

                    let i_strictly_in_front =
                        (!j_front_of_i && j_back_of_i) || (i_front_of_j && !i_back_of_j);
                    let j_strictly_in_front =
                        (!i_front_of_j && i_back_of_j) || (j_front_of_i && !j_back_of_i);

                    if i_strictly_in_front && !j_strictly_in_front {
                        // `i` is strictly in front of `j` => promoting `j` requires `i`.
                        requires[j].push(i);
                    } else if j_strictly_in_front && !i_strictly_in_front {
                        // `j` is strictly in front of `i` => promoting `i` requires `j`.
                        requires[i].push(j);
                    } else {
                        // Intersecting or eye-straddling => atomic coupled cluster!
                        requires[i].push(j);
                        requires[j].push(i);
                    }
                }
            }

            // Gaze-priority ordering: a panel currently grabbed by the user always gets top
            // priority so dragging in open space stays 90 Hz / 0 ms on the headset without
            // demoting mid-drag, followed by in-view gaze proximity with hysteresis.
            let mut scored: Vec<(bool, bool, f32, usize)> = visible
                .iter()
                .enumerate()
                .map(|(idx, p)| {
                    let base_angle = p.gaze_angle.unwrap_or_else(|| {
                        let to_panel = (p.pose.position - head_pos).normalize_or_zero();
                        head_fwd.dot(to_panel).clamp(-1.0, 1.0).acos()
                    });
                    let bonus = if self.vr_headset_panel_ids.contains(&p.id) {
                        HYSTERESIS_RAD
                    } else {
                        0.0
                    };
                    (!p.grabbed, !p.in_view, (base_angle - bonus).max(0.0), idx)
                })
                .collect();
            scored.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.total_cmp(&b.2))
                    .then_with(|| visible[a.3].id.cmp(&visible[b.3].id))
            });

            // Greedily admit upward-closed sets into `MAX_VR_PROMOTED_QUADS`.
            // Exception for actively grabbed/dragged panels: allow the grabbed panel's upward
            // closure (up to 3 panels) onto the headset so dragging a panel through an
            // intersecting pair renders via `PanelGeometry` (hardware Z-buffer) at 90 Hz / 0 ms
            // hand latency instead of demoting mid-drag to PC compositing! Capping at 3 (plus
            // immediate eviction of demoted decoders below) keeps total Qualcomm Venus VPU
            // sessions safely below the hardware limit alongside the 2 stereo VR eye decoders.
            const MAX_GRABBED_HEADSET_CLUSTER: usize = 3;
            let mut chosen_idx: Vec<usize> = Vec::with_capacity(MAX_GRABBED_HEADSET_CLUSTER);
            for &(_, _, _, start) in &scored {
                let is_grabbed = visible[start].grabbed;
                let budget = if is_grabbed {
                    MAX_GRABBED_HEADSET_CLUSTER
                } else {
                    MAX_VR_PROMOTED_QUADS
                };
                if chosen_idx.len() >= budget {
                    if !is_grabbed {
                        break;
                    }
                    continue;
                }
                if chosen_idx.contains(&start) {
                    continue;
                }
                let mut closure: Vec<usize> = Vec::new();
                let mut stack = vec![start];
                while let Some(u) = stack.pop() {
                    if chosen_idx.contains(&u) || closure.contains(&u) {
                        continue;
                    }
                    closure.push(u);
                    if chosen_idx.len() + closure.len() > budget {
                        break;
                    }
                    for &v in &requires[u] {
                        if !chosen_idx.contains(&v) && !closure.contains(&v) {
                            stack.push(v);
                        }
                    }
                }
                if chosen_idx.len() + closure.len() <= budget {
                    chosen_idx.extend(closure);
                }
            }
            for idx in chosen_idx {
                candidate_ids.push(visible[idx].id);
            }
            // If the currently active headset set violates the upward-closed depth invariant
            // (e.g., head movement caused a PC panel to cross in front of or intersect a headset
            // panel), swap immediately instead of waiting for gaze dwell.
            let invariant_violated = self.vr_headset_panel_ids.iter().any(|&h_id| {
                visible.iter().position(|p| p.id == h_id).is_some_and(|u| {
                    requires[u]
                        .iter()
                        .any(|&v| !self.vr_headset_panel_ids.contains(&visible[v].id))
                })
            });
            if invariant_violated {
                self.vr_pending_headset_ids = None;
                self.vr_headset_panel_ids = candidate_ids.clone();
            }
        }
        candidate_ids.sort_unstable();

        // Drop any current headset panels that were deleted/unpinned; fill empty slots immediately,
        // otherwise require `GAZE_SWAP_DWELL_MS` of steady gaze before swapping panels so quick
        // head sweeps across 3-4+ panels never thrash encoders or flicker.
        self.vr_headset_panel_ids
            .retain(|id| visible_ids.contains(id));
        self.vr_headset_panel_ids.sort_unstable();

        let grabbed_wants_promote = visible.iter().any(|p| {
            p.grabbed && candidate_ids.contains(&p.id) && !self.vr_headset_panel_ids.contains(&p.id)
        });
        let immediate = PURE_PC_VR_OVERLAY
            || self.vr_headset_panel_ids.len() < candidate_ids.len()
            || visible.len() <= MAX_VR_PROMOTED_QUADS
            || grabbed_wants_promote;
        if candidate_ids == self.vr_headset_panel_ids {
            self.vr_pending_headset_ids = None;
        } else if immediate {
            self.vr_headset_panel_ids = candidate_ids;
            self.vr_pending_headset_ids = None;
        } else {
            let dwell_elapsed = match &self.vr_pending_headset_ids {
                Some((pending, since)) if *pending == candidate_ids => {
                    now.saturating_duration_since(*since)
                        >= Duration::from_millis(GAZE_SWAP_DWELL_MS)
                }
                _ => {
                    self.vr_pending_headset_ids = Some((candidate_ids.clone(), now));
                    false
                }
            };
            if dwell_elapsed {
                self.vr_headset_panel_ids = candidate_ids;
                self.vr_pending_headset_ids = None;
            }
        }
        let desired_headset_ids = self.vr_headset_panel_ids.clone();

        // Close sidecar streams for panels that were deleted or hidden (not in `visible`).
        let gone_ids: Vec<u64> = self
            .vr_sidecar_selected
            .keys()
            .copied()
            .filter(|id| !visible_ids.contains(id))
            .collect();
        for id in gone_ids {
            self.vr_sidecar_selected.remove(&id);
            self.vr_demoted_grace.remove(&id);
            self.core_context.send_desktop_close_panel(id);
        }

        // Enforce a hard ceiling of 3 concurrent desktop decoders on the headset (alongside the
        // 2 VR eye decoders) so rapid dragging/swapping never exhausts Qualcomm Venus VPU.
        // Only evict oldest demoted panels when adding newly promoted panels would *exceed* the
        // ceiling — using `>=` here previously evicted a just-demoted panel on the very next frame
        // (11 ms later), bypassing `DEMOTE_HIDE_HEADSET_MS` and causing a 30-50 ms invisible blink!
        const MAX_CONCURRENT_OVERLAY_DECODERS: usize = 3;
        let new_promotions = visible
            .iter()
            .filter(|p| {
                desired_headset_ids.contains(&p.id) && !self.vr_sidecar_selected.contains_key(&p.id)
            })
            .count();
        while self.vr_sidecar_selected.len() + new_promotions > MAX_CONCURRENT_OVERLAY_DECODERS {
            let Some((&oldest_id, _)) = self
                .vr_demoted_grace
                .iter()
                .min_by_key(|(_, since)| **since)
            else {
                break;
            };
            self.vr_sidecar_selected.remove(&oldest_id);
            self.vr_demoted_grace.remove(&oldest_id);
            self.core_context.send_desktop_close_panel(oldest_id);
        }

        // Reconcile sidecar `DesktopSelect` / `DesktopClosePanel` and build PC-composited overflow list.
        let mut pc_panels: Vec<balvr_packets::VrPcOverlayPanel> = Vec::new();
        let mut pc_owned_ids: Vec<u64> = Vec::new();
        let mut pc_composited_ids: Vec<u64> = Vec::new();

        for p in &visible {
            let is_desired_headset = desired_headset_ids.contains(&p.id);
            let headset_ready = p
                .stream
                .is_some_and(|s| self.pictures.get(&s).is_some_and(|pic| pic.ready));

            if is_desired_headset {
                self.vr_demoted_grace.remove(&p.id);
                if self.vr_sidecar_selected.get(&p.id) != Some(&p.source) {
                    self.core_context
                        .send_desktop_select(balvr_packets::DesktopSelect {
                            panel: p.id,
                            source: p.source,
                        });
                    self.vr_sidecar_selected.insert(p.id, p.source);
                }
                if !headset_ready && pc_panels.len() < MAX_PC_OVERLAY_PANELS {
                    // Zero-blink promotion handoff: keep PC-compositing until first keyframe decodes!
                    pc_panels.push(balvr_packets::VrPcOverlayPanel {
                        panel_id: p.id,
                        source: p.source,
                        position: p.pose.position.to_array(),
                        orientation: p.pose.orientation.normalize().to_array(),
                        size: [p.width_m, p.height_m],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        opacity: p.opacity,
                        curve: p.curve,
                    });
                    pc_composited_ids.push(p.id);
                    pc_owned_ids.push(p.id);
                }
            } else {
                // Overflow panel (#3..N): route to PC GPU compositing.
                if pc_panels.len() < MAX_PC_OVERLAY_PANELS {
                    pc_panels.push(balvr_packets::VrPcOverlayPanel {
                        panel_id: p.id,
                        source: p.source,
                        position: p.pose.position.to_array(),
                        orientation: p.pose.orientation.normalize().to_array(),
                        size: [p.width_m, p.height_m],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        opacity: p.opacity,
                        curve: p.curve,
                    });
                    pc_composited_ids.push(p.id);
                }
                if self.vr_sidecar_selected.contains_key(&p.id) {
                    let demoted_at = *self.vr_demoted_grace.entry(p.id).or_insert(now);
                    let elapsed = now.saturating_duration_since(demoted_at);
                    // For a moving/grabbed panel, hide the headset copy after one PC round-trip
                    // (~55 ms) so it neither blinks invisible nor leaves a long trailing PC ghost.
                    let hide_ms = if p.grabbed {
                        55
                    } else {
                        DEMOTE_HIDE_HEADSET_MS
                    };
                    if elapsed >= Duration::from_millis(hide_ms) {
                        pc_owned_ids.push(p.id);
                    }
                    if elapsed >= Duration::from_millis(DEMOTE_CLOSE_SIDECAR_MS) {
                        self.vr_sidecar_selected.remove(&p.id);
                        self.vr_demoted_grace.remove(&p.id);
                        self.core_context.send_desktop_close_panel(p.id);
                    }
                } else {
                    pc_owned_ids.push(p.id);
                }
            }
        }

        let membership_changed = pc_panels.len() != self.last_vr_pc_overlay_panels.len()
            || pc_panels
                .iter()
                .zip(self.last_vr_pc_overlay_panels.iter())
                .any(|(a, b)| a.panel_id != b.panel_id || a.source != b.source);
        let any_pc_grabbed = visible
            .iter()
            .any(|p| p.grabbed && pc_composited_ids.contains(&p.id));
        let pose_threshold = if any_pc_grabbed {
            0.0005 * 0.0005
        } else {
            0.002 * 0.002
        };
        let pose_changed = !membership_changed
            && pc_panels
                .iter()
                .zip(self.last_vr_pc_overlay_panels.iter())
                .any(|(a, b)| {
                    let dp =
                        Vec3::from_array(a.position).distance_squared(Vec3::from_array(b.position));
                    let ds = (a.size[0] - b.size[0])
                        .abs()
                        .max((a.size[1] - b.size[1]).abs());
                    let dq = balvr_common::glam::Quat::from_array(a.orientation)
                        .dot(balvr_common::glam::Quat::from_array(b.orientation))
                        .abs();
                    let da = (a.opacity - b.opacity).abs();
                    let dc = (a.curve - b.curve).abs();
                    dp > pose_threshold || ds > 0.002 || dq < 0.99995 || da > 0.01 || dc > 0.002
                });

        // Send membership changes immediately; pose updates for grabbed panels are pushed at
        // 270 Hz directly from `desktop_input_loop`, while passive drift throttles to 30 Hz.
        let should_send = membership_changed
            || (pose_changed
                && !any_pc_grabbed
                && self.last_vr_pc_overlay_sent.elapsed() >= Duration::from_millis(33));
        if should_send {
            if membership_changed {
                info!(
                    "VR overlay hybrid: {} headset panel(s), {} PC-composited overflow panel(s)",
                    desired_headset_ids.len(),
                    pc_panels.len()
                );
            }
            self.last_vr_pc_overlay_panels = pc_panels.clone();
            *self.shared_pc_overlay_panels.lock() = pc_panels.clone();
            self.last_vr_pc_overlay_sent = now;
            self.core_context.send_vr_pc_overlay_panels(pc_panels);
        }

        (pc_owned_ids, pc_composited_ids)
    }

    pub fn is_overlay_edit_mode(&self) -> bool {
        self.overlay_edit_mode.load(Ordering::Relaxed)
    }

    /// True when the VR overlay has anything to draw (Edit Mode, pinned panels, Wrist Watch, or
    /// an active Windows Toast Notification).
    pub fn should_render_overlay(&self) -> bool {
        let incoming = self.core_context.drain_notifications();
        if !incoming.is_empty() {
            let mut banner = self.toast_banner.lock();
            for notif in incoming {
                banner.push(notif);
            }
        }
        self.is_overlay_edit_mode()
            || self.panel.lock().has_pinned_panels()
            || self.wrist_watch.lock().is_visible()
            || self.toast_banner.lock().is_visible()
    }

    /// True when the VR overlay is not drawing UI elements or translucent/unpromoted panels into
    /// `VR_PROJ` and its OpenXR layer count leaves room for the 2 per-eye foveal inset quads
    /// within Pico 4's 4-layer budget (`VR_PROJ + 2 inset quads + <=1 panel`).
    pub fn allows_standalone_foveal_inset_quads(&self) -> bool {
        if !self.should_render_overlay() {
            return true;
        }
        !self.is_overlay_edit_mode()
            && !self.wrist_watch.lock().is_visible()
            && !self.toast_banner.lock().is_visible()
            && !self.last_vr_overlay_had_panels_layer
            && !self.last_vr_overlay_drew_into_vr_proj
            && self.last_vr_overlay_quad_count <= 1
    }

    pub fn set_live_fps(&self, fps: u32) {
        self.live_fps.store(fps, Ordering::Relaxed);
    }

    pub fn dark_room(&self) -> bool {
        self.dark_room.load(Ordering::Relaxed)
    }

    pub fn toggle_dark_room(&mut self) -> bool {
        let next = !self.dark_room();
        self.dark_room.store(next, Ordering::Relaxed);
        if !next {
            self.flashlights = [false; 2];
        }
        info!(
            "Desktop environment: {}",
            if next { "Dark Room" } else { "Passthrough" }
        );
        next
    }

    pub fn toggle_flashlight(&mut self, right: bool) -> bool {
        let idx = usize::from(right);
        self.flashlights[idx] = !self.flashlights[idx];
        self.flashlights[idx]
    }

    pub fn set_flashlight(&mut self, right: bool, enabled: bool) {
        self.flashlights[usize::from(right)] = enabled;
    }

    pub fn wants_passthrough_layer(&self) -> bool {
        !self.dark_room() || self.flashlights[0] || self.flashlights[1]
    }

    pub fn open_quick_menu(&mut self) {
        let head = {
            let mut panel = self.panel.lock();
            panel.close_menu();
            panel.head_pose()
        };
        self.quick_menu.lock().open(head);
    }

    pub fn close_quick_menu(&mut self) {
        self.quick_menu.lock().close();
    }

    pub fn drain_quick_actions(&self) -> Vec<QuickMenuAction> {
        std::mem::take(&mut *self.pending_quick_actions.lock())
    }

    /// Context-sensitive Capture tap while VR Overlay Edit Mode is active:
    /// - If a panel menu is open, close it;
    /// - If a controller ray is aimed at a panel, close Quick Menu and open that panel's menu;
    /// - If the Quick Menu is open (aiming at empty space), close it and exit Edit Mode;
    /// - Otherwise, open the Quick Menu.
    pub fn on_overlay_capture_tap(&mut self) {
        let (menu_open, aimed_at_panel, head) = {
            let panel = self.panel.lock();
            (
                panel.menu_open(),
                panel.aim_markers().iter().flatten().any(|ray| ray.hit),
                panel.head_pose(),
            )
        };
        if menu_open {
            self.panel.lock().close_menu();
        } else if aimed_at_panel {
            self.quick_menu.lock().close();
            self.panel.lock().toggle_menu();
        } else if self.quick_menu.lock().is_open() {
            self.set_overlay_edit_mode(false);
        } else {
            self.quick_menu.lock().open(head);
        }
    }

    /// Context-sensitive Capture tap in Desktop Mode:
    /// - If a panel menu is open, close it;
    /// - If aimed at a panel, close Quick Menu and open that panel's menu;
    /// - Otherwise toggle the Universal BALVR Quick Menu.
    pub fn on_capture_tap(&mut self) {
        let (menu_open, aimed_at_panel, head) = {
            let panel = self.panel.lock();
            (
                panel.menu_open(),
                panel.aim_markers().iter().flatten().any(|ray| ray.hit),
                panel.head_pose(),
            )
        };
        if menu_open {
            self.panel.lock().close_menu();
        } else if aimed_at_panel {
            self.quick_menu.lock().close();
            self.panel.lock().toggle_menu();
        } else {
            let mut qm = self.quick_menu.lock();
            if qm.is_open() {
                qm.close();
            } else {
                qm.open(head);
            }
        }
    }

    /// Capture button held with the right trigger: shows or hides the virtual keyboard.
    pub fn on_capture_trigger(&self) {
        self.panel.lock().toggle_keyboard();
    }

    pub fn update_reference_space(&mut self) {
        let stage_reference_space =
            match interaction::get_reference_space(&self.xr_session, xr::ReferenceSpaceType::STAGE)
            {
                Ok(space) => Arc::new(space),
                Err(error) => {
                    error!("Failed to recreate the stage reference space: {error:?}");
                    return;
                }
            };
        let view_reference_space = match interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::VIEW,
        ) {
            Ok(space) => Arc::new(space),
            Err(error) => {
                error!("Failed to recreate the view reference space: {error:?}");
                return;
            }
        };

        self.stop_input_thread();
        // A thread that missed the timeout keeps the old flag, which stays false.
        self.input_thread_running = Arc::new(RelaxedAtomic::new(true));
        self.stage_reference_space = stage_reference_space;
        self.view_reference_space = view_reference_space;
        self.cached_panel_layer = None;

        self.input_thread = Some(thread::spawn({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = Arc::clone(&self.refresh_rate);
            let running = Arc::clone(&self.input_thread_running);
            let panel = Arc::clone(&self.panel);
            let overlay_mode = self.overlay_mode;
            let overlay_edit_mode = Arc::clone(&self.overlay_edit_mode);
            let quick_menu = Arc::clone(&self.quick_menu);
            let pending_quick_actions = Arc::clone(&self.pending_quick_actions);
            let dark_room = Arc::clone(&self.dark_room);
            let hand_grips = Arc::clone(&self.hand_grips);
            let wrist_watch = Arc::clone(&self.wrist_watch);
            let watch_battery = Arc::clone(&self.watch_battery);
            let watch_trackers = Arc::clone(&self.watch_trackers);
            let watch_controllers = Arc::clone(&self.watch_controllers);
            let shared_pc_overlay_panels = Arc::clone(&self.shared_pc_overlay_panels);
            move || {
                // Only elevate thread priority in standalone Desktop Mode; in VR overlay mode,
                // never contend with the VR stream's 270-360 Hz tracking thread.
                if !overlay_mode {
                    balvr_client_core::raise_input_thread_priority();
                }
                desktop_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                    panel,
                    overlay_mode,
                    overlay_edit_mode,
                    quick_menu,
                    pending_quick_actions,
                    dark_room,
                    hand_grips,
                    wrist_watch,
                    watch_battery,
                    watch_trackers,
                    watch_controllers,
                    shared_pc_overlay_panels,
                )
            }
        }));
    }

    fn stop_input_thread(&mut self) {
        self.input_thread_running.set(false);
        if let Some(thread) = self.input_thread.take() {
            balvr_common::join_or_detach(thread, Duration::from_millis(500), "desktop input");
        }
    }

    /// Moves the display and the input polling to a new refresh rate.
    pub fn set_refresh_rate(&mut self, refresh_rate: f32) {
        if !crate::stream::valid_refresh_rate(refresh_rate) {
            error!("Ignoring invalid refresh rate {refresh_rate}");
            return;
        }

        self.refresh_rate
            .store(refresh_rate.to_bits(), Ordering::Relaxed);

        if self
            .xr_session
            .instance()
            .exts()
            .fb_display_refresh_rate
            .is_some()
            && let Err(error) = self.xr_session.request_display_refresh_rate(refresh_rate)
        {
            error!("Failed to request display refresh rate {refresh_rate}: {error:?}");
        }
    }

    /// Follows the PC's stream set: a picture per stream at its picture size, and no decoders
    /// for streams that are gone. A stream that changes size, foveation or the views its frames
    /// hold keeps showing its old picture until a frame of the new layout arrives, so the panel
    /// neither blanks nor shows a stretched frame.
    pub fn set_streams(&mut self, streams: DesktopStreams) {
        let sizes = streams
            .streams
            .iter()
            .filter(|info| info.width > 0 && info.height > 0)
            .map(|info| {
                let size = UVec2::new(info.width, info.height);
                // Views only change how foveated frames are tiled; an unsqueezed frame is the
                // picture whatever its views.
                let views = if info.foveation.is_some() {
                    UVec2::new(info.views[0].into(), info.views[1].into()).max(UVec2::ONE)
                } else {
                    UVec2::ONE
                };
                (info.stream, (size, info.foveation, views))
            })
            .collect::<HashMap<_, _>>();
        type Layout = (UVec2, Option<BalvrFoveatedEncodingParams>, UVec2);
        let is_layout = |picture: &StreamPicture, &(size, foveation, views): &Layout| {
            picture.size == size && picture.foveation == foveation && picture.views == views
        };

        self.pictures.retain(|stream, _| sizes.contains_key(stream));
        self.pending_pictures.retain(|stream, picture| {
            sizes
                .get(stream)
                .is_some_and(|layout| is_layout(picture, layout))
        });
        self.wanted_decoders
            .retain(|stream, _| sizes.contains_key(stream));
        let gone = self
            .decoders
            .keys()
            .filter(|stream| !sizes.contains_key(stream))
            .copied()
            .collect::<Vec<_>>();
        for stream in gone {
            if let Some((_, source)) = self.decoders.remove(&stream) {
                self.decoder_worker.retire(source);
            }
        }
        self.sinks
            .lock()
            .retain(|stream, _| sizes.contains_key(stream));
        self.frame_centers
            .lock()
            .retain(|stream, _| sizes.contains_key(stream));
        self.pending_keyframes
            .lock()
            .retain(|stream, _| self.pending_pictures.contains_key(stream));

        for (&stream, layout) in &sizes {
            if self
                .pictures
                .get(&stream)
                .is_some_and(|shown| is_layout(shown, layout))
            {
                self.pending_pictures.remove(&stream);
                self.pending_keyframes.lock().remove(&stream);
                continue;
            }
            if self.pending_pictures.contains_key(&stream) {
                continue;
            }
            let &(size, foveation, views) = layout;
            match foveation {
                Some(params) => info!(
                    "Desktop stream {stream} is {}x{}, {}x{} views each foveated to {}x{}",
                    size.x,
                    size.y,
                    views.x,
                    views.y,
                    params.encoded_view_resolution[0],
                    params.encoded_view_resolution[1]
                ),
                None => info!("Desktop stream {stream} is {}x{}", size.x, size.y),
            }
            let picture = self.create_picture(size, foveation, views);
            if self.pictures.contains_key(&stream) {
                self.pending_pictures.insert(stream, picture);
                self.pending_keyframes
                    .lock()
                    .insert(stream, (Instant::now(), None));
            } else {
                self.pictures.insert(stream, picture);
            }
        }

        self.panel.lock().set_streams(streams);
    }

    /// A video the PC opened: a new panel shows it, once the catalog lists it.
    pub fn show_source(&self, show: DesktopShowSource) {
        self.panel.lock().show_source(show);
    }

    /// Playback of every open video, for the control bars of the panels showing them.
    pub fn set_player_states(&self, states: Vec<DesktopPlayerState>) {
        self.panel.lock().set_player_states(states);
    }

    /// The target is `size` either way: a foveated stream's frames are un-squeezed into it.
    fn create_picture(
        &self,
        size: UVec2,
        foveation: Option<BalvrFoveatedEncodingParams>,
        views: UVec2,
    ) -> StreamPicture {
        let mip_count = if self.antialiasing {
            (size.max_element().max(1).ilog2() + 1).min(MAX_PICTURE_MIP_LEVELS)
        } else {
            1
        };
        StreamPicture {
            size,
            foveation,
            views,
            target: DesktopPictureTarget::new(
                Rc::clone(&self.gfx_context),
                size,
                self.format,
                mip_count,
            ),
            previous: None,
            mip_levels: mip_count,
            ready: false,
            copies: 0,
            blend: FrameBlend::default(),
        }
    }

    /// Has a decoder built for `stream`, unless one for this codec runs or is on its way. It
    /// takes over once built, in `install_built_decoders`. A new encoder of the same codec, as
    /// when the stream changes size, keeps the running decoder: its key frames carry their
    /// parameter sets, and the decoder follows them as it follows a stream's first one.
    pub fn maybe_initialize_decoder(&mut self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        // The decoder settings are fixed for the session, so the codec is all that can differ.
        if self
            .wanted_decoders
            .get(&stream)
            .is_some_and(|wanted| wanted.codec == codec)
        {
            return;
        }
        let config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.decoder_settings.force_software_decoder,
            max_buffering_frames: self.decoder_settings.max_buffering_frames,
            buffering_history_weight: self.decoder_settings.buffering_history_weight,
            options: self.decoder_settings.options.clone(),
            config_buffer: config_nal,
        };
        // A decoder of another codec must not be given the new encoder's frames.
        if let Some((_, feed)) = self.sinks.lock().get_mut(&stream) {
            *feed = Feed::Parked;
        }
        self.wanted_decoders.insert(stream, config.clone());
        self.decoder_worker.build(stream, config);
    }

    /// Puts the decoders the worker has finished in place. One whose stream is gone, or whose
    /// config a newer one replaced while it was built, goes back to be dropped.
    fn install_built_decoders(&mut self) {
        while let Ok(built) = self.decoder_worker.built.try_recv() {
            if self.wanted_decoders.get(&built.stream) != Some(&built.config) {
                self.decoder_worker.retire(built.source);
                continue;
            }
            self.sinks
                .lock()
                .insert(built.stream, (built.sink, Feed::AwaitingKeyFrame));
            if let Some((_, replaced)) = self
                .decoders
                .insert(built.stream, (built.config, built.source))
            {
                self.decoder_worker.retire(replaced);
            }
            // The stream's key frame may have reached the decoder this one replaces: its config
            // comes over the control channel and the video does not wait for it. Without a key
            // frame of its own, this decoder builds every picture on one it never had.
            self.core_context.request_desktop_idr(built.stream);
        }
    }

    /// Composites in-VR overlay panels, menu, keyboard, and rays, promoting up to
    /// `MAX_VR_PROMOTED_QUADS` opaque flat/curved panels directly to native OpenXR
    /// `CompositionLayerQuad` / `CompositionLayerCylinderKHR` layers (both pinned and in Edit
    /// Mode!). When quads are promoted and UI/demoted surfaces are visible (Edit Mode rays/menus/
    /// keyboard, watch, toasts, translucent panels), they draw into the cached `panel_swapchains`
    /// layer on top; when no quads are promoted, everything composites into `vr_targets` in 1 layer.
    pub fn render_into_vr_targets(
        &mut self,
        vr_targets: [PanelSwapchainImage; 2],
        vr_resolution: UVec2,
        eye_views: [ViewParams; 2],
        vsync_time: Duration,
    ) -> xr::Result<DesktopFrame<'_>> {
        let xr_views = [0, 1].map(|eye| xr::View {
            pose: crate::to_xr_pose(eye_views[eye].pose),
            fov: crate::to_xr_fov(eye_views[eye].fov),
        });
        let (panel_submit, promoted_quads) = self.render_inner(
            eye_views,
            Some(xr_views),
            true,
            Some((vr_targets, vr_resolution)),
            Some(vsync_time),
        )?;
        self.last_vr_overlay_quad_count = promoted_quads.len();
        self.last_vr_overlay_had_panels_layer = !matches!(panel_submit, PanelSubmit::None);
        self.build_desktop_frame(panel_submit, xr_views, promoted_quads)
    }

    fn build_desktop_frame(
        &mut self,
        panel_submit: PanelSubmit,
        xr_views: [xr::View; 2],
        promoted_quads: Vec<PromotedQuad>,
    ) -> xr::Result<DesktopFrame<'_>> {
        let submit_views = match panel_submit {
            PanelSubmit::None => None,
            PanelSubmit::Rendered => {
                let left_release = self.panel_swapchains[0].release_image();
                let right_release = self.panel_swapchains[1].release_image();
                left_release?;
                right_release?;
                Some(xr_views)
            }
            PanelSubmit::Cached(cached_views) => Some(cached_views),
        };
        // Same pose, field, and flags as the ray overlay. A tighter field, or a composition
        // settings chain, is an opaque card on Pico and hides passthrough.
        let panels = submit_views.map(|submit_views| {
            ProjectionLayerBuilder::new(
                &self.stage_reference_space,
                [0, 1].map(|eye| {
                    xr::CompositionLayerProjectionView::new()
                        .pose(submit_views[eye].pose)
                        .fov(submit_views[eye].fov)
                        .sub_image(
                            xr::SwapchainSubImage::new()
                                .swapchain(&self.panel_swapchains[eye])
                                .image_array_index(0)
                                .image_rect(xr::Rect2Di {
                                    offset: xr::Offset2Di { x: 0, y: 0 },
                                    extent: xr::Extent2Di {
                                        width: self.panel_resolution.x as _,
                                        height: self.panel_resolution.y as _,
                                    },
                                }),
                        )
                }),
                Some(ProjectionLayerAlphaConfig {
                    premultiplied: false,
                }),
                None,
            )
        });
        let quads = self.build_promoted_layers(promoted_quads);
        Ok(DesktopFrame {
            panels,
            quads,
            overlay: None,
        })
    }

    fn build_promoted_layers(&self, promoted_quads: Vec<PromotedQuad>) -> Vec<DesktopLayer<'_>> {
        promoted_quads
            .into_iter()
            .filter_map(|quad| {
                let (swapchain, flags) = if let Some(slot) = quad.mask_slot {
                    let target = self.quad_mask_targets.get(&(quad.stream, slot))?;
                    (
                        &target.swapchain,
                        xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
                            | xr::CompositionLayerFlags::UNPREMULTIPLIED_ALPHA,
                    )
                } else {
                    let target = self.quad_targets.get(&quad.stream)?;
                    (&target.swapchain, xr::CompositionLayerFlags::EMPTY)
                };
                let sub_image = xr::SwapchainSubImage::new()
                    .swapchain(swapchain)
                    .image_array_index(0)
                    .image_rect(xr::Rect2Di {
                        offset: xr::Offset2Di { x: 0, y: 0 },
                        extent: xr::Extent2Di {
                            width: quad.size.x as _,
                            height: quad.size.y as _,
                        },
                    });
                if quad.curve > 1e-4 {
                    let radius = quad.width_m / (2.0 * quad.curve);
                    let cyl_pose = Pose {
                        position: quad.pose.position
                            + (quad.pose.orientation.normalize() * Vec3::Z) * radius,
                        orientation: quad.pose.orientation,
                    };
                    Some(DesktopLayer::Cylinder(
                        xr::CompositionLayerCylinderKHR::new()
                            .layer_flags(flags)
                            .space(&self.stage_reference_space)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .pose(crate::to_xr_pose(cyl_pose))
                            .radius(radius)
                            .central_angle(2.0 * quad.curve)
                            .aspect_ratio(quad.width_m / quad.height_m.max(1e-4))
                            .sub_image(sub_image),
                    ))
                } else {
                    Some(DesktopLayer::Quad(
                        xr::CompositionLayerQuad::new()
                            .layer_flags(flags)
                            .space(&self.stage_reference_space)
                            .eye_visibility(xr::EyeVisibility::BOTH)
                            .pose(crate::to_xr_pose(quad.pose))
                            .size(xr::Extent2Df {
                                width: quad.width_m,
                                height: quad.height_m,
                            })
                            .sub_image(sub_image),
                    ))
                }
            })
            .collect()
    }

    pub fn render(&mut self, vsync_time: Duration) -> xr::Result<DesktopFrame<'_>> {
        let (flags, views) = self.xr_session.locate_views(
            xr::ViewConfigurationType::PRIMARY_STEREO,
            crate::to_xr_time(vsync_time),
            &self.stage_reference_space,
        )?;
        let views_valid = flags.contains(xr::ViewStateFlags::ORIENTATION_VALID);
        let views = if views_valid {
            views
        } else {
            vec![crate::default_view(), crate::default_view()]
        };
        let eye_views = [0, 1].map(|eye| ViewParams {
            pose: crate::from_xr_pose(views[eye].pose),
            fov: crate::from_xr_fov(views[eye].fov),
        });
        let xr_views = [views[0], views[1]];
        let (panel_submit, promoted_quads) = self.render_inner(
            eye_views,
            Some(xr_views),
            views_valid,
            None,
            Some(vsync_time),
        )?;
        self.last_vr_overlay_quad_count = promoted_quads.len();
        self.last_vr_overlay_had_panels_layer = !matches!(panel_submit, PanelSubmit::None);
        self.build_desktop_frame(panel_submit, xr_views, promoted_quads)
    }

    fn render_inner(
        &mut self,
        eye_views: [ViewParams; 2],
        xr_views: Option<[xr::View; 2]>,
        views_valid: bool,
        vr_targets: Option<([PanelSwapchainImage; 2], UVec2)>,
        vsync_time: Option<Duration>,
    ) -> xr::Result<(PanelSubmit, Vec<PromotedQuad>)> {
        self.install_built_decoders();
        // The display's frame interval, which a stream must be well slower than to blend.
        let display_interval =
            1.0 / f32::from_bits(self.refresh_rate.load(Ordering::Relaxed)).max(1.0);
        let last_keyboard_gen = self
            .keyboard_picture
            .as_ref()
            .and_then(|picture| picture.painted_generation);
        let pinned_only = self.overlay_mode && !self.is_overlay_edit_mode();
        let dark_room = !self.overlay_mode && self.dark_room();
        let (
            looked,
            mut pictures,
            all_vr_panels,
            menu,
            pointers,
            labels,
            menu_frame,
            gaze,
            keyboard,
        ) = {
            let mut panel = self.panel.lock();
            if views_valid {
                // Both eyes' fields together, about the head.
                let [left, right] = [eye_views[0].fov, eye_views[1].fov];
                panel.set_view_fov(Fov {
                    left: left.left.min(right.left),
                    right: left.right.max(right.right),
                    up: left.up.max(right.up),
                    down: left.down.min(right.down),
                });
            }
            let qm_state = QuickMenuState {
                overlay_mode: self.overlay_mode,
                dark_room,
                keyboard_shown: panel.keyboard_shown(),
            };
            let qm = self.quick_menu.lock();
            let qm_open = !pinned_only && qm.is_open();
            let (menu_frame, menu, labels, qm_markers) = if qm_open {
                (
                    qm.frame(qm_state),
                    qm.quads(qm_state),
                    qm.labels(qm_state),
                    qm.markers(),
                )
            } else {
                let mf = if pinned_only {
                    None
                } else {
                    panel.menu_frame()
                };
                let (m, l) = if mf.is_some() {
                    (panel.menu_quads(), panel.menu_labels())
                } else {
                    (Vec::new(), Vec::new())
                };
                (mf, m, l, [None, None])
            };
            drop(qm);
            let mut pictures = panel.panel_pictures();
            if pinned_only {
                pictures.retain(|p| p.pinned);
            }
            let all_vr_panels = if self.overlay_mode {
                panel.all_panel_descriptors()
            } else {
                Vec::new()
            };
            let pointers = if pinned_only {
                Vec::new()
            } else {
                let panel_markers = panel.aim_markers();
                [0, 1]
                    .into_iter()
                    .filter_map(|hand| qm_markers[hand].or(panel_markers[hand]))
                    .collect::<Vec<_>>()
            };
            (
                panel.looked_stream(),
                pictures,
                all_vr_panels,
                menu,
                pointers,
                labels,
                menu_frame,
                panel.gaze_target(),
                if pinned_only {
                    None
                } else {
                    panel.keyboard_view_for_gen(last_keyboard_gen)
                },
            )
        };

        if self.overlay_mode && views_valid {
            let (pc_owned_ids, pc_composited_ids) =
                self.sync_vr_pc_overlay_panels(&all_vr_panels, pinned_only, &eye_views);
            if !pc_owned_ids.is_empty() {
                pictures.retain(|p| !pc_owned_ids.contains(&p.id));
            }
            self.sync_vr_occlusion_mask(&pictures, &eye_views, &pc_composited_ids);
        }
        let stream_in_view = |id: u8| {
            pictures
                .iter()
                .any(|picture| picture.in_view && picture.stream == id)
        };
        struct PendingBlit {
            stream: u8,
            frame_idx: usize,
            foveation: Option<(BalvrFoveatedEncodingParams, UVec2, Vec2)>,
            visible: bool,
        }
        let mut pinned_frames: Vec<DecodedFrame> = Vec::new();
        let mut pending_blits: Vec<PendingBlit> = Vec::new();
        let mut newly_ready: Vec<u8> = Vec::new();
        // The picture being watched shows each frame as it arrives, however slow its content.
        let mut reported_timestamps: Vec<Duration> = Vec::new();
        for (stream, (_, source)) in &mut self.decoders {
            let Some((timestamp, frame)) = source.get_frame() else {
                continue;
            };
            // Do not wait on `frame`'s acquire fence on CPU: `DesktopFrameBatcher::submit_frame`
            // imports the SYNC_FD into a pooled Vulkan semaphore waited on by the GPU before the
            // blit's fragment shader runs, and pins `frame` until the ring slot's fence signals.
            let buffer = frame.as_ptr();
            if !reported_timestamps.contains(&timestamp) {
                reported_timestamps.push(timestamp);
            }
            let center = self
                .frame_centers
                .lock()
                .get_mut(stream)
                .and_then(|centers| centers.take(timestamp));
            // Decoded sizes: a foveated stream's buffers hold its encoded resolution.
            let shown = self.pictures.get(stream).map(StreamPicture::decoded_size);
            let pending_kf = self.pending_keyframes.lock().get(stream).copied();
            let takes_pending = self.pending_pictures.get(stream).is_some_and(|pending| {
                let by_keyframe = pending_kf.is_some_and(|(created_at, kf_ts)| {
                    kf_ts.is_some_and(|ts| timestamp >= ts)
                        || created_at.elapsed() >= Duration::from_millis(150)
                });
                by_keyframe
                    || shown.is_none_or(|shown| {
                        // Safety: `buffer` is the decoder's AHardwareBuffer, pinned in `pinned_frames`.
                        let size = unsafe { balvr_graphics::hardware_buffer_size(buffer) };
                        holds_pending(size, shown, pending.decoded_size())
                    })
            });
            if takes_pending && let Some(mut pending) = self.pending_pictures.remove(stream) {
                self.pending_keyframes.lock().remove(stream);
                // The stream's rate carries over. The new picture has nothing to fade from
                // until its first frame is in, so that one shows at once.
                if let Some(shown) = self.pictures.get_mut(stream) {
                    pending.blend = mem::take(&mut shown.blend);
                }
                self.pictures.insert(*stream, pending);
            }
            let Some(picture) = self.pictures.get_mut(stream) else {
                continue;
            };
            if self.frame_blending {
                picture.blend.arrive(Instant::now());
                // Judged on every picture, so the hysteresis sees the whole rate.
                let slow = picture.blend.blending(display_interval);
                let blends = picture.ready && Some(*stream) != looked && slow;
                let fades = blends && picture.blend.follows();
                if fades {
                    // Same size, format and mips, so either one is the picture.
                    let (size, mip_levels) = (picture.size, picture.mip_levels);
                    let previous = picture.previous.get_or_insert_with(|| {
                        DesktopPictureTarget::new(
                            Rc::clone(&self.gfx_context),
                            size,
                            self.format,
                            mip_levels,
                        )
                    });
                    mem::swap(&mut picture.target, previous);
                }
                picture.blend.fading = fades;
            }
            // A frame whose center never arrived, as one decoded before the first recorded,
            // takes the stream's starting center. Every view of it was squeezed around it.
            let foveation = picture.foveation.as_ref().map(|params| {
                (
                    *params,
                    picture.views,
                    center.unwrap_or(Vec2::from_array(params.center_shifts[0])),
                )
            });
            let visible = stream_in_view(*stream);
            let frame_idx = pinned_frames.len();
            pinned_frames.push(frame);
            pending_blits.push(PendingBlit {
                stream: *stream,
                frame_idx,
                foveation,
                visible,
            });
            if !picture.ready {
                newly_ready.push(*stream);
            }
            picture.ready = true;
            picture.copies += 1;
        }
        if !self.overlay_mode {
            for &timestamp in &reported_timestamps {
                self.core_context.report_compositor_start(timestamp);
            }
        }
        if self.frame_blending && self.blend_report.0.elapsed() >= BLEND_REPORT_INTERVAL {
            let mut blending: Vec<u8> = self
                .pictures
                .iter()
                .filter(|(_, picture)| picture.blend.slow)
                .map(|(stream, _)| *stream)
                .collect();
            blending.sort_unstable();
            if blending != self.blend_report.1 {
                info!("Desktop streams blending their frames: {blending:?}");
            }
            self.blend_report = (Instant::now(), blending);
        }
        let menu_surface = if menu.is_empty() {
            None
        } else {
            self.overlay.set_labels(OverlaySurface::Menu, &labels);
            menu_frame.and_then(|frame| self.paint_menu(&menu, &labels, &frame))
        };
        let keyboard_surface = keyboard
            .as_ref()
            .and_then(|keyboard| self.paint_keyboard(keyboard));
        let watch_surface = {
            let watch = self.wrist_watch.lock();
            if watch.is_visible() {
                let alpha = watch.alpha();
                let fps_val = self.live_fps.load(Ordering::Relaxed);
                let telemetry = WatchTelemetry {
                    game_fps: (fps_val > 0).then_some(fps_val),
                    pc: self.core_context.pc_telemetry(),
                    battery: *self.watch_battery.lock(),
                    controllers_active: *self.watch_controllers.lock(),
                    trackers: self.watch_trackers.lock().clone(),
                    overlay_mode: self.overlay_mode,
                    dark_room,
                };
                let labels = watch.labels(&telemetry);
                let row_count = labels.len();
                let mut frame = watch.frame(row_count);
                let quads = watch.quads(row_count);
                drop(watch);
                // Re-locate left wrist at exact `vsync_time` so the watch is locked 1:1 with the
                // rendered eye pose (zero tracking lag).
                if let (Some(f), Some(vt)) = (frame.as_mut(), vsync_time) {
                    let int_ctx = self.interaction_context.read();
                    if let Ok(loc) = int_ctx.hands_interaction[0]
                        .grip_space
                        .locate(&self.stage_reference_space, crate::to_xr_time(vt))
                        && loc
                            .location_flags
                            .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
                        && loc
                            .location_flags
                            .contains(xr::SpaceLocationFlags::POSITION_VALID)
                    {
                        f.pose = crate::wrist_watch::watch_pose_from_left_grip(
                            crate::from_xr_pose(loc.pose),
                        );
                    }
                }
                frame.and_then(|f| self.paint_watch(&quads, &labels, &f, alpha))
            } else {
                None
            }
        };
        let toast_surface = {
            let head_pose = Pose {
                position: (eye_views[0].pose.position + eye_views[1].pose.position) * 0.5,
                orientation: eye_views[0]
                    .pose
                    .orientation
                    .slerp(eye_views[1].pose.orientation, 0.5),
            };
            let mut banner = self.toast_banner.lock();
            for notif in self.core_context.drain_notifications() {
                banner.push(notif);
            }
            if let Some(alpha) = banner.tick(head_pose) {
                let labels = banner.labels();
                let row_count = labels.len();
                let frame = banner.frame(row_count);
                let quads = banner.quads(row_count);
                drop(banner);
                frame.and_then(|f| self.paint_toast(&quads, &labels, &f, alpha))
            } else {
                None
            }
        };
        // Both the menu and the keyboard are drawn as `PanelSurface`s inside `PanelGeometry`, so
        // they stay locked to the panels with zero lag and the in-pass rays cover all of them.
        let panel_pointers: &[PointerRay] = &pointers;

        let rollback_newly_ready = |pictures: &mut HashMap<u8, StreamPicture>, ids: &[u8]| {
            for &id in ids {
                if let Some(pic) = pictures.get_mut(&id) {
                    pic.ready = false;
                }
            }
        };

        self.gpu_timer.end_frame();
        let now = Instant::now();
        let pending_crts = self.prepare_crt_bakes(&pictures, now);

        // Dynamic OpenXR Quad fast-path (Desktop Mode without Dark Room):
        // Promote flat, opaque, full-UV, non-overlapping panels directly to native OpenXR
        // `CompositionLayerQuad`s for 0.00 ms/frame app GPU + single-resample native sharpness.
        let mut promoted_quads: Vec<PromotedQuad> = Vec::new();
        let mut promoted_panel_ids: Vec<u64> = Vec::new();
        let mut pending_quad_copies: Vec<(u8, u64)> = Vec::new();
        let mut pending_quad_masks: Vec<(u8, u64, UVec2, QuadMaskParams)> = Vec::new();
        let mut acquired_quad_streams: Vec<u8> = Vec::new();
        let mut acquired_mask_keys: Vec<(u8, u8)> = Vec::new();
        let supports_cylinder = self
            .xr_session
            .instance()
            .exts()
            .khr_composition_layer_cylinder
            .is_some();
        let allow_fast_path = if self.overlay_mode {
            // Promote up to `MAX_VR_PROMOTED_QUADS` opaque panels in BOTH pinned mode and Edit
            // Mode so Edit Mode doesn't fall back to 3.5 ms `PanelGeometry` eye passes (rays/menus/
            // keyboard render into the cached `panel_swapchains` layer on top instead).
            views_valid
        } else {
            (!dark_room || (!self.flashlights[0] && !self.flashlights[1])) && views_valid
        };
        let max_promoted_quads = if self.overlay_mode {
            MAX_VR_PROMOTED_QUADS
        } else {
            MAX_PROMOTED_QUADS
        };
        if allow_fast_path {
            let visible_pics: Vec<&PanelPicture> = pictures.iter().filter(|p| p.in_view).collect();
            let panel_geom: Vec<(Vec3, Vec3, Vec3, f32, [ScreenBox; 2])> = visible_pics
                .iter()
                .map(|p| {
                    let orient = p.pose.orientation.normalize();
                    let right = orient * Vec3::X * (p.width_m * 0.5);
                    let up = orient * Vec3::Y * (p.height_m * 0.5);
                    let pts = panel_surface_points(p.pose.position, right, up, p.curve);
                    (
                        p.pose.position,
                        right,
                        up,
                        p.curve,
                        [
                            ScreenBox::from_poly(&eye_views[0], &pts),
                            ScreenBox::from_poly(&eye_views[1], &pts),
                        ],
                    )
                })
                .collect();

            let default_color = PanelColor::default();
            let mut can_promote: Vec<bool> = visible_pics
                .iter()
                .map(|pic| {
                    self.pictures.get(&pic.stream).is_some_and(|s| s.ready)
                        && (pic.curve.abs() < 1e-4 || (pic.curve > 1e-4 && supports_cylinder))
                        && pic.opacity >= 0.999
                        && pic.shade >= 0.999
                        && matches!(pic.effect, PanelEffect::None)
                        && pic.uv[0] == [0.0, 0.0, 1.0, 1.0]
                        && pic.uv[1] == [0.0, 0.0, 1.0, 1.0]
                        && pic.color == default_color
                })
                .collect();

            // Demote any panel whose screen-space connected component touches a non-promotable
            // panel (CRT/translucent/dimmed panels draw in `panel_projection` on top).
            // Note: multiple panels sharing the same `stream` id safely share the same read-only
            // `quad_targets[&stream]` swapchain (and get distinct `(stream, slot)` mask targets).
            let mut changed = true;
            while changed {
                changed = false;
                for i in 0..visible_pics.len() {
                    if !can_promote[i] {
                        continue;
                    }
                    let box_i = panel_geom[i].4;
                    for j in 0..visible_pics.len() {
                        if i != j && !can_promote[j] {
                            let box_j = panel_geom[j].4;
                            if box_i[0].overlaps(box_j[0]) || box_i[1].overlaps(box_j[1]) {
                                can_promote[i] = false;
                                changed = true;
                                break;
                            }
                        }
                    }
                }
            }

            // Partition promotable panels into screen-overlapping connected components so
            // non-overlapping monitors never split each other; sort components by gaze priority
            // (looked-at panel's component first, then nearest to gaze) so the panels you are
            // actually reading always get first dibs on the OpenXR layer budget!
            let mut visited = vec![false; visible_pics.len()];
            let mut components: Vec<Vec<usize>> = Vec::new();
            for start in 0..visible_pics.len() {
                if !can_promote[start] || visited[start] {
                    continue;
                }
                let mut comp = Vec::new();
                let mut stack = vec![start];
                visited[start] = true;
                while let Some(u) = stack.pop() {
                    comp.push(u);
                    let box_u = panel_geom[u].4;
                    for v in 0..visible_pics.len() {
                        if can_promote[v] && !visited[v] {
                            let box_v = panel_geom[v].4;
                            if box_u[0].overlaps(box_v[0]) || box_u[1].overlaps(box_v[1]) {
                                visited[v] = true;
                                stack.push(v);
                            }
                        }
                    }
                }
                components.push(comp);
            }
            let comp_priority = |comp: &[usize]| -> (bool, f32) {
                let has_looked =
                    looked.is_some_and(|ls| comp.iter().any(|&idx| visible_pics[idx].stream == ls));
                let min_gaze_dist2 = comp
                    .iter()
                    .map(|&idx| visible_pics[idx].pose.position.distance_squared(gaze))
                    .fold(f32::INFINITY, f32::min);
                (!has_looked, min_gaze_dist2)
            };
            components.sort_by(|a, b| {
                let (la, da) = comp_priority(a);
                let (lb, db) = comp_priority(b);
                la.cmp(&lb).then_with(|| da.total_cmp(&db))
            });

            let mut bsp_pieces: Vec<BspPiece> = Vec::new();
            for comp in components {
                let remaining_budget = max_promoted_quads.saturating_sub(bsp_pieces.len());
                if remaining_budget == 0 {
                    break;
                }
                if comp.len() == 1 {
                    let idx = comp[0];
                    let (c, r, u, curve, _) = panel_geom[idx];
                    bsp_pieces.push(BspPiece {
                        panel_idx: idx,
                        planes: Vec::new(),
                        cyl: None,
                        poly: panel_surface_points(c, r, u, curve),
                    });
                } else {
                    let initial: Vec<BspPiece> = comp
                        .iter()
                        .map(|&idx| {
                            let (c, r, u, curve, _) = panel_geom[idx];
                            BspPiece {
                                panel_idx: idx,
                                planes: Vec::new(),
                                cyl: None,
                                poly: panel_surface_points(c, r, u, curve),
                            }
                        })
                        .collect();
                    let mut comp_out = Vec::new();
                    if build_bsp(
                        initial,
                        eye_views[0].pose.position,
                        eye_views[1].pose.position,
                        &panel_geom,
                        remaining_budget,
                        &mut comp_out,
                    ) {
                        bsp_pieces.extend(comp_out);
                    }
                }
            }

            let mut mask_slot_counts: HashMap<u8, u8> = HashMap::new();
            for piece in bsp_pieces {
                let pic = visible_pics[piece.panel_idx];
                let Some(stream_pic) = self.pictures.get(&pic.stream) else {
                    continue;
                };
                let size = stream_pic.size;
                let copies = stream_pic.copies;
                if piece.planes.is_empty() && piece.cyl.is_none() {
                    let need_new = self
                        .quad_targets
                        .get(&pic.stream)
                        .is_none_or(|q| q.size != size);
                    if need_new {
                        match graphics::create_quad_swapchain(&self.xr_session, size, self.format)
                            .and_then(|sc| {
                                let images = sc.enumerate_images()?;
                                Ok((sc, images))
                            }) {
                            Ok((sc, images)) => {
                                self.quad_targets.insert(
                                    pic.stream,
                                    QuadSwapchain {
                                        swapchain: AppSwapchain {
                                            swapchain: ManuallyDrop::new(sc),
                                            gfx_context: Rc::clone(&self.gfx_context),
                                        },
                                        images,
                                        size,
                                        last_copies: 0,
                                    },
                                );
                            }
                            Err(error) => {
                                error!("Quad fast-path swapchain creation failed: {error:?}");
                                continue;
                            }
                        }
                    }
                    if let Some(qt) = self.quad_targets.get_mut(&pic.stream) {
                        if qt.last_copies != copies {
                            match graphics::acquire_swapchain_image(&mut qt.swapchain) {
                                Ok(img_idx) => {
                                    let dst_vk = qt.images[img_idx as usize];
                                    qt.last_copies = copies;
                                    pending_quad_copies.push((pic.stream, dst_vk));
                                    acquired_quad_streams.push(pic.stream);
                                }
                                Err(error) => {
                                    error!("Quad fast-path acquire failed: {error:?}");
                                    continue;
                                }
                            }
                        }
                        if !promoted_panel_ids.contains(&pic.id) {
                            promoted_panel_ids.push(pic.id);
                        }
                        promoted_quads.push(PromotedQuad {
                            stream: pic.stream,
                            pose: pic.pose,
                            width_m: pic.width_m,
                            height_m: pic.height_m,
                            curve: pic.curve,
                            size,
                            mask_slot: None,
                        });
                    }
                } else {
                    let slot = {
                        let c = mask_slot_counts.entry(pic.stream).or_insert(0);
                        let s = *c;
                        *c = c.saturating_add(1);
                        s
                    };
                    let key = (pic.stream, slot);
                    let mut planes = [UNUSED_CLIP_PLANE; 3];
                    for (dst, &src) in planes.iter_mut().zip(piece.planes.iter()) {
                        *dst = src;
                    }
                    let (cyl_x, cyl_y, cyl_params) = match piece.cyl {
                        Some((cx, cy, [rad, sign, bias])) => (cx, cy, [rad, sign, bias, pic.curve]),
                        None => ([0.0; 4], [0.0; 4], [0.0, 0.0, 0.0, pic.curve]),
                    };
                    let mask_params = QuadMaskParams {
                        planes,
                        cyl_x,
                        cyl_y,
                        cyl_params,
                    };
                    let need_new_mask = self
                        .quad_mask_targets
                        .get(&key)
                        .is_none_or(|q| q.size != size);
                    if need_new_mask {
                        if let Some(old) = self.quad_mask_targets.remove(&key) {
                            self.quad_plane_masker.evict_images(&old.images);
                        }
                        match graphics::create_quad_swapchain(&self.xr_session, size, self.format)
                            .and_then(|sc| {
                                let images = sc.enumerate_images()?;
                                Ok((sc, images))
                            }) {
                            Ok((sc, images)) => {
                                self.quad_mask_targets.insert(
                                    key,
                                    QuadMaskSwapchain {
                                        swapchain: AppSwapchain {
                                            swapchain: ManuallyDrop::new(sc),
                                            gfx_context: Rc::clone(&self.gfx_context),
                                        },
                                        images,
                                        size,
                                        last_copies: 0,
                                        last_params: QuadMaskParams::nan(),
                                    },
                                );
                            }
                            Err(error) => {
                                error!("Quad mask swapchain creation failed: {error:?}");
                                continue;
                            }
                        }
                    }
                    if let Some(mt) = self.quad_mask_targets.get_mut(&key) {
                        if mt.last_copies != copies || mask_params.differs_from(&mt.last_params) {
                            match graphics::acquire_swapchain_image(&mut mt.swapchain) {
                                Ok(img_idx) => {
                                    let dst_vk = mt.images[img_idx as usize];
                                    mt.last_copies = copies;
                                    mt.last_params = mask_params;
                                    pending_quad_masks.push((
                                        pic.stream,
                                        dst_vk,
                                        size,
                                        mask_params,
                                    ));
                                    acquired_mask_keys.push(key);
                                }
                                Err(error) => {
                                    error!("Quad mask acquire failed: {error:?}");
                                    continue;
                                }
                            }
                        }
                        if !promoted_panel_ids.contains(&pic.id) {
                            promoted_panel_ids.push(pic.id);
                        }
                        promoted_quads.push(PromotedQuad {
                            stream: pic.stream,
                            pose: pic.pose,
                            width_m: pic.width_m,
                            height_m: pic.height_m,
                            curve: pic.curve,
                            size,
                            mask_slot: Some(slot),
                        });
                    }
                }
            }
        }
        self.quad_targets
            .retain(|stream, _| self.pictures.contains_key(stream));
        let dead_masks: Vec<(u8, u8)> = self
            .quad_mask_targets
            .keys()
            .copied()
            .filter(|&(stream, _)| !self.pictures.contains_key(&stream))
            .collect();
        for key in dead_masks {
            if let Some(old) = self.quad_mask_targets.remove(&key) {
                self.quad_plane_masker.evict_images(&old.images);
            }
        }
        if promoted_quads.len() != self.last_promoted_quads {
            info!(
                "{} quad fast-path: {} panel(s) promoted to OpenXR quads",
                if self.overlay_mode {
                    "VR overlay"
                } else {
                    "Desktop"
                },
                promoted_quads.len()
            );
            self.last_promoted_quads = promoted_quads.len();
        }

        let mut surfaces = pictures
            .iter()
            .filter(|picture| picture.in_view && !promoted_panel_ids.contains(&picture.id))
            .filter_map(|picture| {
                let stream = self.pictures.get(&picture.stream)?;
                // Eye 1 has its own CRT only where it shows another part of the stream.
                let crt =
                    [0, 1].map(|eye| self.crt_bakes.get(&(picture.id, crt_eye(picture, eye))));
                panel_surface(picture, stream, crt, now)
            })
            .collect::<Vec<_>>();
        if let Some(menu_surface) = menu_surface {
            surfaces.push(menu_surface);
        }
        if let Some(keyboard_surface) = keyboard_surface {
            surfaces.push(keyboard_surface);
        }
        if let Some(watch_surface) = watch_surface {
            surfaces.push(watch_surface);
        }
        if let Some(toast_surface) = toast_surface {
            surfaces.push(toast_surface);
        }
        // Nearest first, so a panel behind one already drawn fails the depth test before its
        // fragment shader runs. Copies stack in front of their original and come later in the
        // list; drawn in list order, every layer of the stack was shaded and sharpened. Cutout
        // panels come after every plain one: a program that can discard may lose that early
        // test, so a plain panel behind a cutout one would be shaded where it is hidden. Which
        // panel is seen does not depend on the order, only what is shaded for nothing.
        let head = (eye_views[0].pose.position + eye_views[1].pose.position) / 2.0;
        surfaces.sort_by(|a, b| {
            a.cutout.cmp(&b.cutout).then_with(|| {
                a.center
                    .distance_squared(head)
                    .total_cmp(&b.center.distance_squared(head))
            })
        });

        // A stream whose last frame arrived while its panels were out of view (or promoted to
        // OpenXR quads, which only copy mip 0) only builds mipmaps when at least one demoted
        // `PanelGeometry` surface actually needs mipmaps for that stream.
        let mut extra_dirty_mips: Vec<(u8, bool)> = Vec::new();
        for (&stream, picture) in &self.pictures {
            let needs_mips = pictures
                .iter()
                .any(|p| p.in_view && p.stream == stream && !promoted_panel_ids.contains(&p.id));
            if !needs_mips {
                continue;
            }
            let prev_dirty = picture
                .previous
                .as_ref()
                .filter(|_| picture.blend.fading)
                .is_some_and(DesktopPictureTarget::has_dirty_mipmaps);
            if picture.target.has_dirty_mipmaps() || prev_dirty {
                extra_dirty_mips.push((stream, prev_dirty));
            }
        }

        let needs_dark_room_pass = dark_room && (self.flashlights[0] || self.flashlights[1]);
        let has_panels = needs_dark_room_pass || !surfaces.is_empty() || !panel_pointers.is_empty();
        let draw_into_vr_eyes = vr_targets.is_some() && promoted_quads.is_empty();
        self.last_vr_overlay_drew_into_vr_proj = has_panels && draw_into_vr_eyes;
        let (draw_targets, panel_submit) = if !has_panels {
            self.cached_panel_layer = None;
            (None, PanelSubmit::None)
        } else if draw_into_vr_eyes {
            self.cached_panel_layer = None;
            (vr_targets, PanelSubmit::None)
        } else {
            let head_rot = eye_views[0].pose.orientation.normalize();
            let any_demoted_fading = pictures.iter().any(|p| {
                p.in_view
                    && !promoted_panel_ids.contains(&p.id)
                    && self.pictures.get(&p.stream).is_some_and(|s| s.blend.fading)
            });
            let can_cache = !needs_dark_room_pass
                && pending_crts.is_empty()
                && !any_demoted_fading
                && views_valid;
            let signature = if can_cache {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                self.ui_redraw_gen.hash(&mut h);
                surfaces.len().hash(&mut h);
                for s in &surfaces {
                    s.texture.hash(&mut h);
                    for eye_uv in s.uv {
                        for c in eye_uv {
                            c.to_bits().hash(&mut h);
                        }
                    }
                    for v in [s.center, s.right, s.up] {
                        v.x.to_bits().hash(&mut h);
                        v.y.to_bits().hash(&mut h);
                        v.z.to_bits().hash(&mut h);
                    }
                    s.cutout.hash(&mut h);
                    s.blend_over.hash(&mut h);
                    s.curve.to_bits().hash(&mut h);
                    s.shade.to_bits().hash(&mut h);
                    s.opacity.to_bits().hash(&mut h);
                    s.blend.to_bits().hash(&mut h);
                    s.color.brightness.to_bits().hash(&mut h);
                    s.color.contrast.to_bits().hash(&mut h);
                    s.color.saturation.to_bits().hash(&mut h);
                    s.color.gamma.to_bits().hash(&mut h);
                    s.color.sharpening.to_bits().hash(&mut h);
                }
                for p in &pictures {
                    if p.in_view && !promoted_panel_ids.contains(&p.id) {
                        if let Some(s) = self.pictures.get(&p.stream) {
                            p.id.hash(&mut h);
                            s.copies.hash(&mut h);
                        }
                    }
                }
                panel_pointers.len().hash(&mut h);
                for ray in panel_pointers {
                    for v in [ray.origin, ray.end] {
                        // Quantize pointer endpoints to 1 mm so resting hand micro-jitter doesn't
                        // invalidate the cache while real motion redraws immediately at 90 Hz.
                        ((v.x * 1000.0).round() as i32).hash(&mut h);
                        ((v.y * 1000.0).round() as i32).hash(&mut h);
                        ((v.z * 1000.0).round() as i32).hash(&mut h);
                    }
                    ray.hit.hash(&mut h);
                    ray.pressed.hash(&mut h);
                    ray.right.hash(&mut h);
                }
                h.finish()
            } else {
                0
            };

            let cache_hit = can_cache
                .then(|| self.cached_panel_layer.as_ref())
                .flatten()
                .filter(|c| {
                    c.signature == signature
                        && head.distance_squared(c.head_pos) <= 0.010 * 0.010
                        && head_rot.angle_between(c.head_rot) <= 18.0_f32.to_radians()
                })
                .map(|c| c.views);

            if let Some(cached_views) = cache_hit {
                (None, PanelSubmit::Cached(cached_views))
            } else {
                let left = match graphics::acquire_swapchain_image(&mut self.panel_swapchains[0]) {
                    Ok(index) => index,
                    Err(error) => {
                        rollback_newly_ready(&mut self.pictures, &newly_ready);
                        return Err(error);
                    }
                };
                let right = match graphics::acquire_swapchain_image(&mut self.panel_swapchains[1]) {
                    Ok(index) => index,
                    Err(error) => {
                        self.panel_swapchains[0].release_image().ok();
                        rollback_newly_ready(&mut self.pictures, &newly_ready);
                        return Err(error);
                    }
                };
                let targets = [
                    self.panel_images[0][left as usize],
                    self.panel_images[1][right as usize],
                ];
                self.cached_panel_layer = if can_cache {
                    xr_views.map(|views| CachedPanelLayer {
                        views,
                        head_pos: head,
                        head_rot,
                        signature,
                    })
                } else {
                    None
                };
                (
                    Some((targets, self.panel_resolution)),
                    PanelSubmit::Rendered,
                )
            }
        };

        // Record ALL native Vulkan desktop work for this frame into ONE command buffer and ONE
        // `vkQueueSubmit` (zero mid-frame fence stalls, GPU-side SYNC_FD waits).
        if !pending_blits.is_empty()
            || !extra_dirty_mips.is_empty()
            || !pending_crts.is_empty()
            || !pending_quad_copies.is_empty()
            || !pending_quad_masks.is_empty()
            || draw_targets.is_some()
        {
            let blit_ptrs: Vec<*mut std::ffi::c_void> =
                pinned_frames.iter().map(DecodedFrame::as_ptr).collect();
            self.frame_batcher.submit_frame(pinned_frames, |rec| {
                if !pending_blits.is_empty() || !extra_dirty_mips.is_empty() {
                    rec.timer_begin(&mut self.gpu_timer, TIMED_COPY_PASS);
                    for job in &pending_blits {
                        if let Some(picture) = self.pictures.get(&job.stream) {
                            let fov = job.foveation.as_ref().map(|(params, views, center)| {
                                FoveatedFrame {
                                    params,
                                    views: *views,
                                    center: *center,
                                }
                            });
                            // Safety: `blit_ptrs[job.frame_idx]` is pinned inside `frame_batcher`
                            // until this ring slot's fence signals.
                            unsafe {
                                rec.blit(
                                    &self.blitter,
                                    blit_ptrs[job.frame_idx],
                                    &picture.target,
                                    fov,
                                );
                            }
                            let needs_mips = job.visible
                                && pictures.iter().any(|p| {
                                    p.in_view
                                        && p.stream == job.stream
                                        && !promoted_panel_ids.contains(&p.id)
                                });
                            if needs_mips {
                                rec.ensure_mipmaps(&picture.target);
                            }
                        }
                    }
                    for &(stream, prev_dirty) in &extra_dirty_mips {
                        if let Some(picture) = self.pictures.get(&stream) {
                            rec.ensure_mipmaps(&picture.target);
                            if prev_dirty && let Some(previous) = &picture.previous {
                                rec.ensure_mipmaps(previous);
                            }
                        }
                    }
                    rec.timer_end(&mut self.gpu_timer, TIMED_COPY_PASS);
                }
                if !pending_crts.is_empty() {
                    rec.timer_begin(&mut self.gpu_timer, TIMED_CRT_PASS);
                    for job in &pending_crts {
                        if let (Some(bake), Some(stream)) =
                            (self.crt_bakes.get(&job.key), self.pictures.get(&job.stream))
                        {
                            if job.bake_previous
                                && let (Some(prev_crt), Some(prev_pic)) =
                                    (&bake.previous, &stream.previous)
                            {
                                rec.bake_crt(
                                    &self.crt_baker,
                                    prev_crt,
                                    prev_pic,
                                    job.uv,
                                    &job.color,
                                    &job.crt,
                                );
                            }
                            rec.bake_crt(
                                &self.crt_baker,
                                &bake.target,
                                &stream.target,
                                job.uv,
                                &job.color,
                                &job.crt,
                            );
                        }
                    }
                    rec.timer_end(&mut self.gpu_timer, TIMED_CRT_PASS);
                }
                for &(stream, dst_vk) in &pending_quad_copies {
                    if let Some(picture) = self.pictures.get(&stream) {
                        rec.copy_to_quad_swapchain(&picture.target, dst_vk);
                    }
                }
                for &(stream, dst_vk, size, params) in &pending_quad_masks {
                    if let Some(picture) = self.pictures.get(&stream) {
                        rec.mask_quad_swapchain(
                            &self.quad_plane_masker,
                            &picture.target,
                            dst_vk,
                            size,
                            params,
                        );
                    }
                }
                if let Some((targets, target_res)) = draw_targets {
                    let flashlight_holes =
                        if dark_room && (self.flashlights[0] || self.flashlights[1]) {
                            let grips = *self.hand_grips.lock();
                            std::array::from_fn(|eye_idx| {
                                std::array::from_fn(|hand_idx| {
                                    if self.flashlights[hand_idx] {
                                        grips[hand_idx].and_then(|pose| {
                                            crate::stream::user_facing_circle(
                                                eye_views[eye_idx],
                                                pose.position,
                                                target_res,
                                            )
                                        })
                                    } else {
                                        None
                                    }
                                })
                            })
                        } else {
                            [[None, None], [None, None]]
                        };
                    rec.timer_begin(&mut self.gpu_timer, TIMED_PANELS_PASS);
                    let panel_geom = if draw_into_vr_eyes {
                        self.vr_panel_geometry
                            .as_ref()
                            .unwrap_or(&self.panel_geometry)
                    } else {
                        &self.panel_geometry
                    };
                    rec.draw_panel_eyes(
                        panel_geom,
                        targets,
                        target_res,
                        target_res,
                        &eye_views,
                        gaze,
                        &surfaces,
                        panel_pointers,
                        needs_dark_room_pass,
                        flashlight_holes,
                    );
                    rec.timer_end(&mut self.gpu_timer, TIMED_PANELS_PASS);
                }
            });
        }

        for stream in acquired_quad_streams {
            if let Some(qt) = self.quad_targets.get_mut(&stream) {
                let _ = qt.swapchain.release_image();
            }
        }
        for key in acquired_mask_keys {
            if let Some(mt) = self.quad_mask_targets.get_mut(&key) {
                let _ = mt.swapchain.release_image();
            }
        }

        if !self.overlay_mode
            && let Some(vsync_time) = vsync_time
            && !reported_timestamps.is_empty()
            && let Some(xr_now) = crate::xr_runtime_now(self.xr_session.instance())
        {
            let vsync_queue =
                vsync_time.saturating_sub(Duration::from_nanos(xr_now.as_nanos() as u64));
            for timestamp in reported_timestamps {
                self.core_context.report_submit(timestamp, vsync_queue);
            }
        }

        Ok((panel_submit, promoted_quads))
    }

    /// Prepares each CRT panel that needs re-baking (updating targets and swap state on CPU) and
    /// returns the bake jobs to record inside the single frame command buffer.
    fn prepare_crt_bakes(
        &mut self,
        pictures: &[PanelPicture],
        now: Instant,
    ) -> Vec<PendingCrtBake> {
        let mut jobs = Vec::new();
        self.crt_bakes.retain(|&(id, eye), _| {
            pictures.iter().any(|picture| {
                picture.id == id
                    && matches!(picture.effect, PanelEffect::Crt(_))
                    && crt_eye(picture, eye) == eye
            })
        });
        let crt_needed: Vec<(u64, f32, f32)> = pictures
            .iter()
            .filter_map(|picture| {
                let PanelEffect::Crt(crt) = picture.effect else {
                    return None;
                };
                let aspect = picture.width_m / picture.height_m.max(1e-6);
                let full_long = CrtTarget::size_for(&crt, aspect).max_element() as f32;
                let full_px = (picture.span.to_degrees() * DETAIL_PX_PER_DEGREE).min(full_long);
                let density = picture
                    .gaze_angle
                    .map_or(1.0, crate::desktop_panel::crt_peripheral_density);
                Some((picture.id, full_px * density, full_px))
            })
            .collect();
        self.crt_steps.update(&crt_needed, now);

        let crt_mips = if self.antialiasing {
            MAX_CRT_MIP_LEVELS
        } else {
            1
        };
        for picture in pictures {
            if !picture.in_view {
                continue;
            }
            let PanelEffect::Crt(crt) = picture.effect else {
                continue;
            };
            let Some(stream) = self
                .pictures
                .get(&picture.stream)
                .filter(|stream| stream.ready)
            else {
                continue;
            };
            // Each eye's view fills the whole panel, so both are drawn at the panel's aspect.
            let aspect = picture.width_m / picture.height_m.max(1e-6);
            let max_long = self
                .crt_steps
                .step(picture.id)
                .unwrap_or(CRT_STEPS[CRT_STEPS.len() - 1]);
            let size = CrtTarget::size_for_capped(&crt, aspect, max_long);
            for eye in [0, 1] {
                if crt_eye(picture, eye) != eye {
                    continue;
                }
                let key = (picture.id, eye);
                if self
                    .crt_bakes
                    .get(&key)
                    .is_none_or(|bake| bake.target.size() != size)
                {
                    info!(
                        "Desktop panel {} eye {eye} CRT is drawn at {}x{}",
                        picture.id, size.x, size.y
                    );
                    let target =
                        CrtTarget::new(Rc::clone(&self.gfx_context), size, self.format, crt_mips);
                    self.crt_bakes.insert(
                        key,
                        CrtBake {
                            target,
                            previous: None,
                            drawn: None,
                            fades: false,
                        },
                    );
                }
                let Some(bake) = self.crt_bakes.get_mut(&key) else {
                    continue;
                };
                let uv = picture.uv[eye];
                let input = CrtInput {
                    picture: stream.target.sample_view(),
                    copies: stream.copies,
                    uv,
                    color: picture.color,
                    crt,
                };
                if bake.drawn.as_ref() == Some(&input) {
                    continue;
                }
                // A fading stream's panel fades between CRTs of its two pictures. The one
                // drawn last is the previous picture's when only the picture moved on.
                let previous_picture = stream.previous.as_ref().filter(|_| stream.blend.fading);
                let mut bake_previous = false;
                bake.fades = if previous_picture.is_some() {
                    let follows = bake.drawn.as_ref().is_some_and(|drawn| {
                        drawn.copies + 1 == input.copies
                            && drawn.uv == input.uv
                            && drawn.color == input.color
                            && drawn.crt == input.crt
                    });
                    let previous = bake.previous.get_or_insert_with(|| {
                        CrtTarget::new(Rc::clone(&self.gfx_context), size, self.format, crt_mips)
                    });
                    if follows {
                        mem::swap(&mut bake.target, previous);
                    } else {
                        bake_previous = true;
                    }
                    true
                } else {
                    false
                };
                bake.drawn = Some(input);
                jobs.push(PendingCrtBake {
                    key,
                    stream: picture.stream,
                    uv,
                    color: picture.color,
                    crt,
                    bake_previous,
                });
            }
        }
        jobs
    }

    fn paint_menu(
        &mut self,
        menu: &[MenuQuad],
        labels: &[String],
        frame: &MenuFrame,
    ) -> Option<PanelSurface> {
        let size = menu_texture_size(frame.width_m, frame.height_m, frame.button_height_m);
        if self
            .menu_picture
            .as_ref()
            .is_none_or(|picture| picture.size != size)
        {
            let target =
                DesktopPictureTarget::new(Rc::clone(&self.gfx_context), size, self.format, 1);
            self.overlay
                .set_targets(OverlaySurface::Menu, &[target.vk_image()], size);
            self.menu_picture = Some(MenuPicture {
                target,
                size,
                painted: None,
            });
        }
        let unchanged = self.menu_picture.as_ref().is_some_and(|picture| {
            picture
                .painted
                .as_ref()
                .is_some_and(|(painted, painted_labels)| {
                    painted.as_slice() == menu && painted_labels == labels
                })
        });
        if !unchanged {
            let view = view_params_for_panel(frame.pose, frame.width_m, frame.height_m);
            self.gpu_timer.begin(TIMED_MENU_PASS);
            self.overlay
                .render_surface(OverlaySurface::Menu, 0, &view, menu);
            self.gpu_timer.end(TIMED_MENU_PASS);
            if let Some(picture) = self.menu_picture.as_mut() {
                picture.painted = Some((menu.to_vec(), labels.to_vec()));
                self.ui_redraw_gen = self.ui_redraw_gen.wrapping_add(1);
            } else {
                return None;
            }
        }
        let picture = self.menu_picture.as_ref()?;
        let texture = picture.target.sample_view();
        let orientation = frame.pose.orientation.normalize();
        Some(PanelSurface {
            texture: [texture; 2],
            texture_size: [picture.size; 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            previous: [texture; 2],
            blend: 1.0,
            center: frame.pose.position + orientation * Vec3::Z * MENU_LAYER_OFFSET_M,
            right: orientation * Vec3::X * (frame.width_m * 0.5),
            up: orientation * Vec3::Y * (frame.height_m * 0.5),
            mipmapped: false,
            color: PanelColor::default(),
            cutout: true,
            blend_over: true,
            curve: 0.0,
            shade: 1.0,
            opacity: 1.0,
        })
    }

    /// Paints the Wrist Watch HUD into its own offscreen target (in local `Pose::IDENTITY` space,
    /// so moving the wrist never re-renders the texture — only text/hover changes redraw, ~1 Hz).
    fn paint_watch(
        &mut self,
        quads: &[MenuQuad],
        labels: &[String],
        frame: &MenuFrame,
        alpha: f32,
    ) -> Option<PanelSurface> {
        let size = UVec2::new(512, 340);
        if self
            .watch_picture
            .as_ref()
            .is_none_or(|picture| picture.size != size)
        {
            let target =
                DesktopPictureTarget::new(Rc::clone(&self.gfx_context), size, self.format, 1);
            self.overlay
                .set_targets(OverlaySurface::Watch, &[target.vk_image()], size);
            self.watch_picture = Some(MenuPicture {
                target,
                size,
                painted: None,
            });
        }
        let unchanged = self.watch_picture.as_ref().is_some_and(|picture| {
            picture
                .painted
                .as_ref()
                .is_some_and(|(painted, painted_labels)| {
                    painted.as_slice() == quads && painted_labels == labels
                })
        });
        if !unchanged {
            self.overlay.set_labels(OverlaySurface::Watch, labels);
            let view = view_params_for_panel(Pose::IDENTITY, frame.width_m, frame.height_m);
            self.gpu_timer.begin(TIMED_MENU_PASS);
            self.overlay
                .render_surface(OverlaySurface::Watch, 0, &view, quads);
            self.gpu_timer.end(TIMED_MENU_PASS);
            if let Some(picture) = self.watch_picture.as_mut() {
                picture.painted = Some((quads.to_vec(), labels.to_vec()));
                self.ui_redraw_gen = self.ui_redraw_gen.wrapping_add(1);
            } else {
                return None;
            }
        }
        let picture = self.watch_picture.as_ref()?;
        let texture = picture.target.sample_view();
        let orientation = frame.pose.orientation.normalize();
        Some(PanelSurface {
            texture: [texture; 2],
            texture_size: [picture.size; 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            previous: [texture; 2],
            blend: 1.0,
            center: frame.pose.position,
            right: orientation * Vec3::X * (frame.width_m * 0.5),
            up: orientation * Vec3::Y * (frame.height_m * 0.5),
            mipmapped: false,
            color: PanelColor::default(),
            cutout: true,
            blend_over: true,
            curve: 0.0,
            shade: 1.0,
            opacity: alpha,
        })
    }

    /// Paints the floating Windows Toast Notification banner into its own offscreen target
    /// (in local `Pose::IDENTITY` space, so head-follow never re-renders the texture).
    fn paint_toast(
        &mut self,
        quads: &[MenuQuad],
        labels: &[String],
        frame: &MenuFrame,
        alpha: f32,
    ) -> Option<PanelSurface> {
        let size = UVec2::new(832, 224);
        if self
            .toast_picture
            .as_ref()
            .is_none_or(|picture| picture.size != size)
        {
            let target =
                DesktopPictureTarget::new(Rc::clone(&self.gfx_context), size, self.format, 1);
            self.overlay
                .set_targets(OverlaySurface::Toast, &[target.vk_image()], size);
            self.toast_picture = Some(MenuPicture {
                target,
                size,
                painted: None,
            });
        }
        let unchanged = self.toast_picture.as_ref().is_some_and(|picture| {
            picture
                .painted
                .as_ref()
                .is_some_and(|(painted, painted_labels)| {
                    painted.as_slice() == quads && painted_labels == labels
                })
        });
        if !unchanged {
            self.overlay.set_labels(OverlaySurface::Toast, labels);
            let view = view_params_for_panel(Pose::IDENTITY, frame.width_m, frame.height_m);
            self.gpu_timer.begin(TIMED_MENU_PASS);
            self.overlay
                .render_surface(OverlaySurface::Toast, 0, &view, quads);
            self.gpu_timer.end(TIMED_MENU_PASS);
            if let Some(picture) = self.toast_picture.as_mut() {
                picture.painted = Some((quads.to_vec(), labels.to_vec()));
                self.ui_redraw_gen = self.ui_redraw_gen.wrapping_add(1);
            } else {
                return None;
            }
        }
        let picture = self.toast_picture.as_ref()?;
        let texture = picture.target.sample_view();
        let orientation = frame.pose.orientation.normalize();
        Some(PanelSurface {
            texture: [texture; 2],
            texture_size: [picture.size; 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            previous: [texture; 2],
            blend: 1.0,
            center: frame.pose.position,
            right: orientation * Vec3::X * (frame.width_m * 0.5),
            up: orientation * Vec3::Y * (frame.height_m * 0.5),
            mipmapped: false,
            color: PanelColor::default(),
            cutout: true,
            blend_over: true,
            curve: 0.0,
            shade: 1.0,
            opacity: alpha,
        })
    }

    /// The keyboard's quads are in its own frame, so moving or resizing it paints nothing.
    fn paint_keyboard(&mut self, keyboard: &KeyboardView) -> Option<PanelSurface> {
        let (texture_w, texture_h) = desktop_keyboard::texture_size();
        let size = UVec2::new(texture_w, texture_h);
        if self
            .keyboard_picture
            .as_ref()
            .is_none_or(|picture| picture.size != size)
        {
            // Single mip level; the keyboard texture is rendered directly into mip 0 and
            // transitioned to SHADER_READ_ONLY_OPTIMAL by the overlay render pass.
            let target =
                DesktopPictureTarget::new(Rc::clone(&self.gfx_context), size, self.format, 1);
            self.overlay
                .set_targets(OverlaySurface::Keyboard, &[target.vk_image()], size);
            info!("Desktop keyboard is {texture_w}x{texture_h}");
            self.keyboard_picture = Some(KeyboardPicture {
                target,
                size,
                painted_generation: None,
            });
        }
        let unchanged = self
            .keyboard_picture
            .as_ref()
            .is_some_and(|picture| picture.painted_generation == Some(keyboard.visual_generation));
        if !unchanged && let Some(quads) = keyboard.quads.as_deref() {
            let (canvas_w, canvas_h) = desktop_keyboard::canvas_size();
            let view = view_params_for_panel(Pose::IDENTITY, canvas_w, canvas_h);
            self.gpu_timer.begin(TIMED_MENU_PASS);
            self.overlay
                .render_surface(OverlaySurface::Keyboard, 0, &view, quads);
            self.gpu_timer.end(TIMED_MENU_PASS);
            if let Some(picture) = self.keyboard_picture.as_mut() {
                picture.painted_generation = Some(keyboard.visual_generation);
                self.ui_redraw_gen = self.ui_redraw_gen.wrapping_add(1);
            } else {
                return None;
            }
        }
        let picture = self.keyboard_picture.as_ref()?;
        let texture = picture.target.sample_view();
        let orientation = keyboard.pose.orientation.normalize();
        Some(PanelSurface {
            texture: [texture; 2],
            texture_size: [picture.size; 2],
            uv: [[0.0, 0.0, 1.0, 1.0]; 2],
            previous: [texture; 2],
            blend: 1.0,
            center: keyboard.pose.position,
            right: orientation * Vec3::X * (keyboard.width_m * 0.5),
            up: orientation * Vec3::Y * (keyboard.height_m * 0.5),
            mipmapped: picture.target.mipmapped(),
            color: PanelColor::default(),
            cutout: true,
            blend_over: true,
            curve: 0.0,
            shade: 1.0,
            opacity: 1.0,
        })
    }
}

impl Drop for DesktopStreamContext {
    fn drop(&mut self) {
        if self.overlay_mode {
            crate::capture_button::set_overlay_input_captured(false);
            if !self.last_vr_occlusion_quads.is_empty() {
                self.core_context.send_vr_occlusion_mask(Vec::new());
            }
            if !self.last_vr_pc_overlay_panels.is_empty() {
                self.core_context.send_vr_pc_overlay_panels(Vec::new());
            }
            self.core_context.send_desktop_overlay_active(false);
        }
        self.stop_input_thread();
        self.sinks.lock().clear();
    }
}

/// Pixel size of the menu texture. One button row is `MENU_ROW_PX` tall, until the long edge hits
/// the cap.
fn menu_texture_size(width_m: f32, height_m: f32, button_h: f32) -> UVec2 {
    let px_per_m = MENU_ROW_PX / button_h.max(0.001);
    let mut width = (width_m * px_per_m).round() as u32;
    let mut height = (height_m * px_per_m).round() as u32;
    width = width.max(MENU_MIN_EDGE);
    height = height.max(MENU_MIN_EDGE);
    let long = width.max(height);
    if long > MENU_MAX_EDGE {
        let scale = MENU_MAX_EDGE as f32 / long as f32;
        width = ((width as f32) * scale).round() as u32;
        height = ((height as f32) * scale).round() as u32;
    }
    UVec2::new(width.max(2) & !1, height.max(2) & !1)
}

/// A panel rectangle the eye pass draws from the stream texture last copied into `stream`, or for
/// a CRT panel, from its CRT drawn from that texture: `crt[eye]` is the one eye `eye` shows. A
/// fading stream's panel is shown at `now` partway from its previous picture.
fn panel_surface(
    picture: &PanelPicture,
    stream: &StreamPicture,
    crt: [Option<&CrtBake>; 2],
    now: Instant,
) -> Option<PanelSurface> {
    if !stream.ready {
        return None;
    }
    let weight = stream.blend.weight(now);
    let (texture, texture_size, previous, blend, uv, mipmapped, color, cutout) =
        match picture.effect {
            PanelEffect::None => {
                let current = stream.target.sample_view();
                // Fading implies a previous picture; without one the current is never read twice.
                let (previous, blend) = match &stream.previous {
                    Some(previous) => (previous.sample_view(), weight),
                    None => (current, 1.0),
                };
                (
                    [current; 2],
                    [stream.target.size(); 2],
                    [previous; 2],
                    blend,
                    picture.uv,
                    stream.target.mipmapped(),
                    picture.color,
                    false,
                )
            }
            // The whole CRT picture, with the panel's color correction already drawn into it.
            PanelEffect::Crt(_) => {
                let [left, right] = crt.map(|crt| crt.filter(|crt| crt.drawn.is_some()));
                let (left, right) = (left?, right?);
                let texture = [left.target.sample_view(), right.target.sample_view()];
                let texture_size = [left.target.size(), right.target.size()];
                let faded_from = |bake: &CrtBake| {
                    bake.previous
                        .as_ref()
                        .filter(|_| bake.fades)
                        .map(CrtTarget::sample_view)
                };
                let (previous, blend) = match (faded_from(left), faded_from(right)) {
                    (Some(left), Some(right)) => ([left, right], weight),
                    _ => (texture, 1.0),
                };
                let uv = [[0.0, 0.0, 1.0, 1.0]; 2];
                (
                    texture,
                    texture_size,
                    previous,
                    blend,
                    uv,
                    left.target.mipmapped(),
                    PanelColor::default(),
                    true,
                )
            }
        };
    let orientation = picture.pose.orientation.normalize();
    Some(PanelSurface {
        texture,
        texture_size,
        uv,
        previous,
        blend,
        center: picture.pose.position,
        right: orientation * Vec3::X * (picture.width_m * 0.5),
        up: orientation * Vec3::Y * (picture.height_m * 0.5),
        mipmapped,
        color,
        cutout,
        blend_over: false,
        curve: picture.curve,
        shade: picture.shade,
        opacity: picture.opacity,
    })
}

/// The eye whose CRT eye `eye` of `picture` shows: its own where the eyes see different parts of
/// the stream, else eye 0's, drawn once for both.
fn crt_eye(picture: &PanelPicture, eye: usize) -> usize {
    if picture.uv[0] == picture.uv[1] {
        0
    } else {
        eye
    }
}

fn side_name(hand: usize) -> &'static str {
    if hand == 0 { "left" } else { "right" }
}

#[expect(clippy::too_many_arguments)]
fn desktop_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::Vulkan>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: Arc<AtomicU32>,
    running: Arc<RelaxedAtomic>,
    panel: Arc<Mutex<DesktopPanel>>,
    overlay_mode: bool,
    overlay_edit_mode: Arc<std::sync::atomic::AtomicBool>,
    quick_menu: Arc<Mutex<QuickMenu>>,
    pending_quick_actions: Arc<Mutex<Vec<QuickMenuAction>>>,
    dark_room: Arc<std::sync::atomic::AtomicBool>,
    hand_grips: Arc<Mutex<[Option<Pose>; 2]>>,
    wrist_watch: Arc<Mutex<WristWatch>>,
    watch_battery: Arc<Mutex<Option<(u8, bool)>>>,
    watch_trackers: Arc<Mutex<Vec<(&'static str, Option<u8>)>>>,
    watch_controllers: Arc<Mutex<[bool; 2]>>,
    shared_pc_overlay_panels: Arc<Mutex<Vec<balvr_packets::VrPcOverlayPanel>>>,
) {
    let platform = core_ctx.platform();
    let mut last_controller_poses = [Pose::IDENTITY; 2];
    let mut last_palm_poses = [Pose::IDENTITY; 2];
    let mut gestures = [crate::desktop_hands::HandGestures::default(); 2];
    let mut hand_announced = [false; 2];
    let mut head = Pose::IDENTITY;

    // Repeated so a streamer that reconnected, or dropped a packet, still learns it.
    let mut sent_look: Option<(Option<StreamSourceId>, Instant)> = None;
    let mut detail = DetailSteps::new(if overlay_mode {
        &OVERLAY_DETAIL_STEPS
    } else {
        &DETAIL_STEPS
    });
    let mut fovea_steps = DetailSteps::new(&FOVEA_STEPS);
    let mut sent_detail: Option<Instant> = None;
    // What was last sent of each source besides its long side: frame limit, gaze step, in view,
    // and the views its 3D panel splits it into.
    type Sight = (StreamSourceId, Option<u16>, u8, bool, [u8; 2]);
    let mut sent_sight: Vec<Sight> = Vec::new();
    let mut gaze_follow = GazeFollow::default();
    // Coarse resolution/fovea/visibility checks only need ~30 Hz, not 270-360 Hz.
    const SOURCE_NEEDS_INTERVAL: Duration = Duration::from_millis(33);
    const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(5);
    let mut last_needs_check: Option<Instant> = None;
    let mut last_battery_poll: Option<Instant> = None;
    let mut deadline = Instant::now();
    let mut last_iteration = Instant::now();
    while running.value() {
        let pinned_only = overlay_mode && !overlay_edit_mode.load(Ordering::Relaxed);
        let has_pinned = if pinned_only {
            panel.lock().has_pinned_panels()
        } else {
            true
        };
        if last_battery_poll.is_none_or(|at| at.elapsed() >= BATTERY_POLL_INTERVAL)
            && (!pinned_only || wrist_watch.lock().is_visible())
        {
            last_battery_poll = Some(Instant::now());
            #[cfg(target_os = "android")]
            {
                let (gauge, plugged) = balvr_system_info::get_battery_status();
                *watch_battery.lock() =
                    Some(((gauge * 100.0).round().clamp(0.0, 100.0) as u8, plugged));
                if let Some(trackers) = balvr_system_info::pico_motion_trackers() {
                    let list = trackers
                        .into_iter()
                        .map(|t| {
                            let label = match t.position {
                                balvr_common::MotionTrackerPosition::Waist => "W",
                                balvr_common::MotionTrackerPosition::LeftAnkle => "LA",
                                balvr_common::MotionTrackerPosition::RightAnkle => "RA",
                                _ => "T",
                            };
                            let pct = t
                                .battery
                                .map(|b| (b * 100.0).round().clamp(0.0, 100.0) as u8);
                            (label, pct)
                        })
                        .collect();
                    *watch_trackers.lock() = list;
                }
            }
            #[cfg(not(target_os = "android"))]
            {
                let _ = (&watch_battery, &watch_trackers);
            }
        }
        // Ultra-light idle path during VR gameplay (no Edit Mode, no pinned panels):
        // only locate head + left grip at ~25 Hz (no hand skeletons, no eye gaze, no JNI)
        // so Beat Saber and fast VR games have zero tracking/CPU/GPU interference.
        if pinned_only && !has_pinned {
            let iteration = Instant::now();
            let dt = iteration
                .saturating_duration_since(last_iteration)
                .as_secs_f32()
                .min(0.1);
            last_iteration = iteration;
            if let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
            {
                let xr_now = crate::to_xr_time(now);
                if let Ok(loc) = view_reference_space.locate(stage_reference_space, xr_now)
                    && loc
                        .location_flags
                        .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
                {
                    head = crate::from_xr_pose(loc.pose);
                }
                let (left_grip, right_active) = {
                    let int_ctx = interaction_ctx.read();
                    let loc_valid = |hand: usize| {
                        int_ctx.hands_interaction[hand]
                            .grip_space
                            .locate(stage_reference_space, xr_now)
                            .ok()
                            .filter(|loc| {
                                loc.location_flags
                                    .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
                                    && loc
                                        .location_flags
                                        .contains(xr::SpaceLocationFlags::POSITION_VALID)
                            })
                            .map(|loc| crate::from_xr_pose(loc.pose))
                    };
                    (loc_valid(0), loc_valid(1).is_some())
                };
                *watch_controllers.lock() = [left_grip.is_some(), right_active];
                wrist_watch.lock().update(head, None, left_grip, dt);
            }
            let sleep_for = if wrist_watch.lock().is_visible() {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(40)
            };
            thread::sleep(sleep_for);
            deadline = Instant::now();
            continue;
        }
        let frame_interval = crate::stream::input_frame_interval(&refresh_rate);
        let int_ctx = interaction_ctx.read();
        // In VR overlay mode, VR's tracking loop already syncs OpenXR actions at 270-360 Hz.
        if !overlay_mode && let Err(e) = xr_session.sync_actions(&[(&int_ctx.action_set).into()]) {
            // The session can be visible without input focus.
            error!("Cannot sync actions: {e}");
            drop(int_ctx);
            thread::sleep(frame_interval);
            continue;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll input: invalid time");
            drop(int_ctx);
            thread::sleep(frame_interval);
            continue;
        };

        if let Ok(location) =
            view_reference_space.locate(stage_reference_space, crate::to_xr_time(now))
            && location
                .location_flags
                .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
        {
            head = crate::from_xr_pose(location.pose);
        }

        let mut grips = [None; 2];
        let mut aims = [None; 2];
        let mut grab_aims = [None; 2];
        let mut tips = [None; 2];
        let mut trigger = [false; 2];
        let mut squeeze = [false; 2];
        let mut stick = [Vec2::ZERO; 2];
        let mut thumb = [false; 2];
        let mut menu = false;
        // The loop polls at a third of the frame interval; integrate over the real step,
        // capped so returning from an unfocused pause does not jump held panels.
        let iteration = Instant::now();
        let dt = iteration
            .saturating_duration_since(last_iteration)
            .as_secs_f32()
            .min(0.1);
        last_iteration = iteration;
        let mut right_trigger_raw = false;
        if pinned_only {
            // Track grip poses for hand-anchored pinned panels without capturing VR inputs.
            for hand in 0..2 {
                let data = interaction::get_hand_data(
                    &xr_session,
                    platform,
                    stage_reference_space,
                    now,
                    &int_ctx.hands_interaction[hand],
                    &mut last_controller_poses[hand],
                    &mut last_palm_poses[hand],
                    false,
                );
                grips[hand] = data.grip_motion.map(|motion| motion.pose);
            }
        } else {
            for hand in 0..2 {
                let data = interaction::get_hand_data(
                    &xr_session,
                    platform,
                    stage_reference_space,
                    now,
                    &int_ctx.hands_interaction[hand],
                    &mut last_controller_poses[hand],
                    &mut last_palm_poses[hand],
                    true,
                );
                let controller_aim = data.raw_aim_motion.map(|m| m.pose).or_else(|| {
                    interaction::aim_pose(
                        &xr_session,
                        &int_ctx.hands_interaction[hand],
                        stage_reference_space,
                        now,
                    )
                });
                let right = hand == 1;
                let gesture = if controller_aim.is_some() {
                    gestures[hand].lost();
                    if hand_announced[hand] {
                        info!("Desktop hand {} is holding a controller", side_name(hand));
                        hand_announced[hand] = false;
                    }
                    None
                } else if let Some(joints) = data.skeleton_joints {
                    if !hand_announced[hand] {
                        info!("Desktop hand {} is tracking", side_name(hand));
                        hand_announced[hand] = true;
                    }
                    gestures[hand].update(&joints, head, dt)
                } else {
                    if hand_announced[hand] {
                        info!("Desktop hand {} lost", side_name(hand));
                        hand_announced[hand] = false;
                    }
                    gestures[hand].lost();
                    None
                };
                let trigger_down =
                    interaction::trigger_pulled(&xr_session, &int_ctx.button_actions, right);
                if right {
                    right_trigger_raw = trigger_down;
                }
                let side = crate::desktop_hands::side_input(
                    controller_aim,
                    data.grip_motion.map(|_| last_controller_poses[hand]),
                    trigger_down && !(right && crate::capture_button::is_held()),
                    interaction::squeeze_held(&xr_session, &int_ctx.button_actions, right),
                    interaction::thumbstick(&xr_session, &int_ctx.button_actions, right),
                    interaction::thumb_on_buttons(&xr_session, &int_ctx.button_actions, right),
                    gesture,
                );
                grips[hand] = side.grip;
                aims[hand] = side.aim;
                grab_aims[hand] = side.grab_aim;
                tips[hand] = side.tip;
                trigger[hand] = side.trigger;
                squeeze[hand] = side.squeeze;
                stick[hand] = side.stick;
                thumb[hand] = side.thumb;
                menu |= side.menu;
            }
        }
        let gaze = interaction::eye_gaze_pose(
            &xr_session,
            platform,
            &int_ctx.face_sources,
            stage_reference_space,
            view_reference_space,
            head,
            now,
        );
        if !overlay_mode {
            crate::capture_button::set_left_trigger_down(interaction::trigger_pulled(
                &xr_session,
                &int_ctx.button_actions,
                false,
            ));
            crate::capture_button::set_right_trigger_down(right_trigger_raw);
            crate::capture_button::set_primary_button_down(interaction::any_primary_clicked(
                &xr_session,
                &int_ctx.button_actions,
            ));
            crate::capture_button::set_secondary_button_down(interaction::any_secondary_clicked(
                &xr_session,
                &int_ctx.button_actions,
            ));
        }
        drop(int_ctx);

        *hand_grips.lock() = grips;
        *watch_controllers.lock() = [grips[0].is_some(), grips[1].is_some()];
        // Update Glanceable Wrist Watch HUD (works in both VR gameplay and Desktop Mode).
        wrist_watch.lock().update(head, gaze, grips[0], dt);
        if pinned_only && !has_pinned {
            // No Edit Mode and no pinned panels: skip panel/sidecar updates and sleep ~20 ms
            // (or frame_interval while the watch is visible for smooth 90 Hz wrist tracking).
            let sleep_for = if wrist_watch.lock().is_visible() {
                frame_interval
            } else {
                Duration::from_millis(20)
            };
            thread::sleep(sleep_for);
            deadline = Instant::now();
            continue;
        }
        let now_instant = Instant::now();
        let should_check_needs =
            last_needs_check.is_none_or(|at| at.elapsed() >= SOURCE_NEEDS_INTERVAL);
        // Drain panel outputs under a short lock and release `panel` BEFORE any OpenXR haptics or
        // blocking TCP control sends so network hiccups never stall the 90 Hz render thread.
        let (
            pointers,
            cursor,
            scroll,
            selections,
            closed_panels,
            player_controls,
            key_events,
            clicks,
            look,
            gaze_focus,
            needs,
            grabbed_pc_pose,
        ) = {
            let mut panel = panel.lock();
            panel.set_clock(now_instant);
            panel.set_gaze(gaze);
            let qm_hit = if !pinned_only {
                let qm_state = QuickMenuState {
                    overlay_mode,
                    dark_room: !overlay_mode && dark_room.load(Ordering::Relaxed),
                    keyboard_shown: panel.keyboard_shown(),
                };
                let (hit, action) = quick_menu.lock().poll(qm_state, aims, trigger);
                if let Some(action) = action {
                    pending_quick_actions.lock().push(action);
                }
                hit
            } else {
                false
            };
            let (
                pointers,
                cursor,
                scroll,
                selections,
                closed_panels,
                player_controls,
                key_events,
                clicks,
            ) = if pinned_only {
                panel.update_anchors(head, grips);
                (
                    Vec::new(),
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                // A fist has no click ray, but the grab still needs the ray it closed on.
                panel.set_aims(grab_aims);
                panel.set_hand_tips(tips);
                panel.update(head, grips, squeeze, stick, dt);
                if menu {
                    quick_menu.lock().close();
                    panel.toggle_menu();
                    info!("Thumb-ring pinch: panel menu");
                }
                let panel_trigger = if qm_hit { [false; 2] } else { trigger };
                (
                    panel.poll_pointer(aims, panel_trigger, thumb),
                    if qm_hit {
                        None
                    } else {
                        panel.poll_cursor(aims)
                    },
                    if qm_hit {
                        None
                    } else {
                        panel.poll_scroll(aims, stick, dt)
                    },
                    panel.take_selections(),
                    panel.take_closed_panels(),
                    panel.take_player_controls(),
                    panel.take_key_events(),
                    panel.take_key_haptics(),
                )
            };
            let look = panel.looked_source();
            let gaze_focus = panel.gaze_focus();
            let needs = should_check_needs.then(|| panel.source_needs());
            let grabbed_pc_pose = if overlay_mode && !pinned_only {
                panel.grabbed_panel_pose()
            } else {
                None
            };
            (
                pointers,
                cursor,
                scroll,
                selections,
                closed_panels,
                player_controls,
                key_events,
                clicks,
                look,
                gaze_focus,
                needs,
                grabbed_pc_pose,
            )
        };

        if let Some((grab_id, pose, w, h, curve, opacity)) = grabbed_pc_pose {
            let updated = {
                let mut list = shared_pc_overlay_panels.lock();
                if let Some(entry) = list.iter_mut().find(|p| p.panel_id == grab_id) {
                    entry.position = pose.position.to_array();
                    entry.orientation = pose.orientation.to_array();
                    entry.size = [w, h];
                    entry.curve = curve;
                    entry.opacity = opacity;
                    Some(list.clone())
                } else {
                    None
                }
            };
            if let Some(panels) = updated {
                core_ctx.send_vr_pc_overlay_panels(panels);
            }
        }

        for pointer in pointers {
            core_ctx.send_desktop_pointer(pointer);
        }
        if let Some(cursor) = cursor {
            core_ctx.send_desktop_cursor(cursor);
        }
        if let Some(scroll) = scroll {
            core_ctx.send_desktop_scroll(scroll);
        }
        if !overlay_mode {
            for select in selections {
                core_ctx.send_desktop_select(select);
            }
            for closed in closed_panels {
                core_ctx.send_desktop_close_panel(closed);
            }
        }
        for control in player_controls {
            core_ctx.send_desktop_player(control);
        }
        for key in key_events {
            core_ctx.send_desktop_key(key);
        }
        if !clicks.is_empty() {
            let int_ctx = interaction_ctx.read();
            for hand in clicks {
                int_ctx.hands_interaction[hand]
                    .vibration_action
                    .apply_feedback(
                        &xr_session,
                        xr::Path::NULL,
                        &xr::HapticVibration::new()
                            .amplitude(KEY_CLICK_AMPLITUDE)
                            .frequency(xr::FREQUENCY_UNSPECIFIED)
                            .duration(xr::Duration::from_nanos(KEY_CLICK.as_nanos() as i64)),
                    )
                    .ok();
            }
        }
        if sent_look.is_none_or(|(sent, at)| sent != look || at.elapsed() >= LOOK_RESEND) {
            core_ctx.send_desktop_look(look);
            sent_look = Some((look, Instant::now()));
        }
        if let Some(gaze) = gaze_follow.update(gaze_focus, Instant::now()) {
            core_ctx.send_desktop_gaze(gaze);
        }
        if let Some(needs) = needs {
            last_needs_check = Some(now_instant);
            // With eye tracking, a panel the eyes are away from needs fewer pixels.
            let needed: Vec<(StreamSourceId, f32, f32)> = needs
                .iter()
                .map(|need| {
                    let full = need.span.to_degrees() * DETAIL_PX_PER_DEGREE;
                    (need.source, full * need.density, full)
                })
                .collect();
            let foveas: Vec<(StreamSourceId, f32, f32)> = needs
                .iter()
                .filter_map(|need| {
                    let fovea = need.fovea? * 1000.0;
                    Some((need.source, fovea, fovea))
                })
                .collect();
            let checked = Instant::now();
            let detail_moved = detail.update(&needed, checked);
            if detail_moved {
                info!("Desktop panels need long sides {:?}", detail.list());
            }
            let fovea_moved = fovea_steps.update(&foveas, checked);
            if fovea_moved {
                info!(
                    "Desktop eyes see sharply, in thousandths of a long side {:?}",
                    fovea_steps.list()
                );
            }
            let mut changed = detail_moved || fovea_moved;
            let sight: Vec<Sight> = needs
                .iter()
                .map(|need| {
                    let gaze = gaze_step(need.gaze_angle);
                    (need.source, need.max_fps, gaze, need.in_view, need.views)
                })
                .collect();
            if sight != sent_sight {
                let limits = |sight: &[Sight]| {
                    sight
                        .iter()
                        .filter_map(|&(source, max_fps, ..)| Some((source, max_fps?)))
                        .collect::<Vec<_>>()
                };
                let hidden = |sight: &[Sight]| {
                    sight
                        .iter()
                        .filter(|&&(.., in_view, _)| !in_view)
                        .map(|&(source, ..)| source)
                        .collect::<Vec<_>>()
                };
                let stereo = |sight: &[Sight]| {
                    sight
                        .iter()
                        .filter(|&&(.., views)| views != [1, 1])
                        .map(|&(source, .., views)| (source, views))
                        .collect::<Vec<_>>()
                };
                if limits(&sight) != limits(&sent_sight) {
                    info!("Desktop panels limit frame rates {:?}", limits(&sight));
                }
                if hidden(&sight) != hidden(&sent_sight) {
                    info!("Desktop sources out of view {:?}", hidden(&sight));
                }
                if stereo(&sight) != stereo(&sent_sight) {
                    info!("Desktop sources shown in 3D {:?}", stereo(&sight));
                }
                sent_sight = sight;
                changed = true;
            }
            if changed || sent_detail.is_some_and(|at| at.elapsed() >= LOOK_RESEND) {
                let details = detail
                    .list()
                    .into_iter()
                    .filter_map(|(source, long_side)| {
                        let need = needs.iter().find(|need| need.source == source)?;
                        Some(DesktopSourceDetail {
                            source,
                            long_side,
                            max_fps: need.max_fps,
                            gaze_deg: gaze_step(need.gaze_angle),
                            in_view: need.in_view,
                            views: need.views,
                            fovea: fovea_steps.step(source).map(|step| step as u16),
                        })
                    })
                    .collect();
                core_ctx.send_desktop_detail(details);
                sent_detail = Some(checked);
            }
        }

        crate::stream::sleep_until_next_input_poll(&mut deadline, frame_interval);
    }
}

/// `angle`, in radians, as whole degrees in steps of 5, so the gaze's small movements do not
/// change what is sent.
fn gaze_step(angle: f32) -> u8 {
    ((angle.to_degrees() / 5.0).round() * 5.0).clamp(0.0, 180.0) as u8
}

/// Whether `gaze` is away from `from`: onto or off a panel, on another source, or more than
/// `fraction` of the sharp radius from it.
fn gaze_moved(from: Option<DesktopGaze>, gaze: Option<DesktopGaze>, fraction: f32) -> bool {
    match (from, gaze) {
        (Some(from), Some(gaze)) => {
            let limit = from.radius * fraction;
            from.source != gaze.source
                || (from.x - gaze.x).abs().max((from.y - gaze.y).abs()) > limit
                || (from.radius - gaze.radius).abs() > limit
        }
        (from, gaze) => from.is_some() != gaze.is_some(),
    }
}

/// When the streamer learns where the eyes are. A fixation is sent once the eyes rest half the
/// sharp radius from the last point sent. A point that keeps moving past a saccade, carried by a
/// head turn or by the eyes following something, is sent as it goes, every `SWEEP_INTERVAL`. The
/// streamer moves a foveated picture's full-resolution region only when the point nears the
/// region's edge, as each move encodes the whole picture again.
#[derive(Default)]
struct GazeFollow {
    /// The point last sent, and when.
    sent: Option<(Option<DesktopGaze>, Instant)>,
    /// Where the eyes have stayed, within a quarter of the sharp radius, and since when.
    resting: Option<(Option<DesktopGaze>, Instant)>,
    /// Since when the eyes have not rested, while they move.
    moving: Option<Instant>,
}

impl GazeFollow {
    /// The point to send now, if any. The sent one is repeated every `LOOK_RESEND`, so a
    /// streamer that reconnected or dropped a packet still learns it.
    fn update(&mut self, gaze: Option<DesktopGaze>, now: Instant) -> Option<Option<DesktopGaze>> {
        let Some((sent, sent_at)) = self.sent else {
            self.sent = Some((gaze, now));
            self.resting = Some((gaze, now));
            return Some(gaze);
        };
        let (rested, left) = match self.resting {
            Some((resting, since)) if !gaze_moved(resting, gaze, 0.25) => {
                (now.duration_since(since) >= GAZE_DWELL, false)
            }
            _ => {
                self.resting = Some((gaze, now));
                self.moving.get_or_insert(now);
                (false, true)
            }
        };
        if rested {
            self.moving = None;
        }
        // Still leaving where it was, longer than a saccade takes to land.
        let sweeping = left
            && self
                .moving
                .is_some_and(|since| now.duration_since(since) >= SACCADE_TIME)
            && now.duration_since(sent_at) >= SWEEP_INTERVAL
            && gaze_moved(sent, gaze, 0.25);
        if sweeping || rested && gaze_moved(sent, gaze, 0.5) {
            self.sent = Some((gaze, now));
            return Some(gaze);
        }
        if now.duration_since(sent_at) >= LOOK_RESEND {
            self.sent = Some((sent, now));
            return Some(sent);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_menu_texture_keeps_a_button_row_at_the_target_height() {
        let size = menu_texture_size(1.28, 0.72, 0.056);
        let row = size.y as f32 * 0.056 / 0.72;
        assert!((row - MENU_ROW_PX).abs() < 1.0, "{row}");
        assert!(size.x <= MENU_MAX_EDGE && size.y <= MENU_MAX_EDGE);

        let capped = menu_texture_size(12.0, 6.75, 0.056);
        assert_eq!(capped.x.max(capped.y), MENU_MAX_EDGE & !1);
    }

    #[test]
    fn a_decoded_frame_goes_to_the_picture_its_buffer_fits() {
        let shown = UVec2::new(2560, 1440);
        let pending = UVec2::new(2560, 1392);
        // An old frame still in the decoder fits only the shown picture.
        assert!(!holds_pending(Some(shown), shown, pending));
        // A new frame, exact or padded to a 32-row alignment, is the pending picture's.
        assert!(holds_pending(Some(pending), shown, pending));
        assert!(holds_pending(Some(UVec2::new(2560, 1408)), shown, pending));
        // Growing: a padded new frame covers the old picture too but with more padding.
        assert!(holds_pending(Some(UVec2::new(2560, 1472)), pending, shown));
        assert!(!holds_pending(Some(UVec2::new(2560, 1408)), pending, shown));
        // A narrower picture with the decoder's width padding is still told apart by size.
        let narrow = UVec2::new(2464, 2560);
        assert!(holds_pending(Some(UVec2::new(2560, 2560)), shown, narrow));
        // Unknown size: the stream has moved on, so the new picture takes it.
        assert!(holds_pending(None, shown, pending));
    }

    #[test]
    fn a_detail_step_rises_at_once_and_falls_only_after_a_steady_drop() {
        let source = StreamSourceId::Monitor(0);
        let start = Instant::now();
        let mut detail = DetailSteps::new(&DETAIL_STEPS);
        // 1500 stream pixels: the 1920 step.
        assert!(detail.update(&[(source, 1500.0, 1500.0)], start));
        assert_eq!(detail.list(), vec![(source, 1920)]);

        // Leaning in needs 2560 at once.
        assert!(detail.update(&[(source, 2200.0, 2200.0)], start));
        assert_eq!(detail.list(), vec![(source, 2560)]);

        // 1900 fits 1920, but not with the drop's headroom: no drop.
        assert!(!detail.update(&[(source, 1900.0, 1900.0)], start + DETAIL_DROP_DELAY * 2));
        assert_eq!(detail.list(), vec![(source, 2560)]);

        // Well below from the panel's span, the step drops once `DETAIL_DROP_DELAY` has passed, to
        // the step that holds the need with the drop's headroom: 900 / 0.8 = 1125, so 1280.
        let far = start + Duration::from_secs(10);
        assert!(!detail.update(&[(source, 900.0, 900.0)], far));
        assert!(!detail.update(&[(source, 900.0, 900.0)], far + DETAIL_DROP_DELAY / 2));
        assert!(detail.update(&[(source, 900.0, 900.0)], far + DETAIL_DROP_DELAY));
        assert_eq!(detail.list(), vec![(source, 1280)]);

        // Looking back raises it at once; looking away again, while the panel's span still needs
        // 2560, waits the longer gaze hold before dropping a step.
        let back = far + Duration::from_secs(10);
        assert!(detail.update(&[(source, 2200.0, 2200.0)], back));
        assert_eq!(detail.list(), vec![(source, 2560)]);
        assert!(!detail.update(&[(source, 1320.0, 2200.0)], back));
        assert!(!detail.update(&[(source, 1320.0, 2200.0)], back + DETAIL_DROP_DELAY));
        assert!(detail.update(&[(source, 1320.0, 2200.0)], back + GAZE_DETAIL_DROP_DELAY));
        assert_eq!(detail.list(), vec![(source, 1920)]);

        // A source no panel shows any more is a change.
        assert!(detail.update(&[], back + GAZE_DETAIL_DROP_DELAY));
        assert!(detail.list().is_empty());
    }

    #[test]
    fn the_sharp_radius_steps_up_at_once_and_down_after_a_hold() {
        let source = StreamSourceId::Monitor(0);
        let start = Instant::now();
        let mut fovea = DetailSteps::new(&FOVEA_STEPS);
        // A 51° panel: 8° is 157 thousandths of its long side, so the 186 step.
        assert!(fovea.update(&[(source, 157.0, 157.0)], start));
        assert_eq!(fovea.list(), vec![(source, 186)]);

        // A closer panel needs more of its picture sharp, at once.
        assert!(fovea.update(&[(source, 250.0, 250.0)], start));
        assert_eq!(fovea.list(), vec![(source, 291)]);

        // Backing off to 120 fits 149, but 120 / 0.8 needs 186: that is where it drops to, and
        // only once the hold has passed.
        let later = start + Duration::from_secs(10);
        assert!(!fovea.update(&[(source, 120.0, 120.0)], later));
        assert!(fovea.update(&[(source, 120.0, 120.0)], later + DETAIL_DROP_DELAY));
        assert_eq!(fovea.list(), vec![(source, 186)]);
    }

    #[test]
    fn the_encoders_focus_follows_where_the_eyes_rest_not_their_path() {
        let at = |x: f32| {
            Some(DesktopGaze {
                source: StreamSourceId::Monitor(0),
                x,
                y: 0.5,
                radius: 0.2,
            })
        };
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        let mut follow = GazeFollow::default();
        assert_eq!(follow.update(at(0.2), ms(0)), Some(at(0.2)));
        // Tremor within a quarter of the radius is never sent.
        assert_eq!(follow.update(at(0.23), ms(50)), None);
        // A saccade sweeping across is not sent while it moves...
        for (step, x) in [0.35, 0.45, 0.55, 0.62].into_iter().enumerate() {
            assert_eq!(follow.update(at(x), ms(100 + 20 * step as u64)), None);
        }
        // ...and where it lands is, once the eyes rested there long enough: 160 ms is where it
        // landed, 20 ms later it is sent.
        assert_eq!(follow.update(at(0.63), ms(190)), Some(at(0.63)));
        // Settling within a quarter of the radius sends nothing more.
        assert_eq!(follow.update(at(0.61), ms(200)), None);
        assert_eq!(follow.update(at(0.62), ms(210)), None);
        assert_eq!(follow.update(at(0.62), ms(300)), None);
        // The sent focus is repeated each second.
        assert_eq!(follow.update(at(0.64), ms(1210)), Some(at(0.63)));
    }

    #[test]
    fn a_point_a_head_turn_carries_is_sent_as_it_goes() {
        let at = |x: f32| {
            Some(DesktopGaze {
                source: StreamSourceId::Monitor(0),
                x,
                y: 0.5,
                radius: 0.2,
            })
        };
        let start = Instant::now();
        let ms = |ms: u64| start + Duration::from_millis(ms);
        let mut follow = GazeFollow::default();
        follow.update(at(0.2), ms(0));
        // The head sweeps the point across at 3 hundredths every 10 ms, more than a quarter of the
        // radius in a dwell, and stops at 0.74.
        let sent: Vec<u64> = (1..=18u64)
            .filter(|step| {
                follow
                    .update(at(0.2 + 0.03 * *step as f32), ms(10 * step))
                    .is_some()
            })
            .map(|step| 10 * step)
            .collect();
        // Nothing before a saccade would have landed, then the point as it goes.
        assert_eq!(sent, [100, 160]);
        // Once it rests near where it was last sent, nothing more.
        assert_eq!(follow.update(at(0.74), ms(200)), None);
    }

    #[test]
    fn a_slow_stream_fades_over_its_frame_interval() {
        let display = 1.0 / 90.0;
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut blend = FrameBlend::default();
        // Nothing to measure from the first picture.
        blend.arrive(at(0));
        assert!(!blend.blending(display));
        assert_eq!(blend.weight(at(10)), 1.0);

        // 30 fps on a 90 Hz display.
        for ms in [33, 66, 100, 133] {
            blend.arrive(at(ms));
        }
        assert!(blend.blending(display));
        blend.fading = true;
        assert_eq!(blend.weight(at(133)), 0.0);
        let half = blend.weight(at(150));
        assert!((half - 0.5).abs() < 0.05, "{half}");
        assert_eq!(blend.weight(at(200)), 1.0);

        // Two pictures one display frame apart, as pictures are taken once a frame, do not stop
        // a stream at 30 fps.
        blend.arrive(at(144));
        assert!(blend.blending(display) && blend.follows());
        // The picture after a pause has nothing to fade from, but the stream still blends.
        blend.arrive(at(2000));
        assert!(blend.blending(display) && !blend.follows());
        // Back at the display rate for a while, it stops.
        for frame in 1..=3 {
            blend.arrive(at(2000 + frame * 11));
        }
        assert!(blend.blending(display));
        for frame in 4..=10 {
            blend.arrive(at(2000 + frame * 11));
        }
        assert!(!blend.blending(display));
        // A stream at the display rate never blends.
        let mut fast = FrameBlend::default();
        for frame in 0..20 {
            fast.arrive(at(frame * 11));
        }
        assert!(!fast.blending(display));
        // 60 fps content on a 90 Hz display lands one and two display frames apart, averaging
        // 1.5: it never starts.
        let mut sixty = FrameBlend::default();
        let mut ms = 0;
        for frame in 0..40 {
            ms += if frame % 2 == 0 { 22 } else { 11 };
            sixty.arrive(at(ms));
            assert!(!sixty.blending(display), "frame {frame}");
        }
    }

    #[test]
    fn a_crt_target_holds_full_pitch_on_glances_and_thins_after_looking_away() {
        let crt = balvr_graphics::CrtEffect {
            lines: 390.0,
            scanlines: 0.6,
            mask: 0.3,
            curvature: 0.3,
            glow: 0.2,
            vignette: 0.3,
        };
        let aspect = 16.0 / 9.0;
        let full_long = CrtTarget::size_for(&crt, aspect).max_element() as f32;
        let full_px = (51.0 * DETAIL_PX_PER_DEGREE).min(full_long);
        let start = Instant::now();
        let mut steps = DetailSteps::new(&CRT_STEPS);

        steps.update(&[(5u64, full_px, full_px)], start);
        assert_eq!(
            CrtTarget::size_for_capped(&crt, aspect, steps.step(5).unwrap()),
            UVec2::new(2080, 1170)
        );

        // Looking 30° away cuts CRT density to a third (~693 px), well below 960, but holds for
        // `GAZE_DETAIL_DROP_DELAY` so a brief glance does not reallocate the CRT target.
        let away_px = full_px * crate::desktop_panel::crt_peripheral_density(30f32.to_radians());
        steps.update(&[(5, away_px, full_px)], start + Duration::from_millis(100));
        steps.update(
            &[(5, away_px, full_px)],
            start + Duration::from_millis(100) + DETAIL_DROP_DELAY,
        );
        assert_eq!(
            CrtTarget::size_for_capped(&crt, aspect, steps.step(5).unwrap()),
            UVec2::new(2080, 1170)
        );

        steps.update(
            &[(5, away_px, full_px)],
            start + Duration::from_millis(100) + GAZE_DETAIL_DROP_DELAY,
        );
        assert_eq!(
            CrtTarget::size_for_capped(&crt, aspect, steps.step(5).unwrap()),
            UVec2::new(960, 540)
        );

        // Looking back restores full scanline resolution on that very frame.
        steps.update(&[(5, full_px, full_px)], start + Duration::from_secs(6));
        assert_eq!(
            CrtTarget::size_for_capped(&crt, aspect, steps.step(5).unwrap()),
            UVec2::new(2080, 1170)
        );
    }
}
