//! Desktop streamer side of the native encoder: the capture device, one encoder per desktop
//! stream, and the video players.

use crate::{
    encoder_ffi::{DESKTOP_RATES, DESKTOP_SINK, DesktopSink, settings_layout_matches},
    settings_bridge::{PictureFormat, bindings, encoder_settings},
};
use balvr_common::BalvrFoveatedEncodingParams;
use balvr_server_core::DesktopServerConfig;
use balvr_session::{AppSettings, DesktopSettings};
use std::{sync::Arc, time::Duration};

unsafe extern "C" {
    fn balvr_desktop_device_init(adapter_index: u32) -> bool;
    fn balvr_desktop_shutdown();
    fn balvr_desktop_outputs(out: *mut DesktopOutputDesc, capacity: u32) -> u32;
    fn balvr_desktop_session_create(
        settings: *const bindings::Settings,
        stream: u8,
        foveation: *const DesktopFoveation,
    ) -> *mut DesktopEncodeSession;
    fn balvr_desktop_session_destroy(session: *mut DesktopEncodeSession);
    fn balvr_desktop_session_insert_idr(session: *mut DesktopEncodeSession);
    fn balvr_desktop_session_set_foveation_center(
        session: *mut DesktopEncodeSession,
        shift_x: f32,
        shift_y: f32,
    );
    fn balvr_desktop_encode(
        sessions: *const *mut DesktopEncodeSession,
        session_count: u32,
        regions: *const DesktopRegion,
        region_count: u32,
        timestamp_ns: u64,
        encoded: *mut u32,
    ) -> bool;
    fn balvr_desktop_watch_window(hwnd: u64);
    fn balvr_desktop_wait_frame(timeout_us: u32) -> bool;
    fn balvr_desktop_video_open(path: *const u16, adapter_index: u32) -> u32;
    fn balvr_desktop_video_close(id: u32);
    fn balvr_desktop_video_play(id: u32) -> bool;
    fn balvr_desktop_video_pause(id: u32) -> bool;
    fn balvr_desktop_video_seek(id: u32, seconds: f64) -> bool;
    fn balvr_desktop_video_volume(id: u32, volume: f32) -> bool;
    fn balvr_desktop_video_status(id: u32, out: *mut DesktopVideoStatus) -> bool;
    fn balvr_desktop_export_shared(
        sources: *const DesktopSharedSource,
        count: u32,
        out: *mut DesktopSharedExport,
    ) -> u32;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DesktopSharedSource {
    kind: u32,
    id: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DesktopSharedExport {
    kind: u32,
    id: u64,
    shared_handle: u64,
    width: u32,
    height: u32,
    dxgi_format: u32,
}

/// Capture-only export of desktop/window/video sources into D3D11 KMT shared textures
/// for PC-side Vulkan compositing of VR overlay overflow panels.
pub fn export_desktop_shared(
    sources: &[balvr_packets::StreamSourceId],
) -> Vec<balvr_packets::overlay_ipc::PcCompositeTextureInfo> {
    if sources.is_empty() {
        unsafe {
            balvr_desktop_export_shared(std::ptr::null(), 0, std::ptr::null_mut());
        }
        return Vec::new();
    }
    let ffi_sources: Vec<DesktopSharedSource> = sources
        .iter()
        .map(|s| match *s {
            balvr_packets::StreamSourceId::Monitor(i) => DesktopSharedSource {
                kind: DESKTOP_MONITOR,
                id: u64::from(i),
            },
            balvr_packets::StreamSourceId::Window(hwnd) => DesktopSharedSource {
                kind: DESKTOP_WINDOW,
                id: hwnd,
            },
            balvr_packets::StreamSourceId::Video(id) => DesktopSharedSource {
                kind: DESKTOP_VIDEO,
                id: u64::from(id),
            },
        })
        .collect();
    let mut out = vec![DesktopSharedExport::default(); ffi_sources.len()];
    let written = unsafe {
        balvr_desktop_export_shared(
            ffi_sources.as_ptr(),
            ffi_sources.len() as u32,
            out.as_mut_ptr(),
        )
    };
    out.truncate(written as usize);
    out.into_iter()
        .filter_map(|e| {
            let source = match e.kind {
                DESKTOP_MONITOR => balvr_packets::StreamSourceId::Monitor(e.id as u32),
                DESKTOP_WINDOW => balvr_packets::StreamSourceId::Window(e.id),
                DESKTOP_VIDEO => balvr_packets::StreamSourceId::Video(e.id as u32),
                _ => return None,
            };
            Some(balvr_packets::overlay_ipc::PcCompositeTextureInfo {
                source,
                shared_handle: e.shared_handle,
                width: e.width,
                height: e.height,
                dxgi_format: e.dxgi_format,
            })
        })
        .collect()
}

pub fn set_desktop_sink(sink: Option<Arc<dyn DesktopSink>>) {
    *DESKTOP_SINK.lock() = sink;
}

/// C++ `DesktopEncodeSession`: one desktop stream's composition pass and encoder.
#[repr(C)]
struct DesktopEncodeSession {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DesktopOutputDesc {
    pub index: u32,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// One source drawn into one desktop stream's picture.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopRegion {
    /// Index of the stream's encoder in the encoders passed to `encode_desktop_frame`.
    pub encoder: u32,
    /// `DESKTOP_MONITOR` with `id` the output index, `DESKTOP_WINDOW` with `id` the HWND, or
    /// `DESKTOP_VIDEO` with `id` an open video. A window is its own capture, so one covered by
    /// another window still shows its contents.
    pub kind: u32,
    pub id: u64,
    /// Where the source sits in the stream's picture: [u0, v0, u1, v1], origin top left.
    pub picture: [f32; 4],
}

pub const DESKTOP_MONITOR: u32 = 0;
pub const DESKTOP_WINDOW: u32 = 1;
pub const DESKTOP_VIDEO: u32 = 2;

pub fn desktop_outputs() -> Vec<DesktopOutputDesc> {
    let mut outputs = vec![DesktopOutputDesc::default(); 16];
    let count = unsafe { balvr_desktop_outputs(outputs.as_mut_ptr(), outputs.len() as u32) };
    outputs.truncate(count as usize);
    outputs
}

/// Opens the desktop streamer's D3D11 device on `adapter_index`, or the first adapter.
pub fn init_desktop_device(adapter_index: u32) -> bool {
    unsafe { balvr_desktop_device_init(adapter_index) }
}

/// Drops the captures and the device. Every `DesktopEncoder` must be dropped first.
pub fn shutdown_desktop() {
    DESKTOP_RATES.lock().clear();
    unsafe { balvr_desktop_shutdown() };
}

/// C++ `DesktopVideoStatus`: where one open video's playback is.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DesktopVideoStatus {
    /// Seconds; 0 while unknown or for an endless stream.
    pub duration: f64,
    pub position: f64,
    /// 0..1.
    pub volume: f32,
    /// Native picture size, 0 x 0 until the player knows it.
    pub width: u32,
    pub height: u32,
    pub playing: u32,
    pub ended: u32,
    /// 0, or why the file cannot play: an HRESULT, else a media engine error code.
    pub error: i32,
}

/// Starts playing `path` on the desktop device, opening that device on `adapter_index` when no
/// capture runs. Its audio plays on the PC's default output device. The id of the new video, or
/// `None` when no player could be made.
pub fn open_desktop_video(path: &std::path::Path, adapter_index: u32) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let id = unsafe { balvr_desktop_video_open(wide.as_ptr(), adapter_index) };
    (id != 0).then_some(id)
}

/// Stops and forgets an open video. Its frames stay valid for a capture already using them.
pub fn close_desktop_video(id: u32) {
    unsafe { balvr_desktop_video_close(id) };
}

/// False for a video that is not open or refused the call.
pub fn play_desktop_video(id: u32) -> bool {
    unsafe { balvr_desktop_video_play(id) }
}

pub fn pause_desktop_video(id: u32) -> bool {
    unsafe { balvr_desktop_video_pause(id) }
}

/// To `seconds` from the start.
pub fn seek_desktop_video(id: u32, seconds: f64) -> bool {
    unsafe { balvr_desktop_video_seek(id, seconds) }
}

/// 0..1.
pub fn set_desktop_video_volume(id: u32, volume: f32) -> bool {
    unsafe { balvr_desktop_video_volume(id, volume) }
}

/// `None` for a video that is not open.
pub fn desktop_video_status(id: u32) -> Option<DesktopVideoStatus> {
    let mut status = DesktopVideoStatus::default();
    unsafe { balvr_desktop_video_status(id, &mut status) }.then_some(status)
}

/// C++ `DesktopFoveation`: how a session squeezes its picture before encoding.
#[repr(C)]
struct DesktopFoveation {
    /// The whole encoded picture: the views laid out, each one view's encoded size.
    encoded_width: u32,
    encoded_height: u32,
    view_ratio: [f32; 2],
    center_size: [f32; 2],
    edge_ratio: [f32; 2],
    center_shift: [f32; 2],
    views: [u32; 2],
}

/// One desktop stream's encoder, at the picture size and rate in the settings it was built with.
pub struct DesktopEncoder {
    session: *mut DesktopEncodeSession,
    stream: u8,
}

impl DesktopEncoder {
    /// `settings` holds this stream's picture: `m_renderWidth`×`m_renderHeight` at `m_refreshRate`.
    /// With `foveation`, one view's squeeze, the picture's `views` are each squeezed alike and
    /// laid out the same way in the encoded picture.
    pub fn new(
        settings: &bindings::Settings,
        stream: u8,
        foveation: Option<&BalvrFoveatedEncodingParams>,
        views: [u8; 2],
    ) -> Option<Self> {
        if !settings_layout_matches() {
            return None;
        }
        let views = views.map(|count| u32::from(count.max(1)));
        let foveation = foveation.map(|params| DesktopFoveation {
            encoded_width: params.encoded_view_resolution[0] * views[0],
            encoded_height: params.encoded_view_resolution[1] * views[1],
            view_ratio: params.view_ratio,
            center_size: params.center_size,
            edge_ratio: params.edge_ratio,
            center_shift: params.center_shifts[0],
            views,
        });
        // A new encoder starts at its default bitrate until it is given one.
        DESKTOP_RATES.lock().remove(&stream);
        let session = unsafe {
            balvr_desktop_session_create(
                settings,
                stream,
                foveation
                    .as_ref()
                    .map_or(std::ptr::null(), |foveation| foveation),
            )
        };
        (!session.is_null()).then_some(Self { session, stream })
    }

    pub fn request_idr(&self) {
        unsafe { balvr_desktop_session_insert_idr(self.session) };
    }

    /// Moves the full-resolution region of a foveated stream: the aligned center shift per axis.
    /// The next frames are encoded with it, even of a still picture.
    pub fn set_foveation_center(&self, shift: [f32; 2]) {
        unsafe { balvr_desktop_session_set_foveation_center(self.session, shift[0], shift[1]) };
    }
}

impl Drop for DesktopEncoder {
    fn drop(&mut self) {
        DESKTOP_RATES.lock().remove(&self.stream);
        unsafe { balvr_desktop_session_destroy(self.session) };
    }
}

/// Bitrate and rate `stream`'s encoder should run at. Each encoder is handed a change once.
pub fn set_desktop_stream_rate(stream: u8, bitrate_bps: u64, framerate: f32) {
    DESKTOP_RATES
        .lock()
        .entry(stream)
        .or_default()
        .set_target(bitrate_bps, framerate);
}

/// What one desktop encode call did.
pub struct DesktopEncodeOutcome {
    /// Every stream had a picture.
    pub every_stream: bool,
    /// Streams handed to their encoder. One whose sources did not change is skipped.
    pub encoded: u32,
}

/// Captures the sources once, then composes and encodes every encoder's picture. Output reaches
/// the desktop sink before this returns.
pub fn encode_desktop_frame(
    encoders: &[&DesktopEncoder],
    regions: &[DesktopRegion],
    timestamp_ns: u64,
) -> DesktopEncodeOutcome {
    if encoders.is_empty() {
        return DesktopEncodeOutcome {
            every_stream: false,
            encoded: 0,
        };
    }
    let sessions: Vec<*mut DesktopEncodeSession> =
        encoders.iter().map(|encoder| encoder.session).collect();
    let mut encoded = 0;
    let every_stream = unsafe {
        balvr_desktop_encode(
            sessions.as_ptr(),
            sessions.len() as u32,
            regions.as_ptr(),
            regions.len() as u32,
            timestamp_ns,
            &mut encoded,
        )
    };
    DesktopEncodeOutcome {
        every_stream,
        encoded,
    }
}

/// The window whose new frames end `wait_desktop_frame`. 0 watches none.
pub fn watch_desktop_window(hwnd: u64) {
    unsafe { balvr_desktop_watch_window(hwnd) };
}

/// Waits until the watched window delivers a frame, at most `timeout`. True when one arrived.
pub fn wait_desktop_frame(timeout: Duration) -> bool {
    let timeout_us = u32::try_from(timeout.as_micros()).unwrap_or(u32::MAX);
    unsafe { balvr_desktop_wait_frame(timeout_us) }
}

/// One desktop stream's picture: its size in pixels and how many pictures a second it encodes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopPicture {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
}

/// Encoder settings for one desktop stream, from the desktop settings alone. The picture is
/// single: no second eye, no foveation, no SteamVR devices.
pub fn make_desktop_settings(
    desktop: &DesktopSettings,
    app: &AppSettings,
    config: &DesktopServerConfig,
    picture: DesktopPicture,
) -> bindings::Settings {
    let settings = &desktop.picture;
    bindings::Settings {
        m_refreshRate: picture.fps.round().max(1.0) as i32,
        m_renderWidth: picture.width,
        m_renderHeight: picture.height,
        m_recommendedTargetWidth: picture.width as i32,
        m_recommendedTargetHeight: picture.height as i32,
        m_streamGeneration: balvr_server_core::compute_desktop_stream_settings_hash(desktop),
        ..encoder_settings(
            &settings.encoder_config,
            &settings.bitrate,
            &settings.color_correction,
            settings.adapter_index,
            app.connection.minimum_idr_interval_ms,
            PictureFormat {
                codec: config.codec as i32,
                h264_profile: config.h264_profile as i32,
                use_10bit_encoder: config.use_10bit_encoder,
                encoding_gamma: config.encoding_gamma as f64,
                enable_hdr: config.enable_hdr,
                decoder_limits: config.decoder_limits,
            },
        )
    }
}
