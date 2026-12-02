//! Headset session for desktop capture. This process listens for the headset itself, so
//! SteamVR does not have to be running. The desktops and windows the headset's panels show are
//! encoded into numbered desktop video streams, laid out by `DesktopSettings.picture.layout`.

use crate::{
    desktop_bitrate::{self, Attention, StreamBytes, StreamDemand, StreamSight, UsageMeter},
    desktop_encoder::{self, DesktopEncoder, DesktopPicture, DesktopRegion},
    desktop_foveation::{region_move, sized_to_fovea, view_focus, views_foveation},
    desktop_video::stereo_layout,
    encoder_ffi,
};
use balvr_common::{error, info, parking_lot::Mutex, warn};
use balvr_filesystem as afs;
use balvr_packets::{
    DesktopGaze, DesktopKey, DesktopPlaybackState, DesktopPlayerCommand, DesktopPlayerState,
    DesktopShowSource, DesktopSourceDetail, DesktopSourceInfo, DesktopStreamInfo, DesktopStreams,
    StreamSourceId,
};
use balvr_server_core::{DesktopServerConfig, ServerCoreContext, ServerCoreEvent, StreamerKind};
use balvr_session::{AppSettings, CodecType, DesktopSettings, DesktopStreamLayout};
use std::{
    collections::{BTreeMap, HashMap},
    mem,
    path::PathBuf,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
        },
        System::Threading::{AttachThreadInput, CreateMutexW, GetCurrentThreadId},
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC_EX, MOUSEEVENTF_HWHEEL,
                MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN,
                MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW, SendInput,
                VIRTUAL_KEY, VK_APPS, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_HOME, VK_INSERT,
                VK_LEFT, VK_LWIN, VK_NEXT, VK_NUMLOCK, VK_PRIOR, VK_RCONTROL, VK_RIGHT, VK_RMENU,
                VK_RWIN, VK_SNAPSHOT, VK_UP,
            },
            WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongW,
                GetWindowPlacement, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
                HWND_TOP, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, SW_RESTORE,
                SWP_ASYNCWINDOWPOS, SWP_NOMOVE, SWP_NOSIZE, SetCursorPos, SetForegroundWindow,
                SetWindowPos, ShowWindowAsync, WINDOWPLACEMENT, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
            },
        },
    },
    core::{BOOL, PCWSTR},
};

/// How often the list of desktops and windows is read again.
const CATALOG_INTERVAL: Duration = Duration::from_millis(500);

/// How often the headset hears where every open video's playback is, while one is open.
const PLAYER_STATE_INTERVAL: Duration = Duration::from_millis(250);

/// Longest the capture thread sleeps, so it notices a stop or a first panel soon.
const IDLE_WAIT: Duration = Duration::from_millis(50);

/// Picture edges are multiples of this. Encoders and headset decoders work in 16-pixel blocks,
/// so an aligned picture is never padded and cropped.
const PICTURE_ALIGN: u32 = 16;

/// How often each stream's bitrate is measured and the split worked out again. A look that
/// settles on another source splits again at once.
const REBALANCE_INTERVAL: Duration = Duration::from_millis(250);

/// A stream's encoder is given a new bitrate only when its share moved by this fraction.
const RATE_STEP: f64 = 0.25;

/// Whether a due background stream is encoded now.
///
/// It encodes when its recent encodes fit in the gap before the looked-at stream's next frame.
/// A picture that never fits, such as a video whose every frame changes, still encodes once it
/// has waited its own frame period, so it runs at its cap instead of a freeze floor.
fn background_encode_now(
    gap: Duration,
    cost: Duration,
    overdue: Duration,
    period: Duration,
) -> bool {
    gap >= cost || overdue >= period
}

/// Next scheduled tick for a stream encoded or checked at `now`. Keeps the stream's phase when on
/// time, skips missed ticks to `now + period` when more than a period overdue (avoiding immediate
/// back-to-back re-encoding), and never drifts past `now + period` when a window-driven frame
/// encodes early.
fn advance_due(next_due: Instant, now: Instant, period: Duration) -> Instant {
    let candidate = next_due + period;
    if candidate <= now {
        now + period
    } else {
        candidate.min(now + period)
    }
}

/// Earliest `Instant` the next window-driven frame of a stream with `period` may encode after
/// encoding one at `now`. Up to a fifth of a period of idle time is banked so a frame arriving a
/// couple of milliseconds early from OS jitter still encodes at once, while a faster window never
/// averages above `1 / period`.
fn next_frame_pace(pace: Option<Instant>, now: Instant, period: Duration) -> Instant {
    let slack = period.mul_f32(0.2);
    let floor = now.checked_sub(slack).unwrap_or(now);
    pace.map_or(floor, |pace| pace.max(floor)) + period
}

/// Capture timestamps count from here, so every picture's timestamp is later than the last.
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

trait DesktopSessionSink: Send + Sync {
    fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8>;
    fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        nal: Vec<u8>,
    );
    fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>);
    fn send_desktop_player_states(&self, states: Vec<DesktopPlayerState>);
    fn show_desktop_source(&self, show: DesktopShowSource);
    fn publish_desktop_streams(&self, streams: DesktopStreams);
    fn publish_pc_composite_textures(
        &self,
        _textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo>,
    ) {
    }
    fn desktop_bitrate_bps(&self) -> u64;
}

impl DesktopSessionSink for ServerCoreContext {
    fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8> {
        ServerCoreContext::alloc_video_payload(self, data)
    }

    fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        nal: Vec<u8>,
    ) {
        ServerCoreContext::send_desktop_video(
            self,
            stream,
            timestamp,
            is_idr,
            is_frame_complete,
            foveation_center,
            nal,
        );
    }

    fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        ServerCoreContext::set_desktop_decoder_config(self, stream, codec, config_nal);
    }

    fn send_desktop_player_states(&self, states: Vec<DesktopPlayerState>) {
        ServerCoreContext::send_desktop_player_states(self, states);
    }

    fn show_desktop_source(&self, show: DesktopShowSource) {
        ServerCoreContext::show_desktop_source(self, show);
    }

    fn publish_desktop_streams(&self, streams: DesktopStreams) {
        ServerCoreContext::publish_desktop_streams(self, streams);
    }

    fn desktop_bitrate_bps(&self) -> u64 {
        ServerCoreContext::desktop_bitrate_bps(self)
    }
}

struct OverlayIpcSink {
    writer: Mutex<std::io::BufWriter<std::net::TcpStream>>,
    bitrate_bps: AtomicU64,
}

impl DesktopSessionSink for OverlayIpcSink {
    fn alloc_video_payload(&self, data: &[u8]) -> Vec<u8> {
        data.to_vec()
    }

    fn send_desktop_video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        nal: Vec<u8>,
    ) {
        let _ = balvr_packets::overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &balvr_packets::overlay_ipc::OverlayIpcToServer::Video {
                stream,
                timestamp_us: u64::try_from(timestamp.as_micros()).unwrap_or(u64::MAX),
                is_idr,
                is_frame_complete,
                foveation_center,
                nal,
            },
        );
    }

    fn set_desktop_decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        let _ = balvr_packets::overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &balvr_packets::overlay_ipc::OverlayIpcToServer::DecoderConfig {
                stream,
                codec,
                config_nal,
            },
        );
    }

    fn send_desktop_player_states(&self, states: Vec<DesktopPlayerState>) {
        let _ = balvr_packets::overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &balvr_packets::overlay_ipc::OverlayIpcToServer::Players(states),
        );
    }

    fn show_desktop_source(&self, show: DesktopShowSource) {
        let _ = balvr_packets::overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &balvr_packets::overlay_ipc::OverlayIpcToServer::ShowSource(show),
        );
    }

    fn publish_desktop_streams(&self, streams: DesktopStreams) {
        let _ = balvr_packets::overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &balvr_packets::overlay_ipc::OverlayIpcToServer::Streams(streams),
        );
    }

    fn publish_pc_composite_textures(
        &self,
        textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo>,
    ) {
        let _ = balvr_packets::overlay_ipc::write_to_server(
            &mut *self.writer.lock(),
            &balvr_packets::overlay_ipc::OverlayIpcToServer::PcCompositeTextures(textures),
        );
    }

    fn desktop_bitrate_bps(&self) -> u64 {
        self.bitrate_bps.load(Ordering::Relaxed)
    }
}

struct DesktopVideo {
    context: Arc<dyn DesktopSessionSink>,
    bytes: Arc<StreamBytes>,
}

impl encoder_ffi::DesktopSink for DesktopVideo {
    fn alloc_payload(&self, data: &[u8]) -> Vec<u8> {
        self.context.alloc_video_payload(data)
    }

    fn video(
        &self,
        stream: u8,
        timestamp: Duration,
        is_idr: bool,
        is_frame_complete: bool,
        foveation_center: Option<[f32; 2]>,
        nal: Vec<u8>,
    ) {
        self.bytes.add(stream, nal.len(), is_frame_complete);
        self.context.send_desktop_video(
            stream,
            timestamp,
            is_idr,
            is_frame_complete,
            foveation_center,
            nal,
        );
    }

    fn decoder_config(&self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        self.context
            .set_desktop_decoder_config(stream, codec, config_nal);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoLoadState {
    Loading,
    ReadyPendingAnnounce { width: u32, height: u32 },
    Announced { width: u32, height: u32 },
}

impl VideoLoadState {
    fn size(self) -> Option<(u32, u32)> {
        match self {
            Self::Loading => None,
            Self::ReadyPendingAnnounce { width, height } | Self::Announced { width, height } => {
                Some((width, height))
            }
        }
    }
}

/// A video file the streamer plays, shown like a window.
struct OpenVideo {
    /// The player's id, `StreamSourceId::Video`'s too.
    id: u32,
    path: PathBuf,
    /// The file name, the source's name in the catalog.
    name: String,
    state: VideoLoadState,
}

#[derive(Default)]
enum PanelSelection {
    #[default]
    DefaultFirstMonitor,
    Explicit(BTreeMap<u64, StreamSourceId>),
}

impl PanelSelection {
    fn reset(&mut self) {
        *self = Self::DefaultFirstMonitor;
    }

    fn select(&mut self, panel: u64, source: StreamSourceId) -> bool {
        let map = match self {
            Self::DefaultFirstMonitor => {
                *self = Self::Explicit(BTreeMap::new());
                let Self::Explicit(map) = self else {
                    unreachable!();
                };
                map
            }
            Self::Explicit(map) => map,
        };
        map.insert(panel, source) != Some(source)
    }

    fn close(&mut self, panel: u64) {
        if let Self::Explicit(map) = self {
            map.remove(&panel);
        }
    }

    fn retain_source(&mut self, mut keep: impl FnMut(StreamSourceId) -> bool) {
        if let Self::Explicit(map) = self {
            map.retain(|_, source| keep(*source));
        }
    }

    fn explicit_values(&self) -> impl Iterator<Item = &StreamSourceId> {
        match self {
            Self::DefaultFirstMonitor => None.into_iter().flatten(),
            Self::Explicit(map) => Some(map.values()).into_iter().flatten(),
        }
    }
}

/// Desktops, windows, and videos the headset can show, plus which panel is showing which one.
#[derive(Default)]
struct LiveSources {
    selection: PanelSelection,
    monitors: Vec<(StreamSourceId, RECT, u32, u32)>,
    windows: Vec<DesktopSourceInfo>,
    /// Shown windows kept in `windows` although the last refresh did not list them.
    held_windows: Vec<StreamSourceId>,
    /// Open videos, in the order they were opened. Kept across catalog refreshes and headset
    /// connections until closed.
    videos: Vec<OpenVideo>,
    attention: Attention,
    /// What the headset's panels need from each source: pixels along its long side and the most
    /// frames per second.
    detail: HashMap<StreamSourceId, DesktopSourceDetail>,
    /// Where the eyes rest on a shown source, from the headset's eye tracking.
    gaze: Option<DesktopGaze>,
    /// Sources requested for PC-side Vulkan compositing (VR overlay overflow panels #3..N).
    pc_composite_sources: Vec<StreamSourceId>,
}

impl LiveSources {
    fn catalog(&self) -> Vec<DesktopSourceInfo> {
        let mut sources =
            Vec::with_capacity(self.monitors.len() + self.windows.len() + self.videos.len());
        for (index, (id, _, width, height)) in self.monitors.iter().enumerate() {
            let name = if self.monitors.len() == 1 {
                "Desktop".to_string()
            } else {
                format!("Desktop {}", index + 1)
            };
            sources.push(DesktopSourceInfo {
                id: *id,
                name,
                width: *width,
                height: *height,
            });
        }
        sources.extend(self.windows.iter().cloned());
        sources.extend(self.videos.iter().filter_map(|video| {
            let (width, height) = video.state.size()?;
            Some(DesktopSourceInfo {
                id: StreamSourceId::Video(video.id),
                name: video.name.clone(),
                width,
                height,
            })
        }));
        sources
    }

    fn source_size(&self, id: StreamSourceId) -> Option<(u32, u32)> {
        match id {
            StreamSourceId::Monitor(_) => self
                .monitors
                .iter()
                .find(|(monitor, ..)| *monitor == id)
                .map(|(_, _, width, height)| (*width, *height)),
            StreamSourceId::Window(_) => self
                .windows
                .iter()
                .find(|window| window.id == id)
                .map(|window| (window.width, window.height)),
            StreamSourceId::Video(video) => self
                .videos
                .iter()
                .find(|open| open.id == video)
                .and_then(|open| open.state.size()),
        }
    }

    /// Drops the video `id` and the panels' choices of it, as a closed window's. The player
    /// itself is closed by the caller, outside this lock.
    fn forget_video(&mut self, id: u32) -> Option<OpenVideo> {
        let index = self.videos.iter().position(|video| video.id == id)?;
        let source = StreamSourceId::Video(id);
        self.selection.retain_source(|selected| selected != source);
        Some(self.videos.remove(index))
    }

    /// Most frames per second the headset's panels take from a stream of `info`'s sources: the
    /// fastest of their limits. `None` when one of them has none.
    fn frame_limit(&self, info: &DesktopStreamInfo) -> Option<f32> {
        if info.regions.is_empty() {
            return None;
        }
        info.regions
            .iter()
            .try_fold(0.0_f32, |fastest, (source, _)| {
                let limit = self.detail.get(source)?.max_fps?;
                Some(fastest.max(f32::from(limit)))
            })
    }

    /// Whether a panel of one of `info`'s sources is in the headset's view, and the fewest
    /// degrees from the gaze to one of them. A source the headset has not described counts as in
    /// view and looked at.
    fn stream_sight(&self, info: &DesktopStreamInfo) -> (bool, f32) {
        info.regions
            .iter()
            .map(|(source, _)| {
                self.detail.get(source).map_or((true, 0.0), |detail| {
                    (detail.in_view, f32::from(detail.gaze_deg))
                })
            })
            .fold(
                (info.regions.is_empty(), f32::MAX),
                |(seen, nearest), (in_view, gaze)| (seen || in_view, nearest.min(gaze)),
            )
    }

    /// Each source a panel shows, once, in panel order. Before any panel picked a source this
    /// is the first monitor. With every panel deleted it is none. A source that is gone, such as
    /// a closed window, is left out.
    fn shown_sources(&self) -> Vec<ShownSource> {
        let ids: Vec<StreamSourceId> = match &self.selection {
            PanelSelection::DefaultFirstMonitor => self
                .monitors
                .first()
                .map(|(id, ..)| *id)
                .into_iter()
                .collect(),
            PanelSelection::Explicit(map) => map.values().copied().collect(),
        };
        let mut shown: Vec<ShownSource> = Vec::with_capacity(ids.len());
        for id in ids {
            if shown.iter().any(|source| source.id == id) {
                continue;
            }
            if let Some((width, height)) = self.source_size(id) {
                shown.push(ShownSource {
                    id,
                    width,
                    height,
                    long_side_cap: self.detail.get(&id).map(|detail| detail.long_side),
                    views: self.detail.get(&id).map_or([1, 1], |detail| detail.views),
                    fovea: self.detail.get(&id).and_then(|detail| detail.fovea),
                });
            }
        }
        shown
    }
}

/// Where `gaze` falls in a stream's picture: center x and y, then the radius across and down, as
/// fractions of the picture. `None` when the stream does not show the source the eyes are on.
fn stream_focus(info: &DesktopStreamInfo, gaze: &DesktopGaze) -> Option<[f32; 4]> {
    let (_, [u0, v0, u1, v1]) = info
        .regions
        .iter()
        .find(|(source, _)| *source == gaze.source)?;
    let (width, height) = (info.width.max(1) as f32, info.height.max(1) as f32);
    let (across, down) = (u1 - u0, v1 - v0);
    // The radius is a fraction of the source's long side, wherever the source sits in the picture.
    let radius = gaze.radius * (across * width).max(down * height);
    Some([
        u0 + gaze.x * across,
        v0 + gaze.y * down,
        radius / width,
        radius / height,
    ])
}

/// The radius the eyes see sharply in a stream whose picture holds `views`, as `[across, down]`
/// fractions of one view: the largest over its sources, from what the headset reports for each as
/// a fraction of its long side. `None` when a source has no report, as without eye tracking.
fn stream_fovea(
    info: &DesktopStreamInfo,
    views: [u8; 2],
    shown: &[ShownSource],
) -> Option<[f32; 2]> {
    let (width, height) = (info.width.max(1) as f32, info.height.max(1) as f32);
    let [across_views, down_views] = views.map(|count| f32::from(count.max(1)));
    let mut radius = [0.0_f32; 2];
    for (source, [u0, v0, u1, v1]) in &info.regions {
        let fovea = f32::from(shown.iter().find(|shown| shown.id == *source)?.fovea?) / 1000.0;
        // As `stream_focus`: a fraction of the source's long side, wherever it sits in the picture.
        let pixels = fovea * ((u1 - u0) * width).max((v1 - v0) * height);
        radius[0] = radius[0].max(pixels / (width / across_views));
        radius[1] = radius[1].max(pixels / (height / down_views));
    }
    (!info.regions.is_empty()).then_some(radius)
}

/// A source a panel shows, with the size it is captured at.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ShownSource {
    id: StreamSourceId,
    width: u32,
    height: u32,
    /// The headset's panels need no more pixels than this along the source's long side.
    long_side_cap: Option<u32>,
    /// The views a 3D panel shows it in, across and down, [1, 1] when flat.
    views: [u8; 2],
    /// With eye tracking, the radius the eyes see sharply, as a thousandth of the long side.
    fovea: Option<u16>,
}

/// The views a stream's picture holds: those of its one source when that source fills the whole
/// picture, so the views tile it exactly, else one.
fn filling_views(info: &DesktopStreamInfo, shown: &[ShownSource]) -> [u8; 2] {
    match info.regions.as_slice() {
        [(source, region)] if *region == [0.0, 0.0, 1.0, 1.0] => shown
            .iter()
            .find(|shown| shown.id == *source)
            .map_or([1, 1], |shown| shown.views),
        _ => [1, 1],
    }
}

/// One desktop stream: what it shows, its picture, and how often it is encoded. Size and rate
/// are per stream, so streams can differ in fidelity.
#[derive(Clone, Debug, PartialEq)]
struct PlannedStream {
    info: DesktopStreamInfo,
    fps: f32,
}

impl PlannedStream {
    fn picture(&self) -> DesktopPicture {
        DesktopPicture {
            width: self.info.width,
            height: self.info.height,
            fps: self.fps,
        }
    }
}

/// Rounds a picture edge to the nearest `PICTURE_ALIGN` multiple, at least one block.
fn align_picture(value: u32) -> u32 {
    (value.saturating_add(PICTURE_ALIGN / 2) / PICTURE_ALIGN * PICTURE_ALIGN).max(PICTURE_ALIGN)
}

/// A per-source picture: `long_side` along the source's longer edge, the other edge from the
/// source's aspect.
fn per_source_size(long_side: u32, width: u32, height: u32) -> (u32, u32) {
    let long = align_picture(long_side);
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let short = |long_edge: f64, short_edge: f64| {
        align_picture((f64::from(long) * short_edge / long_edge).round() as u32)
    };
    if width >= height {
        (long, short(width, height))
    } else {
        (short(height, width), long)
    }
}

/// Where each source sits in a shared picture of `picture_aspect` (width / height). One source
/// fills the picture. Several sources share one row, each cell keeping that source's aspect.
fn layout_stream_sources(
    sources: &[(StreamSourceId, f32)],
    picture_aspect: f32,
) -> Vec<(StreamSourceId, [f32; 4])> {
    let sources: Vec<(StreamSourceId, f32)> = sources
        .iter()
        .copied()
        .filter(|(_, aspect)| aspect.is_finite() && *aspect > 0.05)
        .collect();
    if sources.is_empty() {
        return Vec::new();
    }
    if sources.len() == 1 {
        return vec![(sources[0].0, [0.0, 0.0, 1.0, 1.0])];
    }
    let picture_aspect = if picture_aspect.is_finite() && picture_aspect > 0.05 {
        picture_aspect
    } else {
        1.0
    };
    let sum: f32 = sources.iter().map(|(_, aspect)| *aspect).sum();
    if sum <= picture_aspect {
        let mut cursor = (1.0 - sum / picture_aspect) * 0.5;
        sources
            .into_iter()
            .map(|(id, aspect)| {
                let width = aspect / picture_aspect;
                let rect = [cursor, 0.0, cursor + width, 1.0];
                cursor += width;
                (id, rect)
            })
            .collect()
    } else {
        let height = picture_aspect / sum;
        let v0 = (1.0 - height) * 0.5;
        let v1 = v0 + height;
        let mut cursor = 0.0;
        sources
            .into_iter()
            .map(|(id, aspect)| {
                let width = aspect / sum;
                let rect = [cursor, v0, cursor + width, v1];
                cursor += width;
                (id, rect)
            })
            .collect()
    }
}

/// The streams that show `shown`. `previous` is the last plan: in `PerSource` a source keeps its
/// stream number while it stays shown, so a change on another panel leaves its encoder alone.
fn plan_streams(
    layout: DesktopStreamLayout,
    shown: &[ShownSource],
    fps: f32,
    previous: &[PlannedStream],
) -> Vec<PlannedStream> {
    if shown.is_empty() {
        return Vec::new();
    }
    match layout {
        DesktopStreamLayout::Shared { width, height } => {
            // One source fills the configured picture. Further sources used to share that
            // picture, so a third 16:9 window was about 850x480. Each gets its own picture
            // at the long side instead.
            if shown.len() > 1 {
                return plan_streams(
                    DesktopStreamLayout::PerSource {
                        long_side: width.max(height),
                    },
                    shown,
                    fps,
                    previous,
                );
            }
            let (width, height) = match shown[0].long_side_cap {
                // The layout's picture, scaled down to what the panels need.
                Some(cap) if cap < width.max(height) => {
                    let scale = f64::from(cap) / f64::from(width.max(height));
                    let scaled = |edge: u32| (f64::from(edge) * scale).round() as u32;
                    (align_picture(scaled(width)), align_picture(scaled(height)))
                }
                _ => (align_picture(width), align_picture(height)),
            };
            let sources: Vec<(StreamSourceId, f32)> = shown
                .iter()
                .map(|source| (source.id, source.width as f32 / source.height.max(1) as f32))
                .collect();
            vec![PlannedStream {
                info: DesktopStreamInfo {
                    stream: 0,
                    width,
                    height,
                    regions: layout_stream_sources(&sources, width as f32 / height as f32),
                    foveation: None,
                    views: [1, 1],
                },
                fps,
            }]
        }
        DesktopStreamLayout::PerSource { long_side } => {
            let previous_stream = |id: StreamSourceId| {
                previous
                    .iter()
                    .find(|plan| matches!(plan.info.regions.as_slice(), [(only, _)] if *only == id))
                    .map(|plan| plan.info.stream)
            };
            let kept: Vec<Option<u8>> = shown
                .iter()
                .map(|source| previous_stream(source.id))
                .collect();
            let mut used: Vec<u8> = kept.iter().flatten().copied().collect();
            shown
                .iter()
                .zip(kept)
                .filter_map(|(source, kept)| {
                    let stream = match kept {
                        Some(stream) => stream,
                        None => {
                            let free = (0..=u8::MAX).find(|stream| !used.contains(stream))?;
                            used.push(free);
                            free
                        }
                    };
                    let long = source
                        .long_side_cap
                        .map_or(long_side, |cap| cap.min(long_side));
                    let (width, height) = per_source_size(long, source.width, source.height);
                    Some(PlannedStream {
                        info: DesktopStreamInfo {
                            stream,
                            width,
                            height,
                            regions: vec![(source.id, [0.0, 0.0, 1.0, 1.0])],
                            foveation: None,
                            views: [1, 1],
                        },
                        fps,
                    })
                })
                .collect()
        }
    }
}

/// What the capture thread encodes for. A change bumps `generation`, and every encoder is
/// rebuilt from it.
#[derive(Clone)]
struct EncodeConfig {
    server: DesktopServerConfig,
    settings: DesktopSettings,
    app: AppSettings,
}

struct CaptureShared {
    running: AtomicBool,
    config: Mutex<EncodeConfig>,
    generation: AtomicU64,
    idr: AtomicBool,
    /// Streams that need a key frame of their own.
    stream_idrs: Mutex<Vec<u8>>,
}

struct Capture {
    shared: Arc<CaptureShared>,
    thread: JoinHandle<()>,
}

impl Capture {
    fn start(
        context: Arc<dyn DesktopSessionSink>,
        sources: Arc<Mutex<LiveSources>>,
        bytes: Arc<StreamBytes>,
        config: EncodeConfig,
    ) -> Self {
        let shared = Arc::new(CaptureShared {
            running: AtomicBool::new(true),
            config: Mutex::new(config),
            generation: AtomicU64::new(0),
            idr: AtomicBool::new(false),
            stream_idrs: Mutex::new(Vec::new()),
        });
        let thread = thread::spawn({
            let shared = Arc::clone(&shared);
            move || capture_thread(&*context, &sources, &bytes, &shared)
        });
        Self { shared, thread }
    }

    fn update(&self, change: impl FnOnce(&mut EncodeConfig)) {
        change(&mut self.shared.config.lock());
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn request_idr(&self) {
        self.shared.idr.store(true, Ordering::Release);
    }

    fn request_stream_idr(&self, stream: u8) {
        let mut pending = self.shared.stream_idrs.lock();
        if !pending.contains(&stream) {
            pending.push(stream);
        }
    }

    fn stop(self) {
        self.shared.running.store(false, Ordering::Release);
        self.thread.join().ok();
    }
}

pub fn run() {
    if !single_instance() {
        eprintln!("BALVR desktop streamer is already running");
        return;
    }
    balvr_server_core::set_streamer_kind(StreamerKind::Desktop);

    let exe = std::env::current_exe().unwrap_or_default();
    let layout = afs::filesystem_layout_from_dashboard_exe(&exe)
        .unwrap_or_else(|| afs::Layout::new(exe.parent().unwrap_or(std::path::Path::new("."))));
    balvr_server_core::initialize_environment(layout.clone());
    let log_to_disk = balvr_server_core::app_settings().extra.logging.log_to_disk;
    balvr_server_core::init_logging(
        log_to_disk.then(|| layout.session_log()),
        Some(layout.crash_log()),
    );
    encoder_ffi::prepare_native(
        &layout.session().to_string_lossy(),
        &layout.openvr_driver_root_dir.to_string_lossy(),
    );

    let (context, events) = ServerCoreContext::new();
    let context = Arc::new(context);
    context.start_connection();
    info!("Desktop streamer listening");
    run_event_loop(
        context as Arc<dyn DesktopSessionSink>,
        events,
        Arc::new(Mutex::new(LiveSources::default())),
    );
}

/// Sidecar mode spawned on demand by a VR session (`server_openvr` or `server_openxr`).
/// Connects to `127.0.0.1:<port>`, captures/encodes desktop windows only while active, and
/// forwards NALUs + catalog over localhost IPC without touching USB/ADB or the web server.
pub fn run_overlay(port: u16) {
    use balvr_packets::overlay_ipc::{self, OverlayIpcFromServer};

    let exe = std::env::current_exe().unwrap_or_default();
    let layout = afs::filesystem_layout_from_dashboard_exe(&exe)
        .unwrap_or_else(|| afs::Layout::new(exe.parent().unwrap_or(std::path::Path::new("."))));
    balvr_server_core::initialize_environment(layout.clone());
    encoder_ffi::prepare_native(
        &layout.session().to_string_lossy(),
        &layout.openvr_driver_root_dir.to_string_lossy(),
    );

    let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        error!("VR overlay sidecar failed to connect to 127.0.0.1:{port}");
        return;
    };
    let _ = stream.set_nodelay(true);
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };

    let sink = Arc::new(OverlayIpcSink {
        writer: Mutex::new(std::io::BufWriter::new(stream)),
        bitrate_bps: AtomicU64::new(40_000_000),
    });
    let (events_tx, events_rx) = std::sync::mpsc::channel::<ServerCoreEvent>();
    let sources = Arc::new(Mutex::new(LiveSources::default()));
    let sources_for_reader = Arc::clone(&sources);
    let sink_for_reader = Arc::clone(&sink);
    let reader_thread = thread::spawn(move || {
        enum OverlaySidecarState {
            AwaitingStart { desired_active: bool },
            Inactive { config: DesktopServerConfig },
            Active { config: DesktopServerConfig },
        }
        let mut reader = std::io::BufReader::new(read_stream);
        let mut state = OverlaySidecarState::AwaitingStart {
            desired_active: false,
        };
        while let Ok(msg) = overlay_ipc::read_from_server(&mut reader) {
            match msg {
                OverlayIpcFromServer::Start(init) => {
                    sink_for_reader
                        .bitrate_bps
                        .store(init.total_bitrate_bps, Ordering::Relaxed);
                    let config = DesktopServerConfig {
                        refresh_rate: init.refresh_rate,
                        codec: init.codec,
                        h264_profile: init.h264_profile,
                        use_10bit_encoder: init.use_10bit_encoder,
                        encoding_gamma: init.encoding_gamma,
                        enable_hdr: init.enable_hdr,
                        decoder_limits: init.decoder_limits.map(|l| {
                            balvr_server_core::DecoderLimits {
                                max_level: l.max_level,
                                high_tier: l.high_tier,
                                max_bitrate_bps: l.max_bitrate_bps,
                                max_per_eye_total_bitrate_bps: l.max_per_eye_total_bitrate_bps,
                            }
                        }),
                    };
                    let was_active = matches!(
                        state,
                        OverlaySidecarState::AwaitingStart {
                            desired_active: true
                        } | OverlaySidecarState::Active { .. }
                    );
                    if was_active {
                        let _ =
                            events_tx.send(ServerCoreEvent::DesktopClientConnected(config.clone()));
                        state = OverlaySidecarState::Active { config };
                    } else {
                        state = OverlaySidecarState::Inactive { config };
                    }
                }
                OverlayIpcFromServer::SetActive(next_active) => match (&mut state, next_active) {
                    (OverlaySidecarState::AwaitingStart { desired_active }, next) => {
                        *desired_active = next;
                    }
                    (OverlaySidecarState::Inactive { config }, true) => {
                        let cfg = config.clone();
                        let _ =
                            events_tx.send(ServerCoreEvent::DesktopClientConnected(cfg.clone()));
                        state = OverlaySidecarState::Active { config: cfg };
                    }
                    (OverlaySidecarState::Active { config }, false) => {
                        let cfg = config.clone();
                        let _ = events_tx.send(ServerCoreEvent::ClientDisconnected);
                        state = OverlaySidecarState::Inactive { config: cfg };
                    }
                    (OverlaySidecarState::Inactive { .. }, false)
                    | (OverlaySidecarState::Active { .. }, true) => {}
                },
                OverlayIpcFromServer::DesktopPointer(p) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopPointer(p));
                }
                OverlayIpcFromServer::DesktopScroll(s) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopScroll(s));
                }
                OverlayIpcFromServer::DesktopCursor(c) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopCursor(c));
                }
                OverlayIpcFromServer::DesktopSelect(s) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopSelect(s));
                }
                OverlayIpcFromServer::DesktopLook(l) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopLook(l));
                }
                OverlayIpcFromServer::DesktopRequestIdr(id) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopRequestIdr(id));
                }
                OverlayIpcFromServer::DesktopClosePanel(id) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopClosePanel(id));
                }
                OverlayIpcFromServer::DesktopDetail(d) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopDetail(d));
                }
                OverlayIpcFromServer::DesktopGaze(g) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopGaze(g));
                }
                OverlayIpcFromServer::DesktopPlayer(p) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopPlayer(p));
                }
                OverlayIpcFromServer::DesktopKey(k) => {
                    let _ = events_tx.send(ServerCoreEvent::DesktopKey(k));
                }
                OverlayIpcFromServer::SetPcCompositeSources(pc_sources) => {
                    sources_for_reader.lock().pc_composite_sources = pc_sources;
                }
                OverlayIpcFromServer::Shutdown => {
                    let _ = events_tx.send(ServerCoreEvent::ShutdownPending);
                    break;
                }
            }
        }
        let _ = events_tx.send(ServerCoreEvent::ShutdownPending);
    });

    run_event_loop(sink as Arc<dyn DesktopSessionSink>, events_rx, sources);
    let _ = reader_thread.join();
}

fn run_event_loop(
    context: Arc<dyn DesktopSessionSink>,
    events: std::sync::mpsc::Receiver<ServerCoreEvent>,
    sources: Arc<Mutex<LiveSources>>,
) {
    let bytes = Arc::new(StreamBytes::default());
    desktop_encoder::set_desktop_sink(Some(Arc::new(DesktopVideo {
        context: Arc::clone(&context),
        bytes: Arc::clone(&bytes),
    })));

    let mut mouse = MouseHold::default();
    let mut wheel = Wheel::default();
    let mut keyboard = KeyboardHold::default();
    let mut capture: Option<Capture> = None;
    let mut next_player_report = Instant::now();

    loop {
        let event = match events.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                report_players(&*context, &sources, &mut next_player_report, false);
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        // A player command or a new video is reported at once, not at the next interval.
        let mut players_changed = false;
        match event {
            ServerCoreEvent::DesktopClientConnected(server) => {
                info!(
                    "Desktop client connected, {:?} @ {} Hz",
                    server.codec, server.refresh_rate
                );
                if let Some(capture) = capture.take() {
                    capture.stop();
                }
                capture = Some(Capture::start(
                    Arc::clone(&context),
                    Arc::clone(&sources),
                    Arc::clone(&bytes),
                    EncodeConfig {
                        server,
                        settings: balvr_server_core::desktop_settings(),
                        app: balvr_server_core::app_settings(),
                    },
                ));
            }
            ServerCoreEvent::ClientDisconnected => {
                mouse.release(&sources.lock());
                keyboard.release();
                if let Some(capture) = capture.take() {
                    capture.stop();
                }
                let mut sources = sources.lock();
                sources.selection.reset();
                sources.attention.clear();
                // The next headset's panels are not this one's.
                sources.detail.clear();
                sources.gaze = None;
                sources.pc_composite_sources.clear();
            }
            ServerCoreEvent::RequestIDR => {
                if let Some(capture) = &capture {
                    capture.request_idr();
                }
            }
            ServerCoreEvent::DesktopRequestIdr(stream) => {
                if let Some(capture) = &capture {
                    capture.request_stream_idr(stream);
                }
            }
            ServerCoreEvent::RefreshRateChanged(refresh_hz) => {
                if let Some(capture) = &capture {
                    capture.update(|config| config.server.refresh_rate = refresh_hz);
                }
            }
            ServerCoreEvent::StreamSettingsChanged => {
                if let Some(capture) = &capture {
                    capture.update(|config| {
                        config.settings = balvr_server_core::desktop_settings();
                        config.app = balvr_server_core::app_settings();
                    });
                }
            }
            ServerCoreEvent::DesktopPointer(pointer) => {
                let mut sources = sources.lock();
                if pointer.pressed {
                    sources.attention.touch(pointer.source);
                }
                // A video panel's pointer drives its own controls on the headset, never the
                // PC's mouse. Only a drag begun on another panel ends.
                if matches!(pointer.source, StreamSourceId::Video(_)) {
                    mouse.release(&sources);
                } else {
                    mouse.apply(&sources, pointer)
                }
            }
            ServerCoreEvent::DesktopScroll(scroll) => {
                let mut sources = sources.lock();
                sources.attention.touch(scroll.source);
                if !matches!(scroll.source, StreamSourceId::Video(_)) {
                    wheel.apply(&sources, &mut mouse, scroll)
                }
            }
            ServerCoreEvent::DesktopLook(source) => {
                sources.lock().attention.look(source, Instant::now());
            }
            ServerCoreEvent::DesktopCursor(cursor) => {
                if !matches!(cursor.source, StreamSourceId::Video(_)) {
                    mouse.track(&sources.lock(), cursor)
                }
            }
            ServerCoreEvent::DesktopSelect(select) => {
                let changed = sources.lock().selection.select(select.panel, select.source);
                // A catalog refresh repeats the same choice. Focusing then makes the real
                // windows fight for the foreground.
                if changed {
                    if let StreamSourceId::Window(hwnd) = select.source {
                        focus_window(hwnd);
                    }
                }
            }
            ServerCoreEvent::DesktopClosePanel(panel) => {
                sources.lock().selection.close(panel);
            }
            ServerCoreEvent::DesktopDetail(detail) => {
                sources.lock().detail = detail
                    .into_iter()
                    .map(|detail| (detail.source, detail))
                    .collect();
            }
            ServerCoreEvent::DesktopGaze(gaze) => {
                sources.lock().gaze = gaze;
            }
            ServerCoreEvent::DesktopOpenVideo(path) => {
                let adapter_index = balvr_server_core::desktop_settings().picture.adapter_index;
                match desktop_encoder::open_desktop_video(&path, adapter_index) {
                    Some(id) => {
                        info!("Desktop video {id} opened: {}", path.display());
                        let name = path.file_name().map_or_else(
                            || path.to_string_lossy().into_owned(),
                            |name| name.to_string_lossy().into_owned(),
                        );
                        // Listed and shown once the player knows its size.
                        sources.lock().videos.push(OpenVideo {
                            id,
                            path,
                            name,
                            state: VideoLoadState::Loading,
                        });
                        players_changed = true;
                    }
                    None => warn!("Desktop video could not be opened: {}", path.display()),
                }
            }
            ServerCoreEvent::DesktopPlayer(control) => {
                if let StreamSourceId::Video(id) = control.source {
                    control_video(&sources, id, control.command);
                    players_changed = true;
                }
            }
            ServerCoreEvent::DesktopKey(key) => {
                // The key goes to whichever window has the focus; it is not moved.
                if keyboard.record(key) {
                    send_key(key.vk, key.down);
                }
            }
            ServerCoreEvent::ShutdownPending => {
                mouse.release(&sources.lock());
                keyboard.release();
                break;
            }
            // Picture changes are applied in place. This event is how the SteamVR driver is
            // asked to exit, and leaving would drop the headset.
            ServerCoreEvent::RestartPending => {}
            _ => {}
        }
        report_players(
            &*context,
            &sources,
            &mut next_player_report,
            players_changed,
        );
    }

    if let Some(capture) = capture.take() {
        capture.stop();
    }
    // The device outlives a capture while a video is open on it, so with the videos closed it
    // is dropped here.
    let videos = mem::take(&mut sources.lock().videos);
    for video in videos {
        desktop_encoder::close_desktop_video(video.id);
    }
    desktop_encoder::shutdown_desktop();
    desktop_encoder::set_desktop_sink(None);
    info!("Desktop streamer stopped");
}

/// Runs a headset's command on the open video `id`. Close also drops it from the sources.
fn control_video(sources: &Mutex<LiveSources>, id: u32, command: DesktopPlayerCommand) {
    // The player is called outside the lock, so the capture thread is not held up by it.
    if command == DesktopPlayerCommand::Close {
        if let Some(video) = sources.lock().forget_video(id) {
            info!("Desktop video {id} closed: {}", video.path.display());
            desktop_encoder::close_desktop_video(id);
        }
        return;
    }
    if !sources.lock().videos.iter().any(|video| video.id == id) {
        return;
    }
    let done = match command {
        DesktopPlayerCommand::Play => desktop_encoder::play_desktop_video(id),
        DesktopPlayerCommand::Pause => desktop_encoder::pause_desktop_video(id),
        DesktopPlayerCommand::Seek(seconds) => desktop_encoder::seek_desktop_video(id, seconds),
        DesktopPlayerCommand::Volume(volume) => {
            desktop_encoder::set_desktop_video_volume(id, volume)
        }
        DesktopPlayerCommand::Close => true,
    };
    if !done {
        warn!("Desktop video {id} refused {command:?}");
    }
}

/// Tells the headset where every open video's playback is, every `PLAYER_STATE_INTERVAL` while
/// one is open, or at once with `now`. Learns each video's size along the way, and closes a
/// video whose file turned out unplayable.
fn report_players(
    context: &dyn DesktopSessionSink,
    sources: &Mutex<LiveSources>,
    next_report: &mut Instant,
    now: bool,
) {
    let mut sources = sources.lock();
    let loading = sources
        .videos
        .iter()
        .any(|video| matches!(video.state, VideoLoadState::Loading));
    let now_inst = Instant::now();
    if !now && (sources.videos.is_empty() || now_inst < *next_report) {
        return;
    }
    let interval = if loading {
        Duration::from_millis(50)
    } else {
        PLAYER_STATE_INTERVAL
    };
    *next_report = now_inst + interval;
    let mut states = Vec::with_capacity(sources.videos.len());
    let mut failed = Vec::new();
    for video in &mut sources.videos {
        let status = desktop_encoder::desktop_video_status(video.id);
        let Some(status) = status.filter(|status| status.error == 0) else {
            let code = status.map_or(0, |status| status.error as u32);
            let reason = if code == 0xc00d_5212 {
                "no Windows codec for its video or audio format"
            } else {
                "Media Foundation error"
            };
            warn!(
                "Desktop video cannot be played ({reason}, {code:#010x}): {}",
                video.path.display()
            );
            failed.push(video.id);
            continue;
        };
        if status.width > 0 && status.height > 0 {
            video.state = match video.state {
                VideoLoadState::Loading => {
                    info!(
                        "Desktop video {} is {}x{}: {}",
                        video.id,
                        status.width,
                        status.height,
                        video.path.display()
                    );
                    VideoLoadState::ReadyPendingAnnounce {
                        width: status.width,
                        height: status.height,
                    }
                }
                VideoLoadState::ReadyPendingAnnounce { .. } => {
                    VideoLoadState::ReadyPendingAnnounce {
                        width: status.width,
                        height: status.height,
                    }
                }
                VideoLoadState::Announced { .. } => VideoLoadState::Announced {
                    width: status.width,
                    height: status.height,
                },
            };
        }
        let playback = if status.ended != 0 {
            DesktopPlaybackState::Ended
        } else if status.playing != 0 {
            DesktopPlaybackState::Playing
        } else {
            DesktopPlaybackState::Paused
        };
        states.push(DesktopPlayerState {
            source: StreamSourceId::Video(video.id),
            duration: status.duration,
            position: status.position,
            playback,
            volume: status.volume,
        });
    }
    for id in failed {
        sources.forget_video(id);
        desktop_encoder::close_desktop_video(id);
    }
    drop(sources);
    context.send_desktop_player_states(states);
}

/// Has the headset open a panel for each video the published catalog lists that it was not told
/// about yet, in the layout its name or size suggests. After the catalog, so the headset knows
/// the source when it opens the panel.
fn announce_videos(
    context: &dyn DesktopSessionSink,
    sources: &Mutex<LiveSources>,
    published: Option<&DesktopStreams>,
) {
    let Some(published) = published else {
        return;
    };
    let mut sources = sources.lock();
    for video in &mut sources.videos {
        let VideoLoadState::ReadyPendingAnnounce { width, height } = video.state else {
            continue;
        };
        let source = StreamSourceId::Video(video.id);
        if !published.sources.iter().any(|listed| listed.id == source) {
            continue;
        }
        let layout = stereo_layout(&video.name, width, height);
        info!("Desktop video {} shown as {layout:?}", video.id);
        context.show_desktop_source(DesktopShowSource { source, layout });
        video.state = VideoLoadState::Announced { width, height };
    }
}

#[derive(Clone, Copy)]
struct GrantedRate {
    bps: u64,
    fps: f32,
}

/// A desktop stream being encoded.
struct LiveStream {
    plan: PlannedStream,
    encoder: DesktopEncoder,
    next_due: Instant,
    /// Bitrate and frame rate this stream's encoder was last given.
    granted: Option<GrantedRate>,
    /// Most frames per second this stream is encoded at: the plan's rate, or slower where the
    /// headset's panels limit it. The source being watched keeps that rate; the others are held
    /// to the background frame rate.
    frame_cap: f32,
    /// The source the eyes are on, or looked at most recently. It is encoded first and on time;
    /// the others fill the encoder's time around it.
    focused: bool,
    /// Earliest `Instant` a window-driven wakeup may encode the next frame of this stream.
    frame_pace: Option<Instant>,
    /// What this stream's recent encodes took. A cheap capture still uses a short gap; a video
    /// whose every frame changes stays expensive and waits out its frame period instead.
    encode_cost: Duration,
    /// How the headset sees the stream's panels. A paused stream is not encoded.
    sight: StreamSight,
    /// Where a foveated stream's full-resolution region sits: the aligned center shift per axis.
    foveation_center: [f32; 2],
}

/// Owns the capture device and every stream's encoder, so all D3D11 work stays on this thread.
fn capture_thread(
    context: &dyn DesktopSessionSink,
    sources: &Mutex<LiveSources>,
    bytes: &StreamBytes,
    shared: &CaptureShared,
) {
    let adapter_index = shared.config.lock().settings.picture.adapter_index;
    if !desktop_encoder::init_desktop_device(adapter_index) {
        error!("Desktop capture device did not start");
        return;
    }
    capture_loop(context, sources, bytes, shared);
    desktop_encoder::shutdown_desktop();
}

fn capture_loop(
    context: &dyn DesktopSessionSink,
    sources: &Mutex<LiveSources>,
    bytes: &StreamBytes,
    shared: &CaptureShared,
) {
    let mut config = shared.config.lock().clone();
    let mut generation = shared.generation.load(Ordering::Acquire);
    // Last plan applied. A stream whose encoder did not start stays planned, so it is not
    // retried every frame; it is tried again when the plan changes.
    let mut applied: Vec<PlannedStream> = Vec::new();
    let mut streams: Vec<LiveStream> = Vec::new();
    let mut published: Option<DesktopStreams> = None;
    let mut catalog: Vec<DesktopSourceInfo> = Vec::new();
    let mut last_catalog: Option<Instant> = None;
    let mut last_timestamp_ns = 0u64;
    let mut logged_failure = false;
    let mut due: Vec<usize> = Vec::new();
    let mut regions: Vec<DesktopRegion> = Vec::new();
    let mut focus = balvr_server_core::desktop_focus_bitrate();
    let mut usage = UsageMeter::new(Instant::now());
    let mut next_rebalance = Instant::now();
    let mut demands: Vec<StreamDemand> = Vec::new();
    // Each stream's frame rate, its plan's or the headset's panels' limit, in `streams` order.
    let mut rates: Vec<f32> = Vec::new();
    let mut shares: Vec<u64> = Vec::new();
    // The window whose frames wake this loop, and whether one arrived during the last wait.
    let mut watched_window = 0u64;
    let mut focused_frame = false;
    let mut last_watched: Option<StreamSourceId> = None;
    let mut last_pc_sources: Vec<StreamSourceId> = Vec::new();
    let mut published_pc_textures: Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo> =
        Vec::new();
    let mut next_pc_export = Instant::now();
    const PC_EXPORT_INTERVAL: Duration = Duration::from_millis(11);
    while shared.running.load(Ordering::Acquire) {
        let now_generation = shared.generation.load(Ordering::Acquire);
        if now_generation != generation {
            generation = now_generation;
            config = shared.config.lock().clone();
            // Drop the old encoders before the new ones take hardware sessions.
            streams.clear();
            applied.clear();
        }

        let (shown, look_moved, watched) = {
            let mut sources = sources.lock();
            let videos_changed = sources
                .videos
                .iter()
                .filter(|video| video.state.size().is_some())
                .map(|video| StreamSourceId::Video(video.id))
                .ne(catalog
                    .iter()
                    .map(|info| info.id)
                    .filter(|id| matches!(id, StreamSourceId::Video(_))));
            if last_catalog.is_none_or(|at| at.elapsed() >= CATALOG_INTERVAL) {
                refresh_sources(&mut sources);
                catalog = sources.catalog();
                last_catalog = Some(Instant::now());
            } else if videos_changed {
                catalog = sources.catalog();
            }
            let look_time = Duration::from_millis(focus.map_or(0, |focus| focus.look_time_ms));
            let look_moved = sources.attention.settle(Instant::now(), look_time);
            let watched = sources.attention.watched();
            (sources.shown_sources(), look_moved, watched)
        };
        let watched_moved = watched != last_watched;
        last_watched = watched;

        let mut plan = plan_streams(
            config.settings.picture.layout,
            &shown,
            config.server.refresh_rate,
            &applied,
        );
        // Each picture is squeezed around where the eyes rest, each view of a 3D source alike.
        // Filled in before comparing, as the applied plan holds it too.
        if let Some(foveation) = config.settings.picture.foveation.as_option() {
            for planned in &mut plan {
                let info = &mut planned.info;
                let views = filling_views(info, &shown);
                // With eye tracking its full-resolution region is no larger than the eyes need.
                let sized = sized_to_fovea(foveation, stream_fovea(info, views, &shown));
                (info.foveation, info.views) =
                    views_foveation(info.width, info.height, views, &sized);
            }
        }
        let plan_changed = plan != applied;
        if plan_changed {
            // The headset learns each stream's picture from this, and the server drops decoder
            // configs of unpublished streams. A new encoder can send its config while starting.
            publish_streams(
                context,
                &mut published,
                &catalog,
                plan.iter().map(|planned| &planned.info),
            );
            apply_plan(&mut streams, &plan, &config);
            applied = plan;
        }
        // Leaves out a stream whose encoder did not start.
        publish_streams(
            context,
            &mut published,
            &catalog,
            streams.iter().map(|stream| &stream.plan.info),
        );
        announce_videos(context, sources, published.as_ref());

        let idr = shared.idr.swap(false, Ordering::AcqRel);
        if idr {
            for stream in &streams {
                stream.encoder.request_idr();
            }
        }
        for requested in mem::take(&mut *shared.stream_idrs.lock()) {
            if let Some(stream) = streams
                .iter()
                .find(|stream| stream.plan.info.stream == requested)
            {
                stream.encoder.request_idr();
            }
        }
        if idr || plan_changed {
            // An IDR or a new encoder needs its whole share, not what a still picture used.
            usage.forget(bytes, Instant::now());
        }

        // A stream whose panels left the view stops encoding; one coming back is due at once,
        // and its first encode brings it up to date.
        let now = Instant::now();
        let pause = focus.is_some_and(|focus| focus.pause_out_of_view);
        let mut sight_changed = false;
        {
            let sources = sources.lock();
            for stream in &mut streams {
                // A foveated stream's full-resolution region follows the eyes on its picture.
                let info = &stream.plan.info;
                let moved = info.foveation.as_ref().and_then(|params| {
                    let focus = stream_focus(info, sources.gaze.as_ref()?)?;
                    let views = info.views.map(|count| u32::from(count.max(1)));
                    let size = [info.width / views[0], info.height / views[1]];
                    let focus = view_focus(focus, info.views);
                    region_move(params, size, stream.foveation_center, focus)
                });
                if let Some(center) = moved {
                    stream.encoder.set_foveation_center(center);
                    stream.foveation_center = center;
                }
                let (in_view, gaze_deg) = sources.stream_sight(&stream.plan.info);
                if !stream.sight.update(in_view, gaze_deg, pause, now) {
                    continue;
                }
                sight_changed = true;
                let number = stream.plan.info.stream;
                if stream.sight.is_paused() {
                    stream.focused = false;
                    info!("Desktop stream {number} paused: none of its panels is in view");
                } else {
                    stream.next_due = now;
                    info!("Desktop stream {number} resumed: a panel is coming into view");
                }
            }
        }

        let total_bps = context.desktop_bitrate_bps();
        let now = Instant::now();
        let tick = now >= next_rebalance;
        if tick {
            usage.sample(bytes, now);
            focus = balvr_server_core::desktop_focus_bitrate();
            next_rebalance = now + REBALANCE_INTERVAL;
        }
        if total_bps > 0
            && (tick || look_moved || watched_moved || plan_changed || idr || sight_changed)
        {
            {
                let sources = sources.lock();
                demands.clear();
                rates.clear();
                rates.extend(streams.iter().map(|stream| {
                    let limit = sources.frame_limit(&stream.plan.info);
                    limit.map_or(stream.plan.fps, |limit| limit.min(stream.plan.fps))
                }));
                demands.extend(streams.iter().zip(&rates).map(|(stream, &fps)| {
                    let info = &stream.plan.info;
                    StreamDemand {
                        pixel_rate: f64::from(info.width)
                            * f64::from(info.height)
                            * f64::from(fps.max(1.0)),
                        look: info
                            .regions
                            .iter()
                            .map(|(source, _)| sources.attention.position(*source))
                            .min()
                            .unwrap_or(usize::MAX),
                        used_bps: usage.used_bps(info.stream),
                        granted_bps: stream.granted.map(|g| g.bps),
                        gaze: focus.map_or(1.0, |focus| {
                            desktop_bitrate::gaze_weight(
                                stream.sight.gaze_deg,
                                focus.gaze_halving_deg,
                            )
                        }),
                        paused: stream.sight.is_paused(),
                    }
                }));
            }
            // Each stream is its own decoder on the headset. Past its limit the bitrate would be
            // clamped by the encoder, or not decoded in time, so it goes to the next stream.
            let decoder_max_bps = config
                .server
                .decoder_limits
                .map(|limits| limits.max_bitrate_bps);
            desktop_bitrate::split_bitrate(
                total_bps,
                decoder_max_bps,
                &demands,
                focus.as_ref(),
                &mut shares,
            );
            // The stream holding the watched source runs at its full rate at once, before the
            // look order settles; otherwise the one source looked at most recently does.
            let watched_stream = watched.and_then(|watched| {
                streams.iter().position(|stream| {
                    stream
                        .plan
                        .info
                        .regions
                        .iter()
                        .any(|(source, _)| *source == watched)
                })
            });
            let leaders = (0..demands.len())
                .filter(|&index| desktop_bitrate::look_rank(&demands, index) == 0)
                .count();
            for (index, stream) in streams.iter_mut().enumerate() {
                let bitrate_bps = shares[index];
                let front = match watched_stream {
                    Some(front) => index == front,
                    None => desktop_bitrate::look_rank(&demands, index) == 0 && leaders == 1,
                };
                let was_focused = stream.focused;
                stream.focused = focus.is_some() && front && !stream.sight.is_paused();
                let next_cap = match &focus {
                    Some(focus) if !front => focus.background_fps.clamp(1.0, rates[index].max(1.0)),
                    _ => rates[index],
                };
                if stream.focused && (!was_focused || next_cap > stream.frame_cap) {
                    stream.next_due = now;
                    stream.frame_pace = None;
                }
                stream.frame_cap = next_cap;
                let fps = desktop_bitrate::budget_fps(
                    usage.used_fps(stream.plan.info.stream),
                    stream.frame_cap,
                );
                // Each change reconfigures the encoder, and with "Image corruption fix" on, costs
                // a key frame. A small move from lending is not worth either.
                let rate_changed = stream.granted.is_none_or(|g| {
                    rate_moved(g.bps, bitrate_bps)
                        || (fps - g.fps).abs() >= g.fps * RATE_STEP as f32
                });
                // A paused stream encodes nothing; it gets its share when it resumes.
                if stream.sight.is_paused() || !rate_changed {
                    continue;
                }
                stream.granted = Some(GrantedRate {
                    bps: bitrate_bps,
                    fps,
                });
                desktop_encoder::set_desktop_stream_rate(stream.plan.info.stream, bitrate_bps, fps);
            }
            if (look_moved || sight_changed) && streams.len() > 1 {
                let split: Vec<String> = streams
                    .iter()
                    .map(|stream| {
                        if stream.sight.is_paused() {
                            return format!("{} paused", stream.plan.info.stream);
                        }
                        format!(
                            "{} {} Mbps / {} fps",
                            stream.plan.info.stream,
                            stream.granted.map_or(0, |g| g.bps) / 1_000_000,
                            stream.frame_cap.round()
                        )
                    })
                    .collect();
                info!(
                    "Desktop bitrate follows the look and view: {}",
                    split.join(", ")
                );
            }
        }

        let now = Instant::now();
        let focused = streams
            .iter()
            .position(|stream| stream.focused && !stream.sight.is_paused());
        match focused {
            None => {
                due.clear();
                due.extend((0..streams.len()).filter(|&index| {
                    streams[index].next_due <= now && !streams[index].sight.is_paused()
                }));
                if !due.is_empty() {
                    encode_streams(
                        &mut streams,
                        &due,
                        &mut regions,
                        &mut last_timestamp_ns,
                        &mut logged_failure,
                    );
                }
            }
            Some(focused) => {
                // The looked-at stream is encoded on its own and on time. The others use the
                // encoder in the gap before its next frame, the longest waiting first. One that
                // never fits, such as a video, still encodes once it has waited its frame period.
                // Its window drawing a frame encodes it at once, so the picture does not wait
                // for the next tick, but never faster than its frame rate.
                let stream = &streams[focused];
                let period = Duration::from_secs_f32(1.0 / stream.frame_cap.max(1.0));
                let frame_ready = focused_frame && stream.frame_pace.is_none_or(|pace| now >= pace);
                if stream.next_due <= now || frame_ready {
                    let encoded = encode_streams(
                        &mut streams,
                        &[focused],
                        &mut regions,
                        &mut last_timestamp_ns,
                        &mut logged_failure,
                    );
                    if encoded > 0 {
                        streams[focused].frame_pace =
                            Some(next_frame_pace(streams[focused].frame_pace, now, period));
                    }
                }
                while shared.running.load(Ordering::Acquire) {
                    let now = Instant::now();
                    let gap = streams[focused].next_due.saturating_duration_since(now);
                    let Some(next) = (0..streams.len())
                        .filter(|&index| {
                            if index == focused
                                || streams[index].sight.is_paused()
                                || streams[index].next_due > now
                            {
                                return false;
                            }
                            let stream = &streams[index];
                            let period = Duration::from_secs_f32(1.0 / stream.frame_cap.max(1.0));
                            let overdue = now.saturating_duration_since(stream.next_due);
                            background_encode_now(gap, stream.encode_cost, overdue, period)
                        })
                        .min_by_key(|&index| streams[index].next_due)
                    else {
                        break;
                    };
                    let started = Instant::now();
                    encode_streams(
                        &mut streams,
                        &[next],
                        &mut regions,
                        &mut last_timestamp_ns,
                        &mut logged_failure,
                    );
                    let took = started.elapsed();
                    let cost = &mut streams[next].encode_cost;
                    *cost = cost.mul_f32(0.8) + took.mul_f32(0.2);
                }
            }
        }

        // Export capture-only D3D11 KMT shared textures for PC-composited VR overlay overflow panels.
        let pc_sources = sources.lock().pc_composite_sources.clone();
        let pc_sources_changed = pc_sources != last_pc_sources;
        if pc_sources_changed {
            last_pc_sources = pc_sources.clone();
        }
        let now = Instant::now();
        if pc_sources.is_empty() {
            if !published_pc_textures.is_empty() || pc_sources_changed {
                let _ = desktop_encoder::export_desktop_shared(&[]);
                if !published_pc_textures.is_empty() {
                    published_pc_textures.clear();
                    context.publish_pc_composite_textures(Vec::new());
                }
            }
        } else if pc_sources_changed || now >= next_pc_export {
            let exported = desktop_encoder::export_desktop_shared(&pc_sources);
            next_pc_export = Instant::now() + PC_EXPORT_INTERVAL;
            if exported != published_pc_textures {
                context.publish_pc_composite_textures(exported.clone());
                published_pc_textures = exported;
            }
        }

        // A background stream that is due but waiting out its frame period wakes then, so a
        // slow looked-at stream does not hold it there.
        let now = Instant::now();
        let mut wake = streams
            .iter()
            .enumerate()
            .filter(|(_, stream)| !stream.sight.is_paused())
            .map(|(index, stream)| {
                if focused.is_none_or(|focused| index == focused) || stream.next_due > now {
                    stream.next_due
                } else {
                    let period = Duration::from_secs_f32(1.0 / stream.frame_cap.max(1.0));
                    stream.next_due + period
                }
            })
            .min()
            .unwrap_or_else(|| Instant::now() + IDLE_WAIT);
        if !last_pc_sources.is_empty() {
            wake = wake.min(next_pc_export);
        }
        let sleep = wake
            .saturating_duration_since(Instant::now())
            .min(IDLE_WAIT);
        // The looked-at window's frames end the wait early. Other sources keep the tick.
        let watched = focused
            .and_then(
                |focused| match streams[focused].plan.info.regions.as_slice() {
                    [(StreamSourceId::Window(hwnd), _)] => Some(*hwnd),
                    _ => None,
                },
            )
            .unwrap_or(0);
        if watched != watched_window {
            desktop_encoder::watch_desktop_window(watched);
            watched_window = watched;
        }
        focused_frame = !sleep.is_zero() && desktop_encoder::wait_desktop_frame(sleep);
    }
}

/// Encodes `indices` from one capture of their sources and moves each one's next frame on by its
/// period. Returns how many were handed to their encoder; a stream whose sources did not change
/// is skipped.
fn encode_streams(
    streams: &mut [LiveStream],
    indices: &[usize],
    regions: &mut Vec<DesktopRegion>,
    last_timestamp_ns: &mut u64,
    logged_failure: &mut bool,
) -> u32 {
    let now = Instant::now();
    let mut timestamp_ns = u64::try_from(EPOCH.elapsed().as_nanos()).unwrap_or(u64::MAX);
    if timestamp_ns <= *last_timestamp_ns {
        timestamp_ns = *last_timestamp_ns + 1;
    }
    *last_timestamp_ns = timestamp_ns;

    let encoders: Vec<&DesktopEncoder> = indices
        .iter()
        .map(|&index| &streams[index].encoder)
        .collect();
    regions.clear();
    for (slot, &index) in indices.iter().enumerate() {
        regions.extend(stream_regions(slot as u32, &streams[index].plan.info));
    }
    let outcome = desktop_encoder::encode_desktop_frame(&encoders, regions, timestamp_ns);
    if outcome.every_stream {
        *logged_failure = false;
    } else if !*logged_failure {
        error!("Desktop capture did not produce every picture");
        *logged_failure = true;
    }
    for &index in indices {
        let stream = &mut streams[index];
        let period = Duration::from_secs_f32(1.0 / stream.frame_cap.max(1.0));
        stream.next_due = advance_due(stream.next_due, now, period);
    }
    outcome.encoded
}

/// Publishes the catalog and `streams` when they differ from what the headset has.
fn publish_streams<'a>(
    context: &dyn DesktopSessionSink,
    published: &mut Option<DesktopStreams>,
    catalog: &[DesktopSourceInfo],
    streams: impl Iterator<Item = &'a DesktopStreamInfo> + Clone,
) {
    if catalog.is_empty()
        || published.as_ref().is_some_and(|published| {
            published.sources == catalog && published.streams.iter().eq(streams.clone())
        })
    {
        return;
    }
    let next = DesktopStreams {
        sources: catalog.to_vec(),
        streams: streams.cloned().collect(),
    };
    context.publish_desktop_streams(next.clone());
    *published = Some(next);
}

/// Keeps the encoder of every stream whose picture is unchanged and builds the rest. Encoders
/// that go away are dropped first, so their hardware sessions are free for the new ones.
fn apply_plan(streams: &mut Vec<LiveStream>, plan: &[PlannedStream], config: &EncodeConfig) {
    let mut kept: Vec<LiveStream> = mem::take(streams)
        .into_iter()
        .filter(|stream| {
            plan.iter().any(|planned| {
                planned.info.stream == stream.plan.info.stream
                    && planned.picture() == stream.plan.picture()
                    && planned.info.foveation == stream.plan.info.foveation
                    && planned.info.views == stream.plan.info.views
            })
        })
        .collect();
    for planned in plan {
        if let Some(index) = kept
            .iter()
            .position(|stream| stream.plan.info.stream == planned.info.stream)
        {
            let mut stream = kept.swap_remove(index);
            stream.plan = planned.clone();
            streams.push(stream);
            continue;
        }
        let settings = desktop_encoder::make_desktop_settings(
            &config.settings,
            &config.app,
            &config.server,
            planned.picture(),
        );
        let foveation = planned.info.foveation.as_ref();
        match DesktopEncoder::new(
            &settings,
            planned.info.stream,
            foveation,
            planned.info.views,
        ) {
            Some(encoder) => streams.push(LiveStream {
                plan: planned.clone(),
                encoder,
                next_due: Instant::now(),
                granted: None,
                frame_cap: planned.fps,
                focused: false,
                frame_pace: None,
                encode_cost: Duration::from_millis(5),
                sight: StreamSight::new(Instant::now()),
                foveation_center: foveation.map_or([0.0; 2], |params| params.center_shifts[0]),
            }),
            None => error!(
                "Desktop stream {} ({}x{}) has no encoder",
                planned.info.stream, planned.info.width, planned.info.height
            ),
        }
    }
}

/// The regions of one stream's picture, for the encoder at `encoder` in this frame's list.
fn stream_regions(
    encoder: u32,
    info: &DesktopStreamInfo,
) -> impl Iterator<Item = DesktopRegion> + '_ {
    info.regions.iter().map(move |(source, picture)| {
        let (kind, id) = source_capture(*source);
        DesktopRegion {
            encoder,
            kind,
            id,
            picture: *picture,
        }
    })
}

fn primary_output_rect() -> Option<RECT> {
    static CACHED: OnceLock<Option<RECT>> = OnceLock::new();
    *CACHED.get_or_init(|| unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let output = adapter.EnumOutputs(0).ok()?;
        let rect = output.GetDesc().ok()?.DesktopCoordinates;
        (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
    })
}

#[derive(Clone, Copy)]
enum MouseButton {
    Left,
    Right,
}

impl MouseButton {
    fn from_right(right: bool) -> Self {
        if right { Self::Right } else { Self::Left }
    }

    fn is_right(self) -> bool {
        matches!(self, Self::Right)
    }
}

#[derive(Default)]
struct MouseHold {
    held: Option<MouseButton>,
    x: f32,
    y: f32,
    source: StreamSourceId,
}

impl MouseHold {
    fn apply(&mut self, sources: &LiveSources, pointer: balvr_packets::DesktopPointer) {
        if !pointer.x.is_finite() || !pointer.y.is_finite() {
            return;
        }
        let x = pointer.x.clamp(0.0, 1.0);
        let y = pointer.y.clamp(0.0, 1.0);
        if pointer.pressed {
            if self.held.is_some() {
                place_cursor(sources, x, y, pointer.source);
            } else {
                let button = MouseButton::from_right(pointer.right_button);
                mouse_button(sources, x, y, button.is_right(), true, pointer.source);
                self.held = Some(button);
            }
        } else if let Some(button) = self.held.take() {
            mouse_button(sources, x, y, button.is_right(), false, self.source);
        }
        self.x = x;
        self.y = y;
        self.source = pointer.source;
    }

    fn place(&mut self, x: f32, y: f32, source: StreamSourceId) {
        self.x = x;
        self.y = y;
        self.source = source;
    }

    /// Follow a ray while no button is held. A press keeps the cursor still until it becomes a drag.
    fn track(&mut self, sources: &LiveSources, cursor: balvr_packets::DesktopCursor) {
        if self.held.is_some() || !cursor.x.is_finite() || !cursor.y.is_finite() {
            return;
        }
        let x = cursor.x.clamp(0.0, 1.0);
        let y = cursor.y.clamp(0.0, 1.0);
        place_cursor(sources, x, y, cursor.source);
        self.x = x;
        self.y = y;
        self.source = cursor.source;
    }

    fn release(&mut self, sources: &LiveSources) {
        if let Some(button) = self.held.take() {
            mouse_button(
                sources,
                self.x,
                self.y,
                button.is_right(),
                false,
                self.source,
            );
        }
    }
}

#[derive(Default)]
struct Wheel {
    pending_x: f32,
    pending_y: f32,
}

impl Wheel {
    /// Place the cursor on the ray hit, then turn the summed stick into wheel notches.
    fn apply(
        &mut self,
        sources: &LiveSources,
        mouse: &mut MouseHold,
        scroll: balvr_packets::DesktopScroll,
    ) {
        if !scroll.x.is_finite() || !scroll.y.is_finite() {
            return;
        }
        let x = scroll.x.clamp(0.0, 1.0);
        let y = scroll.y.clamp(0.0, 1.0);
        place_cursor(sources, x, y, scroll.source);
        mouse.place(x, y, scroll.source);
        if !scroll.wheel_x.is_finite() || !scroll.wheel_y.is_finite() {
            return;
        }
        self.pending_x += scroll.wheel_x;
        self.pending_y += scroll.wheel_y;
        let emit_x = (self.pending_x / WHEEL_NOTCH).trunc() * WHEEL_NOTCH;
        let emit_y = (self.pending_y / WHEEL_NOTCH).trunc() * WHEEL_NOTCH;
        self.pending_x -= emit_x;
        self.pending_y -= emit_y;
        if emit_y != 0.0 {
            mouse_wheel(emit_y as i32, false);
        }
        if emit_x != 0.0 {
            mouse_wheel(emit_x as i32, true);
        }
    }
}

const WHEEL_NOTCH: f32 = 120.0;

fn mouse_wheel(delta: i32, horizontal: bool) {
    if delta == 0 {
        return;
    }
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    unsafe {
        SendInput(&input, mem::size_of::<INPUT>() as i32);
    }
}

fn place_cursor(sources: &LiveSources, x: f32, y: f32, source: StreamSourceId) {
    if let StreamSourceId::Window(hwnd) = source {
        focus_window(hwnd);
    }
    let Some((px, py)) = desktop_pixel(sources, x, y, source) else {
        return;
    };
    unsafe {
        SetCursorPos(px, py).ok();
    }
}

fn mouse_button(
    sources: &LiveSources,
    x: f32,
    y: f32,
    right: bool,
    pressed: bool,
    source: StreamSourceId,
) {
    place_cursor(sources, x, y, source);
    let flags = if right {
        if pressed {
            MOUSEEVENTF_RIGHTDOWN
        } else {
            MOUSEEVENTF_RIGHTUP
        }
    } else if pressed {
        MOUSEEVENTF_LEFTDOWN
    } else {
        MOUSEEVENTF_LEFTUP
    };
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    unsafe {
        SendInput(&input, mem::size_of::<INPUT>() as i32);
    }
}

/// Keys the headset's keyboard holds down on the PC, in press order, so a headset that leaves
/// mid-press does not leave them stuck.
#[derive(Default)]
struct KeyboardHold {
    held: Vec<u16>,
}

impl KeyboardHold {
    /// Notes a key going down or up. False for a code that is no virtual key, which is not sent.
    fn record(&mut self, key: DesktopKey) -> bool {
        if key.vk == 0 || key.vk > 0xFE {
            return false;
        }
        if key.down {
            // Auto-repeat sends more downs of a held key.
            if !self.held.contains(&key.vk) {
                self.held.push(key.vk);
            }
        } else {
            self.held.retain(|&vk| vk != key.vk);
        }
        true
    }

    /// The held keys, last pressed first, now counted as up.
    fn take_held(&mut self) -> impl Iterator<Item = u16> {
        mem::take(&mut self.held).into_iter().rev()
    }

    fn release(&mut self) {
        for vk in self.take_held() {
            send_key(vk, false);
        }
    }
}

/// Whether `vk` is sent as an extended key. `scan` is its `MAPVK_VK_TO_VSC_EX` scan code,
/// whose high byte is 0xE0 or 0xE1 for an extended one. Some extended keys map without it.
fn is_extended_key(vk: u16, scan: u32) -> bool {
    matches!((scan >> 8) & 0xFF, 0xE0 | 0xE1)
        || [
            VK_LEFT,
            VK_UP,
            VK_RIGHT,
            VK_DOWN,
            VK_INSERT,
            VK_DELETE,
            VK_HOME,
            VK_END,
            VK_PRIOR,
            VK_NEXT,
            VK_RCONTROL,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
            VK_APPS,
            VK_NUMLOCK,
            VK_DIVIDE,
            VK_SNAPSHOT,
        ]
        .contains(&VIRTUAL_KEY(vk))
}

/// Presses or releases `vk` in the foreground window. The scan code goes along for games that
/// read scan codes rather than virtual keys.
fn send_key(vk: u16, down: bool) {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_key(vk, scan) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = [INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: (scan & 0xFF) as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    unsafe {
        SendInput(&input, mem::size_of::<INPUT>() as i32);
    }
}

/// `x` and `y` are 0..1 across the chosen desktop or window, origin at the top left.
fn desktop_pixel(
    sources: &LiveSources,
    x: f32,
    y: f32,
    source: StreamSourceId,
) -> Option<(i32, i32)> {
    let rect = screen_rect(sources, source)?;
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    let px = rect.left + (x.clamp(0.0, 1.0) * (width - 1) as f32).round() as i32;
    let py = rect.top + (y.clamp(0.0, 1.0) * (height - 1) as f32).round() as i32;
    Some((px, py))
}

fn screen_rect(sources: &LiveSources, source: StreamSourceId) -> Option<RECT> {
    match source {
        StreamSourceId::Monitor(index) => sources
            .monitors
            .iter()
            .find(|(id, _, _, _)| *id == StreamSourceId::Monitor(index))
            .map(|(_, rect, _, _)| *rect)
            .or_else(|| {
                if index == 0 {
                    primary_output_rect()
                } else {
                    None
                }
            }),
        StreamSourceId::Window(hwnd) => window_rect(hwnd),
        StreamSourceId::Video(_) => None,
    }
}

/// Capture kind and native id. A window is captured on its own, so two windows stacked on the
/// desktop stay distinct and its picture is the whole capture.
fn source_capture(source: StreamSourceId) -> (u32, u64) {
    match source {
        StreamSourceId::Monitor(index) => (desktop_encoder::DESKTOP_MONITOR, u64::from(index)),
        StreamSourceId::Window(hwnd) => (desktop_encoder::DESKTOP_WINDOW, hwnd),
        StreamSourceId::Video(id) => (desktop_encoder::DESKTOP_VIDEO, u64::from(id)),
    }
}

/// Raises a window without waiting on it. A hung window never answers `BringWindowToTop` or
/// `ShowWindow`, and waiting here stalls every later desktop event.
fn focus_window(hwnd_value: u64) {
    let hwnd = HWND(hwnd_value as *mut _);
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return;
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let foreground = GetForegroundWindow();
        if foreground == hwnd {
            return;
        }
        let current = GetCurrentThreadId();
        // Sharing input with a hung thread can stall this one too.
        let foreground_thread = if IsHungAppWindow(foreground).as_bool() {
            0
        } else {
            GetWindowThreadProcessId(foreground, None)
        };
        let target_thread = GetWindowThreadProcessId(hwnd, None);
        let attached_foreground = foreground_thread != 0
            && foreground_thread != current
            && AttachThreadInput(foreground_thread, current, true.into()).as_bool();
        let attached_target = target_thread != 0
            && target_thread != current
            && target_thread != foreground_thread
            && AttachThreadInput(target_thread, current, true.into()).as_bool();
        let _ = SetForegroundWindow(hwnd);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE,
        );
        if attached_target {
            let _ = AttachThreadInput(target_thread, current, false.into());
        }
        if attached_foreground {
            let _ = AttachThreadInput(foreground_thread, current, false.into());
        }
    }
}

/// The share moved far enough from what the encoder has to be worth reconfiguring it.
fn rate_moved(granted_bps: u64, bitrate_bps: u64) -> bool {
    if granted_bps == 0 {
        return bitrate_bps != 0;
    }
    (bitrate_bps as f64 - granted_bps as f64).abs() >= granted_bps as f64 * RATE_STEP
}

fn window_rect(hwnd: u64) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect).ok()? };
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn refresh_sources(sources: &mut LiveSources) {
    let outputs = desktop_encoder::desktop_outputs();
    sources.monitors = outputs
        .into_iter()
        .filter_map(|output| {
            let width = output.right.saturating_sub(output.left).max(0) as u32;
            let height = output.bottom.saturating_sub(output.top).max(0) as u32;
            if width == 0 || height == 0 {
                return None;
            }
            Some((
                StreamSourceId::Monitor(output.index),
                RECT {
                    left: output.left,
                    top: output.top,
                    right: output.right,
                    bottom: output.bottom,
                },
                width,
                height,
            ))
        })
        .collect();
    if sources.monitors.is_empty()
        && let Some(rect) = primary_output_rect()
    {
        sources.monitors.push((
            StreamSourceId::Monitor(0),
            rect,
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        ));
    }
    let previous = mem::take(&mut sources.windows);
    let mut windows = enumerate_windows();
    let is_open = |hwnd: u64| unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() };
    let held = hold_shown_windows(
        &mut windows,
        &previous,
        sources.selection.explicit_values(),
        is_open,
    );
    for window in windows.iter().filter(|window| held.contains(&window.id)) {
        if !sources.held_windows.contains(&window.id) {
            info!(
                "Desktop window {:?} ({}) left the window list; still shown",
                window.id, window.name
            );
        }
    }
    sources.windows = windows;
    sources.held_windows = held;
}

/// Puts back into `windows` each window in `shown` that `windows` lacks but `previous` had, while
/// `exists` says the window is still open. Returns the windows put back.
///
/// A window can fail the list's checks for a moment, hidden, cloaked, or untitled, while it still
/// exists. A panel whose window leaves the list falls back to another source and stays there, so
/// a window a panel shows stays listed until it is closed.
fn hold_shown_windows<'a>(
    windows: &mut Vec<DesktopSourceInfo>,
    previous: &[DesktopSourceInfo],
    shown: impl IntoIterator<Item = &'a StreamSourceId>,
    exists: impl Fn(u64) -> bool,
) -> Vec<StreamSourceId> {
    let mut held = Vec::new();
    for source in shown {
        let StreamSourceId::Window(hwnd) = *source else {
            continue;
        };
        if windows.iter().any(|window| window.id == *source) || !exists(hwnd) {
            continue;
        }
        if let Some(window) = previous.iter().find(|window| window.id == *source) {
            windows.push(window.clone());
            held.push(*source);
        }
    }
    if !held.is_empty() {
        sort_windows(windows);
    }
    held
}

struct EnumCtx {
    windows: Vec<DesktopSourceInfo>,
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
    if unsafe { !IsWindowVisible(hwnd).as_bool() } {
        return BOOL(1);
    }
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    let tool = ex & WS_EX_TOOLWINDOW.0 != 0;
    let app = ex & WS_EX_APPWINDOW.0 != 0;
    if tool && !app {
        return BOOL(1);
    }
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }.unwrap_or(HWND(std::ptr::null_mut()));
    if !owner.0.is_null() && !app {
        return BOOL(1);
    }
    let mut cloaked = 0u32;
    let _ = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            mem::size_of::<u32>() as u32,
        )
    };
    if cloaked != 0 {
        return BOOL(1);
    }
    let mut title = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut title) };
    if len <= 0 {
        return BOOL(1);
    }
    let name = String::from_utf16_lossy(&title[..len as usize])
        .trim()
        .to_string();
    if name.is_empty() {
        return BOOL(1);
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return BOOL(1);
    }
    // A minimized window, such as a fullscreen game after alt-tab, is a title-bar stub off
    // screen. List it at the size it comes back at, so its panel keeps the last picture.
    if unsafe { IsIconic(hwnd).as_bool() } {
        let mut placement = WINDOWPLACEMENT {
            length: mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if unsafe { GetWindowPlacement(hwnd, &mut placement) }.is_ok() {
            rect = placement.rcNormalPosition;
        }
    }
    let width = rect.right.saturating_sub(rect.left).max(0) as u32;
    let height = rect.bottom.saturating_sub(rect.top).max(0) as u32;
    if width < 32 || height < 32 {
        return BOOL(1);
    }
    ctx.windows.push(DesktopSourceInfo {
        id: StreamSourceId::Window(hwnd.0 as u64),
        name,
        width,
        height,
    });
    BOOL(1)
}

fn enumerate_windows() -> Vec<DesktopSourceInfo> {
    let mut ctx = EnumCtx {
        windows: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(enum_window), LPARAM(&mut ctx as *mut EnumCtx as isize)).ok();
    }
    sort_windows(&mut ctx.windows);
    ctx.windows
}

fn sort_windows(windows: &mut [DesktopSourceInfo]) {
    windows.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
}

fn single_instance() -> bool {
    let name: Vec<u16> = "Local\\BALVRDesktopStreamer\0".encode_utf16().collect();
    unsafe {
        match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
            // The handle is never closed, so this process holds the mutex until it exits.
            Ok(_) => GetLastError() != ERROR_ALREADY_EXISTS,
            Err(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(vk: u16, down: bool) -> DesktopKey {
        DesktopKey { vk, down }
    }

    #[test]
    fn extended_keys_by_scan_prefix_or_vk() {
        // Right Ctrl maps to 0xE01D; an arrow can map without its prefix.
        assert!(is_extended_key(VK_RCONTROL.0, 0xE01D));
        assert!(is_extended_key(VK_LEFT.0, 0x4B));
        assert!(is_extended_key(0x13, 0xE11D)); // Pause
        assert!(is_extended_key(VK_DIVIDE.0, 0x35));
        assert!(!is_extended_key(0x41, 0x1E)); // A
        assert!(!is_extended_key(0xA2, 0x1D)); // Left Ctrl
        assert!(!is_extended_key(0x0D, 0x1C)); // Enter
    }

    #[test]
    fn keyboard_hold_releases_held_keys_last_first_once() {
        let mut hold = KeyboardHold::default();
        for event in [
            key(0x10, true),
            key(0x11, true),
            key(0x41, true),
            key(0x41, true), // auto-repeat
            key(0x42, true),
            key(0x11, false),
            key(0x41, true),
        ] {
            assert!(hold.record(event));
        }
        assert_eq!(hold.take_held().collect::<Vec<_>>(), [0x42, 0x41, 0x10]);
        assert_eq!(hold.take_held().count(), 0);
    }

    #[test]
    fn keyboard_hold_ignores_codes_that_are_no_key() {
        let mut hold = KeyboardHold::default();
        assert!(!hold.record(key(0, true)));
        assert!(!hold.record(key(0xFF, true)));
        assert!(!hold.record(key(0x1234, true)));
        assert!(hold.record(key(0xFE, true)));
        assert_eq!(hold.take_held().collect::<Vec<_>>(), [0xFE]);
    }

    fn listed(hwnd: u64, name: &str) -> DesktopSourceInfo {
        DesktopSourceInfo {
            id: StreamSourceId::Window(hwnd),
            name: name.to_string(),
            width: 1280,
            height: 720,
        }
    }

    #[test]
    fn a_shown_window_missing_from_one_refresh_stays_listed_until_closed() {
        let previous = vec![
            listed(7, "b video"),
            listed(9, "a video"),
            listed(11, "c idle"),
        ];
        let shown = [
            StreamSourceId::Monitor(0),
            StreamSourceId::Window(7),
            StreamSourceId::Window(9),
            // A copy panel showing the same window.
            StreamSourceId::Window(7),
            StreamSourceId::Window(11),
        ];

        // 7 failed the list's checks this refresh but still exists; 11 was closed; 9 is listed.
        let mut windows = vec![listed(9, "a video")];
        let held = hold_shown_windows(&mut windows, &previous, &shown, |hwnd| hwnd != 11);
        assert_eq!(held, vec![StreamSourceId::Window(7)]);
        assert_eq!(windows, vec![listed(9, "a video"), listed(7, "b video")]);

        // Closed for good: the next refresh drops it, so its panel can fall back.
        let previous = windows;
        let mut windows = vec![listed(9, "a video")];
        let held = hold_shown_windows(&mut windows, &previous, &shown, |hwnd| hwnd == 9);
        assert!(held.is_empty());
        assert_eq!(windows, vec![listed(9, "a video")]);
    }

    fn shown(id: StreamSourceId, width: u32, height: u32) -> ShownSource {
        ShownSource {
            id,
            width,
            height,
            long_side_cap: None,
            views: [1, 1],
            fovea: None,
        }
    }

    #[test]
    fn one_source_fills_the_frame_and_two_keep_their_aspect() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let alone = layout_stream_sources(&[(monitor, 16.0 / 9.0)], 1.0);
        assert_eq!(alone, vec![(monitor, [0.0, 0.0, 1.0, 1.0])]);

        let shared = layout_stream_sources(&[(monitor, 2.0), (window, 1.0)], 1.0);
        assert_eq!(shared.len(), 2);
        let picture_aspect = 1.0;
        for (id, rect) in &shared {
            let aspect = id_aspect(*id);
            let cell = ((rect[2] - rect[0]) / (rect[3] - rect[1])) * picture_aspect;
            assert!((cell - aspect).abs() < 1e-4, "{id:?} {rect:?} {cell}");
        }
        assert!(shared[0].1[0] < shared[1].1[0]);
    }

    fn id_aspect(id: StreamSourceId) -> f32 {
        match id {
            StreamSourceId::Monitor(_) => 2.0,
            StreamSourceId::Window(_) | StreamSourceId::Video(_) => 1.0,
        }
    }

    #[test]
    fn extra_sources_each_get_the_long_side() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let third = StreamSourceId::Window(9);
        let layout = DesktopStreamLayout::Shared {
            width: 2560,
            height: 1440,
        };
        let one = plan_streams(layout, &[shown(monitor, 2560, 1440)], 90.0, &[]);
        assert_eq!(one.len(), 1);
        assert_eq!((one[0].info.width, one[0].info.height), (2560, 1440));

        let plan = plan_streams(
            layout,
            &[
                shown(monitor, 2560, 1440),
                shown(window, 800, 600),
                shown(third, 1080, 1920),
            ],
            90.0,
            &[],
        );
        assert_eq!(plan.len(), 3);
        let pictures: Vec<(u32, u32)> = plan
            .iter()
            .map(|planned| (planned.info.width, planned.info.height))
            .collect();
        assert_eq!(pictures, vec![(2560, 1440), (2560, 1920), (1440, 2560)]);
        assert!(plan.iter().all(|planned| planned.info.regions.len() == 1));
        assert!(plan.iter().all(|planned| planned.fps == 90.0));
    }

    #[test]
    fn a_source_is_encoded_no_larger_than_its_panels_need() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let capped = |source: ShownSource, cap| ShownSource {
            long_side_cap: Some(cap),
            ..source
        };
        let shared = DesktopStreamLayout::Shared {
            width: 2560,
            height: 1440,
        };
        let alone = plan_streams(
            shared,
            &[capped(shown(monitor, 2560, 1440), 1280)],
            90.0,
            &[],
        );
        assert_eq!((alone[0].info.width, alone[0].info.height), (1280, 720));

        // Each source on its own: the cap shrinks one, and a cap above the layout's long side
        // does not enlarge the other.
        let plan = plan_streams(
            shared,
            &[
                capped(shown(monitor, 2560, 1440), 960),
                capped(shown(window, 1080, 1920), 3840),
            ],
            90.0,
            &[],
        );
        let pictures: Vec<(u32, u32)> = plan
            .iter()
            .map(|planned| (planned.info.width, planned.info.height))
            .collect();
        assert_eq!(pictures, vec![(960, 544), (1440, 2560)]);
    }

    #[test]
    fn per_source_size_follows_the_source_aspect_in_aligned_edges() {
        assert_eq!(per_source_size(1920, 2560, 1440), (1920, 1088));
        assert_eq!(per_source_size(1920, 1080, 1920), (1088, 1920));
        assert_eq!(per_source_size(1920, 800, 600), (1920, 1440));
        assert_eq!(per_source_size(1920, 1920, 1920), (1920, 1920));
        // A sliver keeps at least one block.
        assert_eq!(per_source_size(1920, 10_000, 10), (1920, PICTURE_ALIGN));
        // The long side is aligned too.
        assert_eq!(per_source_size(1000, 1000, 500), (1008, 512));
        for (width, height) in [(1366, 768), (1280, 1024), (333, 777)] {
            let (encoded_width, encoded_height) = per_source_size(2048, width, height);
            assert_eq!(encoded_width % PICTURE_ALIGN, 0);
            assert_eq!(encoded_height % PICTURE_ALIGN, 0);
            assert_eq!(encoded_width.max(encoded_height), 2048);
            let aspect = width as f32 / height as f32;
            let encoded = encoded_width as f32 / encoded_height as f32;
            // Rounding moves the short edge by at most half a block, plus the pixel rounding.
            let short = encoded_width.min(encoded_height) as f32;
            let slack = (PICTURE_ALIGN as f32 / 2.0 + 1.0) / short;
            assert!((encoded / aspect - 1.0).abs() <= slack, "{width}x{height}");
        }
    }

    #[test]
    fn per_source_streams_keep_their_numbers_while_shown() {
        let monitor = StreamSourceId::Monitor(0);
        let landscape = StreamSourceId::Window(7);
        let portrait = StreamSourceId::Window(9);
        let layout = DesktopStreamLayout::PerSource { long_side: 1920 };

        let first = plan_streams(
            layout,
            &[shown(monitor, 2560, 1440), shown(landscape, 800, 600)],
            72.0,
            &[],
        );
        let streams: Vec<(u8, u32, u32)> = first
            .iter()
            .map(|plan| (plan.info.stream, plan.info.width, plan.info.height))
            .collect();
        assert_eq!(streams, vec![(0, 1920, 1088), (1, 1920, 1440)]);
        assert!(first.iter().all(|plan| plan.fps == 72.0));
        assert_eq!(
            first[1].info.regions,
            vec![(landscape, [0.0, 0.0, 1.0, 1.0])]
        );

        let second = plan_streams(
            layout,
            &[shown(landscape, 800, 600), shown(portrait, 600, 800)],
            72.0,
            &first,
        );
        let streams: Vec<(u8, u32, u32)> = second
            .iter()
            .map(|plan| (plan.info.stream, plan.info.width, plan.info.height))
            .collect();
        // The window that stayed keeps stream 1 and its picture; the new one takes the free 0.
        assert_eq!(streams, vec![(1, 1920, 1440), (0, 1440, 1920)]);
        assert_eq!(second[0], first[1]);
    }

    #[test]
    fn the_first_monitor_shows_only_before_any_panel_chose() {
        let monitor = StreamSourceId::Monitor(0);
        let mut sources = LiveSources {
            monitors: vec![(monitor, RECT::default(), 1920, 1080)],
            ..Default::default()
        };
        assert_eq!(sources.shown_sources(), vec![shown(monitor, 1920, 1080)]);

        // Every panel deleted: nothing is shown, so nothing is encoded.
        sources.selection.select(3, monitor);
        sources.selection.close(3);
        assert!(sources.shown_sources().is_empty());
    }

    #[test]
    fn the_gaze_lands_in_its_sources_part_of_a_shared_picture() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        // A 2000x1000 picture: the monitor on the left half, the window in the right half's top.
        let info = DesktopStreamInfo {
            stream: 0,
            width: 2000,
            height: 1000,
            regions: vec![
                (monitor, [0.0, 0.0, 0.5, 1.0]),
                (window, [0.5, 0.0, 1.0, 0.5]),
            ],
            foveation: None,
            views: [1, 1],
        };
        let gaze = DesktopGaze {
            source: window,
            x: 0.5,
            y: 0.5,
            radius: 0.1,
        };
        // The window is 1000x500 here, so a tenth of its long side is 100 pixels.
        let [x, y, across, down] = stream_focus(&info, &gaze).unwrap();
        assert!(
            (x - 0.75).abs() < 1e-6 && (y - 0.25).abs() < 1e-6,
            "{x} {y}"
        );
        assert!(
            (across - 0.05).abs() < 1e-6 && (down - 0.1).abs() < 1e-6,
            "{across} {down}"
        );
        // A stream without the gazed source has no focus.
        let other = DesktopGaze {
            source: StreamSourceId::Window(9),
            ..gaze
        };
        assert_eq!(stream_focus(&info, &other), None);
    }

    #[test]
    fn a_streams_sharp_radius_is_the_largest_of_its_sources_in_one_view() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let reported = |id, fovea| ShownSource {
            fovea,
            ..shown(id, 1000, 1000)
        };
        // A 2000x1000 picture holding a 1000x1000 monitor and a 1000x500 window. A tenth of each
        // one's long side is 100 pixels: a twentieth of the picture across, a tenth down.
        let shared = DesktopStreamInfo {
            stream: 0,
            width: 2000,
            height: 1000,
            regions: vec![
                (monitor, [0.0, 0.0, 0.5, 1.0]),
                (window, [0.5, 0.0, 1.0, 0.5]),
            ],
            foveation: None,
            views: [1, 1],
        };
        let both = [reported(monitor, Some(100)), reported(window, Some(100))];
        let [across, down] = stream_fovea(&shared, [1, 1], &both).unwrap();
        assert!(
            (across - 0.05).abs() < 1e-6 && (down - 0.1).abs() < 1e-6,
            "{across} {down}"
        );
        // The source that needs more of its picture sharp sets it: 200 pixels from the window.
        let wider = [reported(monitor, Some(100)), reported(window, Some(200))];
        let [across, down] = stream_fovea(&shared, [1, 1], &wider).unwrap();
        assert!(
            (across - 0.1).abs() < 1e-6 && (down - 0.2).abs() < 1e-6,
            "{across} {down}"
        );
        // One source without a report, as without eye tracking, leaves the setting alone.
        let silent = [reported(monitor, Some(100)), reported(window, None)];
        assert_eq!(stream_fovea(&shared, [1, 1], &silent), None);
        assert_eq!(
            stream_fovea(&shared, [1, 1], &[reported(monitor, Some(100))]),
            None
        );

        // A side by side picture: a tenth of its 2000 pixel long side is 200, a fifth of one view
        // across and of its height down.
        let stereo = DesktopStreamInfo {
            regions: vec![(monitor, [0.0, 0.0, 1.0, 1.0])],
            ..shared
        };
        let [across, down] = stream_fovea(&stereo, [2, 1], &both[..1]).unwrap();
        assert!(
            (across - 0.2).abs() < 1e-6 && (down - 0.2).abs() < 1e-6,
            "{across} {down}"
        );
    }

    #[test]
    fn a_stream_runs_at_its_fastest_sources_limit() {
        let monitor = StreamSourceId::Monitor(0);
        let window = StreamSourceId::Window(7);
        let detail = |source, max_fps| DesktopSourceDetail {
            source,
            long_side: 1920,
            max_fps,
            gaze_deg: 0,
            in_view: true,
            views: [1, 1],
            fovea: None,
        };
        let stream = |sources: &[StreamSourceId]| DesktopStreamInfo {
            stream: 0,
            width: 1920,
            height: 1080,
            regions: sources
                .iter()
                .map(|&source| (source, [0.0, 0.0, 1.0, 1.0]))
                .collect(),
            foveation: None,
            views: [1, 1],
        };
        let mut sources = LiveSources::default();
        // Before the headset says anything, nothing is limited.
        assert_eq!(sources.frame_limit(&stream(&[monitor])), None);

        sources.detail = [
            (monitor, detail(monitor, Some(10))),
            (window, detail(window, Some(30))),
        ]
        .into_iter()
        .collect();
        assert_eq!(sources.frame_limit(&stream(&[monitor])), Some(10.0));
        // A stream shared by both runs at the faster one's rate.
        assert_eq!(sources.frame_limit(&stream(&[monitor, window])), Some(30.0));

        // A source a panel takes every frame of lifts the shared stream's limit.
        sources.detail.insert(window, detail(window, None));
        assert_eq!(sources.frame_limit(&stream(&[monitor, window])), None);
        assert_eq!(sources.frame_limit(&stream(&[])), None);
    }

    #[test]
    fn nothing_shown_plans_no_stream() {
        for layout in [
            DesktopStreamLayout::Shared {
                width: 1920,
                height: 1080,
            },
            DesktopStreamLayout::PerSource { long_side: 1920 },
        ] {
            assert!(plan_streams(layout, &[], 90.0, &[]).is_empty());
        }
    }

    #[test]
    fn a_background_video_encodes_at_its_cap_when_it_never_fits() {
        let period = Duration::from_millis(33);
        let cost = Duration::from_millis(15);
        let gap = Duration::from_millis(2);
        assert!(!background_encode_now(gap, cost, Duration::ZERO, period));
        assert!(!background_encode_now(
            gap,
            cost,
            Duration::from_millis(32),
            period
        ));
        assert!(background_encode_now(gap, cost, period, period));
        // A cheap capture still uses the gap, so a still panel is not held to the late slot.
        assert!(background_encode_now(
            gap,
            Duration::from_millis(1),
            Duration::ZERO,
            period
        ));
    }

    #[test]
    fn early_window_frames_absorb_jitter_without_exceeding_the_frame_cap_or_drifting_next_due() {
        let start = Instant::now();
        let period = Duration::from_secs_f64(1.0 / 90.0);

        // Early encodes never push `next_due` past one period from `now`, so looking away after a
        // fast window burst does not leave the stream scheduled seconds in the future.
        let mut next_due = start + period;
        let mut now = start;
        let mut pace = None;
        let mut encoded = 0u32;
        // Simulate a 240 Hz window waking the loop every ~4.17 ms for one full second.
        let step = Duration::from_secs_f64(1.0 / 240.0);
        while now < start + Duration::from_secs(1) {
            let frame_ready = pace.is_none_or(|at| now >= at);
            if next_due <= now || frame_ready {
                encoded += 1;
                next_due = advance_due(next_due, now, period);
                pace = Some(next_frame_pace(pace, now, period));
                assert!(next_due <= now + period);
            }
            now += step;
        }
        assert!(
            (89..=91).contains(&encoded),
            "240 Hz window over 1 s at 90 Hz cap encoded {encoded} frames"
        );

        // A 90 Hz window whose second frame lands 2 ms early still encodes immediately without
        // waiting for the next tick.
        let after_idle = start + Duration::from_secs(5);
        let pace = next_frame_pace(pace, after_idle, period);
        let jittered = after_idle + period - Duration::from_millis(2);
        assert!(jittered >= pace);
    }

    #[test]
    #[ignore = "exercises hardware D3D11 + AMF encoder"]
    fn amf_center_roi_survives_region_moves_and_stream_rebuilds() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/balvr_streamer_windows");
        encoder_ffi::prepare_native(
            &root.join("session.json").to_string_lossy(),
            &root.to_string_lossy(),
        );
        assert!(desktop_encoder::init_desktop_device(0));

        balvr_server_core::initialize_environment(afs::Layout::new(&root));
        let app = balvr_server_core::app_settings();
        let mut desktop = balvr_server_core::desktop_settings();
        desktop.picture.encoder_config.amf.center_bitrate_priority = true;
        let fov_cfg = balvr_session::DesktopFoveationConfig {
            center_size: [0.4, 0.5],
            edge_ratio: [3.0, 3.0],
        };
        let (kind, id) = source_capture(StreamSourceId::Monitor(0));

        for codec in [CodecType::H264, CodecType::Hevc] {
            let server = DesktopServerConfig {
                refresh_rate: 90.0,
                codec,
                h264_profile: balvr_session::H264Profile::High,
                use_10bit_encoder: false,
                encoding_gamma: 1.0,
                enable_hdr: false,
                decoder_limits: None,
            };
            for &(w, h) in &[(1920u32, 1088u32), (2560u32, 1440u32)] {
                let settings0 = desktop_encoder::make_desktop_settings(
                    &desktop,
                    &app,
                    &server,
                    DesktopPicture {
                        width: w,
                        height: h,
                        fps: 90.0,
                    },
                );
                let settings1 = desktop_encoder::make_desktop_settings(
                    &desktop,
                    &app,
                    &server,
                    DesktopPicture {
                        width: 1280,
                        height: 720,
                        fps: 30.0,
                    },
                );
                let (fov0, views0) = views_foveation(w, h, [1, 1], &fov_cfg);
                let (fov1, views1) = views_foveation(1280, 720, [1, 1], &fov_cfg);
                let enc0 = DesktopEncoder::new(&settings0, 0, fov0.as_ref(), views0)
                    .expect("AMF stream 0 should start");
                let enc1 = DesktopEncoder::new(&settings1, 1, fov1.as_ref(), views1)
                    .expect("AMF stream 1 should start");
                desktop_encoder::set_desktop_stream_rate(0, 150_000_000, 90.0);
                desktop_encoder::set_desktop_stream_rate(1, 20_000_000, 30.0);
                let regions = [
                    DesktopRegion {
                        encoder: 0,
                        kind,
                        id,
                        picture: [0.0, 0.0, 1.0, 1.0],
                    },
                    DesktopRegion {
                        encoder: 1,
                        kind,
                        id,
                        picture: [0.0, 0.0, 1.0, 1.0],
                    },
                ];
                let mut total_encoded = 0u32;
                for i in 0..40u64 {
                    if i % 3 == 1 {
                        let sx = (i as f32 * 0.23).sin() * 0.8;
                        let sy = (i as f32 * 0.17).cos() * 0.8;
                        enc0.set_foveation_center([sx, sy]);
                        enc1.set_foveation_center([-sx, -sy]);
                    }
                    if i == 20 {
                        desktop_encoder::set_desktop_stream_rate(0, 20_000_000, 30.0);
                        desktop_encoder::set_desktop_stream_rate(1, 150_000_000, 90.0);
                    }
                    let out = desktop_encoder::encode_desktop_frame(
                        &[&enc0, &enc1],
                        &regions,
                        (i + 1) * 11_111_111,
                    );
                    total_encoded += out.encoded;
                }
                assert!(
                    total_encoded >= 40,
                    "expected >=40 encoded frames, got {total_encoded}"
                );
            }
        }
        desktop_encoder::shutdown_desktop();
    }

    #[test]
    #[ignore = "exercises hardware D3D11 + WinRT GraphicsCapture across thread restarts"]
    fn window_capture_survives_capture_thread_restarts() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/balvr_streamer_windows");
        encoder_ffi::prepare_native(
            &root.join("session.json").to_string_lossy(),
            &root.to_string_lossy(),
        );
        balvr_server_core::initialize_environment(afs::Layout::new(&root));
        let window = enumerate_windows()
            .into_iter()
            .find(|w| w.width >= 64 && w.height >= 64)
            .expect("at least one capturable desktop window");
        let (kind, id) = source_capture(window.id);

        for session in 0..3u64 {
            std::thread::spawn(move || {
                assert!(desktop_encoder::init_desktop_device(0));
                let app = balvr_server_core::app_settings();
                let desktop = balvr_server_core::desktop_settings();
                let server = DesktopServerConfig {
                    refresh_rate: 90.0,
                    codec: CodecType::H264,
                    h264_profile: balvr_session::H264Profile::High,
                    use_10bit_encoder: false,
                    encoding_gamma: 1.0,
                    enable_hdr: false,
                    decoder_limits: None,
                };
                let settings = desktop_encoder::make_desktop_settings(
                    &desktop,
                    &app,
                    &server,
                    DesktopPicture {
                        width: 1280,
                        height: 720,
                        fps: 60.0,
                    },
                );
                let enc = DesktopEncoder::new(&settings, 0, None, [1, 1])
                    .expect("AMF stream 0 should start");
                desktop_encoder::set_desktop_stream_rate(0, 20_000_000, 60.0);
                let regions = [DesktopRegion {
                    encoder: 0,
                    kind,
                    id,
                    picture: [0.0, 0.0, 1.0, 1.0],
                }];
                for frame in 0..5u64 {
                    let _ = desktop_encoder::encode_desktop_frame(
                        &[&enc],
                        &regions,
                        (session * 10 + frame + 1) * 16_666_667,
                    );
                    std::thread::sleep(Duration::from_millis(16));
                }
                drop(enc);
                desktop_encoder::shutdown_desktop();
            })
            .join()
            .expect("capture session thread should not crash or panic");
        }
    }
}
