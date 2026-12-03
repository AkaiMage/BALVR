use super::{DecodedFrame, VideoDecoderConfig, image_queue::ImageQueue};
use balvr_common::{
    RelaxedAtomic, ToAny,
    anyhow::{Context, Result, anyhow, bail},
    debug, error, info,
    parking_lot::{Condvar, Mutex},
    warn,
};
use balvr_session::{CodecType, MediacodecPropType};
use ndk::{
    hardware_buffer::HardwareBufferUsage,
    media::{
        image_reader::{AcquireResult, Image, ImageFormat, ImageReader},
        media_codec::{
            AsyncNotifyCallback, DequeuedInputBufferResult, DequeuedOutputBufferInfoResult,
            MediaCodec, MediaCodecDirection, MediaFormat,
        },
    },
};
use std::{
    collections::VecDeque,
    ops::Deref,
    os::fd::IntoRawFd,
    ptr,
    sync::{Arc, Once, Weak, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct FakeThreadSafe<T>(T);
unsafe impl<T> Send for FakeThreadSafe<T> {}
unsafe impl<T> Sync for FakeThreadSafe<T> {}

impl<T> Deref for FakeThreadSafe<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

type SharedMediaCodec = Arc<FakeThreadSafe<MediaCodec>>;

/// Maximum time `push_frame_nal` waits for an async MediaCodec input buffer index before
/// reporting decoder saturation. Eliminates false `TryAgainLater` drops on transient backpressure.
const ASYNC_INPUT_WAIT_TIMEOUT: Duration = Duration::from_millis(2);

enum AsyncInputState {
    Open(VecDeque<usize>),
    Closed,
}

struct AsyncInputQueue {
    state: Mutex<AsyncInputState>,
    notify: Condvar,
}

impl AsyncInputQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(AsyncInputState::Open(VecDeque::with_capacity(16))),
            notify: Condvar::new(),
        }
    }

    fn reset(&self) {
        let mut state = self.state.lock();
        match &mut *state {
            AsyncInputState::Open(available) => available.clear(),
            AsyncInputState::Closed => {
                *state = AsyncInputState::Open(VecDeque::with_capacity(16));
            }
        }
    }

    fn push(&self, index: usize) {
        let mut state = self.state.lock();
        if let AsyncInputState::Open(available) = &mut *state {
            available.push_back(index);
            self.notify.notify_one();
        }
    }

    fn pop_wait(&self, timeout: Duration) -> Option<usize> {
        let mut state = self.state.lock();
        match &mut *state {
            AsyncInputState::Open(available) => {
                if let Some(index) = available.pop_front() {
                    return Some(index);
                }
            }
            AsyncInputState::Closed => return None,
        }
        let deadline = Instant::now() + timeout;
        loop {
            match &mut *state {
                AsyncInputState::Open(available) => {
                    if let Some(index) = available.pop_front() {
                        return Some(index);
                    }
                }
                AsyncInputState::Closed => return None,
            }
            if self.notify.wait_until(&mut state, deadline).timed_out() {
                return match &mut *state {
                    AsyncInputState::Open(available) => available.pop_front(),
                    AsyncInputState::Closed => None,
                };
            }
        }
    }

    fn close(&self) {
        let mut state = self.state.lock();
        *state = AsyncInputState::Closed;
        self.notify.notify_all();
    }
}

enum AsyncOutputState {
    Running(VecDeque<(usize, i64)>),
    Stopped,
    FatalError(String),
}

enum AsyncOutputEvent {
    Output {
        index: usize,
        presentation_time_ns: i64,
    },
    Stopped,
    FatalError(String),
}

/// Bridges `on_output_available` / `on_error` off `NDK MediaCodec_looper` onto `decoder_lifecycle`.
/// Calling `AMediaCodec_releaseOutputBufferAtTime` directly from `NDK MediaCodec_looper` deadlocks
/// Android 10's `AMediaCodec` because `MediaCodec` handles the release message on the same looper.
struct AsyncOutputQueue {
    state: Mutex<AsyncOutputState>,
    notify: Condvar,
}

impl AsyncOutputQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(AsyncOutputState::Running(VecDeque::with_capacity(16))),
            notify: Condvar::new(),
        }
    }

    fn reset(&self) {
        let mut state = self.state.lock();
        match &mut *state {
            AsyncOutputState::Running(ready) => ready.clear(),
            AsyncOutputState::Stopped | AsyncOutputState::FatalError(_) => {
                *state = AsyncOutputState::Running(VecDeque::with_capacity(16));
            }
        }
    }

    fn push(&self, index: usize, presentation_time_ns: i64) {
        let mut state = self.state.lock();
        if let AsyncOutputState::Running(ready) = &mut *state {
            ready.push_back((index, presentation_time_ns));
            self.notify.notify_one();
        }
    }

    fn request_stop(&self) {
        let mut state = self.state.lock();
        if matches!(*state, AsyncOutputState::Running(_)) {
            *state = AsyncOutputState::Stopped;
        }
        self.notify.notify_all();
    }

    fn report_fatal_error(&self, message: String) {
        let mut state = self.state.lock();
        if !matches!(*state, AsyncOutputState::FatalError(_)) {
            *state = AsyncOutputState::FatalError(message);
        }
        self.notify.notify_all();
    }

    fn wait_next(&self, running: &RelaxedAtomic) -> AsyncOutputEvent {
        let mut state = self.state.lock();
        loop {
            match &mut *state {
                AsyncOutputState::FatalError(_) => {
                    let AsyncOutputState::FatalError(err) =
                        std::mem::replace(&mut *state, AsyncOutputState::Stopped)
                    else {
                        unreachable!()
                    };
                    return AsyncOutputEvent::FatalError(err);
                }
                AsyncOutputState::Stopped => return AsyncOutputEvent::Stopped,
                AsyncOutputState::Running(_) if !running.value() => {
                    *state = AsyncOutputState::Stopped;
                    return AsyncOutputEvent::Stopped;
                }
                AsyncOutputState::Running(ready) => {
                    if let Some((index, presentation_time_ns)) = ready.pop_front() {
                        return AsyncOutputEvent::Output {
                            index,
                            presentation_time_ns,
                        };
                    }
                }
            }
            self.notify.wait(&mut state);
        }
    }
}

enum SinkState {
    Starting,
    Sync(SharedMediaCodec),
    Async {
        codec: SharedMediaCodec,
        input: Arc<AsyncInputQueue>,
    },
    Closed,
}

pub struct VideoDecoderSink {
    state: Arc<Mutex<SinkState>>,
}

unsafe impl Send for VideoDecoderSink {}

impl VideoDecoderSink {
    // Block until the buffer has been written or timeout is reached. Returns false if timeout.
    pub fn push_frame_nal(&mut self, timestamp: Duration, data: &[u8]) -> Result<bool> {
        let async_input = match &*self.state.lock() {
            SinkState::Async { input, .. } => Some(Arc::clone(input)),
            SinkState::Sync(_) => None,
            SinkState::Starting | SinkState::Closed => return Ok(false),
        };

        if let Some(async_input) = async_input {
            // Wait for a free input buffer index without holding `self.state` so teardown never
            // blocks on input availability.
            let Some(index) = async_input.pop_wait(ASYNC_INPUT_WAIT_TIMEOUT) else {
                return Ok(false);
            };

            let guard = self.state.lock();
            let SinkState::Async { codec: decoder, .. } = &*guard else {
                // This might happen only during destruction
                return Ok(false);
            };

            let Some(input) = decoder.input_buffer(index) else {
                bail!("AMediaCodec_getInputBuffer returned NULL for index {index}");
            };
            if data.len() > input.len() {
                // Hand the buffer back empty; the caller treats the error as a lost frame.
                let capacity = input.len();
                decoder.queue_input_buffer_by_index(index, 0, 0, timestamp.as_nanos() as _, 0)?;
                bail!(
                    "Video frame of {} bytes exceeds decoder input buffer of {capacity} bytes",
                    data.len()
                );
            }
            unsafe {
                ptr::copy_nonoverlapping(data.as_ptr(), input.as_mut_ptr().cast(), data.len())
            };

            // NB: the function expects the timestamp in micros, but nanos is used to have
            // complete precision, so when converted back to Duration it can compare correctly
            // to other Durations
            decoder.queue_input_buffer_by_index(
                index,
                0,
                data.len(),
                timestamp.as_nanos() as _,
                0,
            )?;

            return Ok(true);
        }

        let guard = self.state.lock();
        let SinkState::Sync(decoder) = &*guard else {
            // This might happen only during destruction
            return Ok(false);
        };

        match decoder.dequeue_input_buffer(Duration::ZERO) {
            Ok(DequeuedInputBufferResult::Buffer(mut buffer)) => {
                let input = buffer.buffer_mut();
                if data.len() > input.len() {
                    // Hand the buffer back empty; the caller treats the error as a lost frame.
                    let capacity = input.len();
                    decoder.queue_input_buffer(buffer, 0, 0, timestamp.as_nanos() as _, 0)?;
                    bail!(
                        "Video frame of {} bytes exceeds decoder input buffer of {capacity} bytes",
                        data.len()
                    );
                }
                unsafe {
                    ptr::copy_nonoverlapping(data.as_ptr(), input.as_mut_ptr().cast(), data.len())
                };

                // NB: the function expects the timestamp in micros, but nanos is used to have
                // complete precision, so when converted back to Duration it can compare correctly
                // to other Durations
                decoder.queue_input_buffer(buffer, 0, data.len(), timestamp.as_nanos() as _, 0)?;

                Ok(true)
            }
            Ok(DequeuedInputBufferResult::TryAgainLater) => Ok(false),
            Err(e) => bail!("{e}"),
        }
    }
}

type ReaderKeepAlive = Arc<Mutex<Option<FakeThreadSafe<ImageReader>>>>;

/// Field drop order matters: `_image` is always dropped strictly before `_reader` so an `AImage`
/// can never outlive its `AImageReader`, even when retained across decoder restart or in-flight
/// Vulkan command buffers.
struct ImageLease {
    _image: Image,
    _reader: ReaderKeepAlive,
}
unsafe impl Send for ImageLease {}
unsafe impl Sync for ImageLease {}

struct QueuedImage {
    timestamp: Duration,
    frame: DecodedFrame,
}

const MAX_BUFFERING_FRAMES: usize = 10;

enum DecoderImages {
    Alive(ImageQueue<QueuedImage>),
    Closed,
}

enum BufferingMode {
    ZeroBuffer,
    Adaptive {
        max_frames: f32,
        history_weight: f32,
        running_average: f32,
    },
}

impl BufferingMode {
    fn from_config(config: &VideoDecoderConfig) -> Self {
        if config.max_buffering_frames <= 0.0 {
            Self::ZeroBuffer
        } else {
            Self::Adaptive {
                max_frames: config.max_buffering_frames,
                history_weight: config.buffering_history_weight,
                running_average: 0.0,
            }
        }
    }

    fn dequeue_from(&mut self, images: &mut DecoderImages) -> Option<(Duration, DecodedFrame)> {
        let DecoderImages::Alive(image_queue) = images else {
            return None;
        };
        if image_queue.has_held_image() && image_queue.pending_len() == 0 {
            return None;
        }

        match self {
            // Strict zero-buffer mode: immediately drain to the single newest decoded picture
            // instead of waiting for the slow buffering EMA to climb past 0.
            Self::ZeroBuffer => image_queue
                .dequeue_latest()
                .map(|queued_image| (queued_image.timestamp, queued_image.frame.clone())),
            Self::Adaptive {
                max_frames,
                history_weight,
                running_average,
            } => {
                // use running average to give more weight to recent samples
                *running_average = *running_average * *history_weight
                    + image_queue.pending_len() as f32 * (1. - *history_weight);
                let discard_oldest = *running_average > *max_frames;

                image_queue
                    .dequeue(discard_oldest)
                    .map(|queued_image| (queued_image.timestamp, queued_image.frame.clone()))
            }
        }
    }
}

// Access the image queue synchronously.
pub struct VideoDecoderSource {
    running: Arc<RelaxedAtomic>,
    async_input: Arc<AsyncInputQueue>,
    async_output: Arc<AsyncOutputQueue>,
    dequeue_thread: Option<JoinHandle<()>>,
    image_queue: Arc<Mutex<DecoderImages>>,
    reader_keepalive: ReaderKeepAlive,
    frame_notify: Arc<Condvar>,
    buffering: BufferingMode,
}

unsafe impl Send for VideoDecoderSource {}

impl VideoDecoderSource {
    // The returned DecodedFrame owns an RAII lease keeping the AImage valid until dropped.
    pub fn dequeue_frame(&mut self) -> Option<(Duration, DecodedFrame)> {
        let mut images = self.image_queue.lock();
        self.buffering.dequeue_from(&mut images)
    }

    pub fn peek_latest_timestamp(&self) -> Option<Duration> {
        let images = self.image_queue.lock();
        match &*images {
            DecoderImages::Alive(queue) => queue.latest_pending().map(|image| image.timestamp),
            DecoderImages::Closed => None,
        }
    }

    /// Blocks until a decoded frame is available or `timeout` elapses, waking immediately via
    /// condvar when MediaCodec delivers an image to the `ImageReader`.
    pub fn wait_frame(&mut self, timeout: Duration) -> Option<(Duration, DecodedFrame)> {
        let deadline = Instant::now() + timeout;
        let mut images = self.image_queue.lock();
        loop {
            if let Some(frame) = self.buffering.dequeue_from(&mut images) {
                return Some(frame);
            }
            if !self.running.value() || Instant::now() >= deadline {
                return None;
            }
            if self
                .frame_notify
                .wait_until(&mut images, deadline)
                .timed_out()
            {
                return self.buffering.dequeue_from(&mut images);
            }
        }
    }
}

impl Drop for VideoDecoderSource {
    fn drop(&mut self) {
        self.running.set(false);
        self.async_input.close();
        self.async_output.request_stop();
        self.frame_notify.notify_all();

        // Destruction of decoder, buffered images and ImageReader. A codec
        // dequeue that never returns must not freeze the thread dropping this.
        if let Some(thread) = self.dequeue_thread.take() {
            balvr_common::join_or_detach(thread, Duration::from_secs(2), "media codec dequeue");
        }

        {
            let mut images = self.image_queue.lock();
            if let DecoderImages::Alive(queue) = &mut *images {
                queue.release_all();
            }
            *images = DecoderImages::Closed;
        }
        // Any remaining ImageLease clones still in flight on the GPU also hold a clone of
        // `reader_keepalive`; the final Arc drop destroys the ImageReader after every AImage.
        let _ = &self.reader_keepalive;
    }
}

enum StartedCodec {
    Sync(SharedMediaCodec),
    Async(SharedMediaCodec),
}

impl StartedCodec {
    fn codec(&self) -> &SharedMediaCodec {
        match self {
            Self::Sync(c) | Self::Async(c) => c,
        }
    }

    fn mode_str(&self) -> &'static str {
        match self {
            Self::Sync(_) => "sync",
            Self::Async(_) => "async",
        }
    }
}

fn mime_for_codec(codec: CodecType) -> &'static str {
    match codec {
        CodecType::H264 => "video/avc",
        CodecType::Hevc => "video/hevc",
        CodecType::AV1 => "video/av01",
        CodecType::Pyrowave => "video/pyrowave",
    }
}

// Attempts to create a MediaCodec, attach async callbacks when supported, and configure/start it.
fn decoder_setup(
    codec_type: CodecType,
    is_software: bool,
    format: &MediaFormat,
    image_reader: &ImageReader,
    try_async: bool,
    async_input: &Arc<AsyncInputQueue>,
    async_output: &Arc<AsyncOutputQueue>,
) -> Result<StartedCodec> {
    let mut decoder = if is_software {
        let sw_codec_name = match codec_type {
            CodecType::H264 => "OMX.google.h264.decoder",
            CodecType::Hevc => "OMX.google.hevc.decoder",
            CodecType::AV1 => bail!("AV1 is not supported for software decoding"),
            CodecType::Pyrowave => bail!("Pyrowave does not use MediaCodec"),
        };
        MediaCodec::from_codec_name(sw_codec_name)
            .ok_or(anyhow!("no such codec: {}", sw_codec_name))?
    } else {
        let mime = mime_for_codec(codec_type);
        MediaCodec::from_decoder_type(mime)
            .ok_or(anyhow!("unable to find decoder for mime type: {}", mime))?
    };

    let mut use_async = false;
    if try_async {
        async_input.reset();
        async_output.reset();
        let cb_prio_once = Arc::new(Once::new());
        let callbacks = AsyncNotifyCallback {
            on_input_available: Some(Box::new({
                let async_input = Arc::clone(async_input);
                let cb_prio_once = Arc::clone(&cb_prio_once);
                move |index| {
                    cb_prio_once.call_once(crate::raise_render_thread_priority);
                    async_input.push(index);
                }
            })),
            on_output_available: Some(Box::new({
                let async_output = Arc::clone(async_output);
                let cb_prio_once = Arc::clone(&cb_prio_once);
                move |index, info| {
                    cb_prio_once.call_once(crate::raise_render_thread_priority);
                    // The buffer timestamp is actually nanoseconds; hand off to `decoder_lifecycle`
                    // so we never call `AMediaCodec_releaseOutputBufferAtTime` on the NDK looper.
                    async_output.push(index, info.presentation_time_us());
                }
            })),
            on_format_changed: Some(Box::new(move |format| {
                info!("Decoder output format changed: {format}");
            })),
            on_error: Some(Box::new({
                let async_input = Arc::clone(async_input);
                let async_output = Arc::clone(async_output);
                move |err, action_code, detail| {
                    let detail = detail.to_string_lossy();
                    let transient = action_code.is_transient();
                    let recoverable = action_code.is_recoverable();
                    error!(
                        "Async MediaCodec error: {err} (transient={transient}, recoverable={recoverable}, detail={detail})"
                    );
                    if !transient && !recoverable {
                        async_input.close();
                        async_output.report_fatal_error(format!("{err}: {detail}"));
                    }
                }
            })),
        };

        match decoder.set_async_notify_callback(Some(callbacks)) {
            Ok(()) => use_async = true,
            Err(e) => {
                warn!("MediaCodec rejected async notify callback ({e}); falling back to sync mode");
            }
        }
    }

    decoder
        .configure(
            format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| "failed to configure decoder")?;

    let decoder = Arc::new(FakeThreadSafe(decoder));

    decoder.start().with_context(|| "failed to start decoder")?;

    Ok(if use_async {
        StartedCodec::Async(decoder)
    } else {
        StartedCodec::Sync(decoder)
    })
}

fn build_media_format(
    config: &VideoDecoderConfig,
    csd_0: &[u8],
    inject_low_latency: bool,
    inject_qti_picture_order: bool,
) -> MediaFormat {
    let mime = mime_for_codec(config.codec);
    let mut format = MediaFormat::new();
    format.set_str("mime", mime);
    // Given https://github.com/alvr-org/ALVR/pull/1933#discussion_r1431902906 - change at own risk.
    // It might be harmless, it might not be, but it's definitely a risk.
    format.set_i32("width", 512);
    format.set_i32("height", 1024);
    format.set_buffer("csd-0", csd_0);
    if inject_low_latency {
        format.set_i32("low-latency", 1);
    }
    if inject_qti_picture_order {
        format.set_i32("vendor.qti-ext-dec-picture-order.enable", 1);
    }

    for (key, prop) in &config.options {
        let maybe_error = match prop.ty {
            MediacodecPropType::Float => prop
                .value
                .parse()
                .map(|value| format.set_f32(key, value))
                .to_any(),
            MediacodecPropType::Int32 => prop
                .value
                .parse()
                .map(|value| format.set_i32(key, value))
                .to_any(),
            MediacodecPropType::Int64 => prop
                .value
                .parse()
                .map(|value| format.set_i64(key, value))
                .to_any(),
            MediacodecPropType::String => Ok(format.set_str(key, &prop.value)),
        };

        if let Err(e) = maybe_error {
            error!("Failed to set property {key} to {}: {e}", prop.value);
        }
    }

    format
}

// The reader listener must not keep either the client context or its own queue alive.
#[expect(clippy::too_many_arguments)]
fn decoder_lifecycle(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: Weak<impl Fn(Result<Duration>) + Send + Sync + 'static>,
    running: Arc<RelaxedAtomic>,
    decoder_sink: Arc<Mutex<SinkState>>,
    async_input: Arc<AsyncInputQueue>,
    async_output: Arc<AsyncOutputQueue>,
    decoder_ready: mpsc::SyncSender<()>,
    image_queue: Arc<Mutex<DecoderImages>>,
    reader_keepalive: ReaderKeepAlive,
    frame_notify: Arc<Condvar>,
    image_reader: &mut ImageReader,
) -> Result<()> {
    let warn_on_overflow = config.max_buffering_frames > 0.0;
    let listener_prio_once = Once::new();
    image_reader.set_image_listener(Box::new({
        let image_queue = Arc::downgrade(&image_queue);
        let reader_keepalive = Arc::downgrade(&reader_keepalive);
        move |image_reader| {
            listener_prio_once.call_once(crate::raise_render_thread_priority);
            let (Some(image_queue), Some(reader_keepalive)) =
                (image_queue.upgrade(), reader_keepalive.upgrade())
            else {
                return;
            };
            let decoded_timestamp = {
                let mut images = image_queue.lock();
                let DecoderImages::Alive(image_queue) = &mut *images else {
                    return;
                };

                if image_queue.prepare_for_acquire() && warn_on_overflow {
                    warn!("Video frame queue overflow!");
                }

                // Acquire asynchronously with Android SYNC_FD so the ImageReader callback thread
                // never blocks CPU waiting for MediaCodec's DMA/decode fence; Vulkan imports the
                // SYNC_FD as a GPU wait semaphore before fragment sampling.
                match unsafe { image_reader.acquire_next_image_async() } {
                    Ok(AcquireResult::Image((image, fence_fd))) => {
                        let timestamp = match image.timestamp() {
                            Ok(timestamp) => Duration::from_nanos(timestamp as u64),
                            Err(e) => {
                                error!("ImageReader timestamp error: {e}");
                                return;
                            }
                        };
                        let buffer = match image.hardware_buffer() {
                            Ok(buffer) => buffer.as_ptr().cast(),
                            Err(e) => {
                                error!("ImageReader hardware buffer error: {e}");
                                return;
                            }
                        };
                        let raw_fd = fence_fd.map(IntoRawFd::into_raw_fd);
                        let frame = DecodedFrame::with_lease(
                            buffer,
                            Arc::new(ImageLease {
                                _image: image,
                                _reader: Arc::clone(&reader_keepalive),
                            }),
                            raw_fd,
                        );

                        image_queue.push(QueuedImage { timestamp, frame });
                        frame_notify.notify_all();
                        Some(timestamp)
                    }
                    Ok(e) => {
                        error!("ImageReader error: {e:?}");

                        image_queue.discard_oldest_unconsumed();
                        None
                    }
                    Err(e) => {
                        error!("ImageReader error: {e}");

                        image_queue.discard_unconsumed();
                        None
                    }
                }
            };
            // Invoke the callback after releasing `image_queue` so any consumer woken by the
            // callback immediately sees the pushed image with zero lock contention.
            if let Some(timestamp) = decoded_timestamp
                && let Some(callback) = frame_result_callback.upgrade()
            {
                callback(Ok(timestamp));
            }
        }
    }))?;

    // Documentation says that this call is necessary to properly dispose acquired buffers.
    image_reader.set_buffer_removed_listener(Box::new(|_, _| ()))?;

    let api_level = balvr_system_info::get_api_level();
    let try_async = api_level >= 28;
    let user_set_low_latency = config.options.iter().any(|(key, _)| key == "low-latency");
    let user_set_qti_order = config
        .options
        .iter()
        .any(|(key, _)| key == "vendor.qti-ext-dec-picture-order.enable");
    let want_low_latency =
        !config.force_software_decoder && !user_set_low_latency && api_level >= 30;
    let want_qti_order = !config.force_software_decoder && !user_set_qti_order;

    let mut used_low_latency = false;
    let mut used_qti_order = false;
    let started = if config.force_software_decoder {
        let format = build_media_format(&config, &csd_0, false, false);
        info!("Using AMediaCodec format:{format} ");
        decoder_setup(
            config.codec,
            true,
            &format,
            image_reader,
            try_async,
            &async_input,
            &async_output,
        )?
    } else {
        // Probe low-latency keys on hardware decoders (KEY_LOW_LATENCY on API 30+ and Qualcomm's
        // decode-order picture output key on API 29+ XR2/Snapdragon), falling back cleanly before
        // resorting to software decoding.
        let mut candidates = Vec::with_capacity(4);
        if want_low_latency && want_qti_order {
            candidates.push((true, true));
            candidates.push((true, false));
            candidates.push((false, true));
        } else if want_low_latency {
            candidates.push((true, false));
        } else if want_qti_order {
            candidates.push((false, true));
        }
        candidates.push((false, false));

        let mut hw_result = Err(anyhow!("no hardware decoder candidates"));
        for &(low_latency, qti_order) in &candidates {
            let format = build_media_format(&config, &csd_0, low_latency, qti_order);
            info!("Using AMediaCodec format:{format} ");
            match decoder_setup(
                config.codec,
                false,
                &format,
                image_reader,
                try_async,
                &async_input,
                &async_output,
            ) {
                Ok(setup) => {
                    used_low_latency = low_latency;
                    used_qti_order = qti_order;
                    hw_result = Ok(setup);
                    break;
                }
                Err(e) => {
                    if low_latency || qti_order {
                        warn!(
                            "Hardware decoder rejected low_latency={low_latency}, qti_picture_order={qti_order} ({e:#}); trying next fallback"
                        );
                    }
                    hw_result = Err(e);
                }
            }
        }

        // Hardware decoders sometimes fail at the CSD-0.
        // May as well fall back if this occurs.
        match hw_result {
            Ok(setup) => setup,
            Err(e) => {
                // would be "warn!" but this is a severe caveat and a pretty major error.
                error!("Attempting software fallback due to error in default decoder: {e:#}");
                let sw_format = build_media_format(&config, &csd_0, false, false);
                decoder_setup(
                    config.codec,
                    true,
                    &sw_format,
                    image_reader,
                    try_async,
                    &async_input,
                    &async_output,
                )?
            }
        }
    };

    let codec_name = started
        .codec()
        .name()
        .unwrap_or_else(|_| "unknown".to_owned());
    info!(
        "MediaCodec started: name={codec_name}, mode={}, low_latency={used_low_latency}, qti_picture_order={used_qti_order}",
        started.mode_str()
    );

    *decoder_sink.lock() = match &started {
        StartedCodec::Async(decoder) => SinkState::Async {
            codec: Arc::clone(decoder),
            input: Arc::clone(&async_input),
        },
        StartedCodec::Sync(decoder) => SinkState::Sync(Arc::clone(decoder)),
    };
    let _ = decoder_ready.send(());
    drop(decoder_ready);

    match started {
        StartedCodec::Async(decoder) => {
            crate::raise_render_thread_priority();
            let mut fatal_error = None;
            loop {
                match async_output.wait_next(&running) {
                    AsyncOutputEvent::Output {
                        index,
                        presentation_time_ns,
                    } => {
                        if let Err(e) = decoder
                            .release_output_buffer_at_time_by_index(index, presentation_time_ns)
                        {
                            if running.value() {
                                error!("Decoder async output release error: {e}");
                            } else {
                                debug!("Decoder async output release during shutdown: {e}");
                            }
                        }
                    }
                    AsyncOutputEvent::Stopped => break,
                    AsyncOutputEvent::FatalError(err) => {
                        fatal_error = Some(err);
                        break;
                    }
                }
            }

            // Stop accepting new frames before stopping the codec so `push_frame_nal` finishes cleanly.
            async_input.close();
            *decoder_sink.lock() = SinkState::Closed;
            let stop_result = decoder.stop();
            drop(decoder);

            if let Some(err) = fatal_error {
                bail!("Async MediaCodec fatal error: {err}");
            }
            stop_result?;
            Ok(())
        }
        StartedCodec::Sync(decoder) => {
            let mut error_counter = 0;
            while running.value() {
                match decoder.dequeue_output_buffer(Duration::from_millis(1)) {
                    Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                        // The buffer timestamp is actually nanoseconds
                        let presentation_time_ns = buffer.info().presentation_time_us();

                        if let Err(e) =
                            decoder.release_output_buffer_at_time(buffer, presentation_time_ns)
                        {
                            error!("Decoder dequeue error: {e}");
                        }
                    }
                    Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => continue,
                    Ok(i) => info!("Decoder dequeue event: {i:?}"),
                    Err(e) => {
                        error!("Decoder dequeue error: {e}");

                        error_counter += 1;
                        if error_counter > 10 {
                            bail!("Too many decoder errors: {e}");
                        }

                        // lessen logcat flood (just in case)
                        thread::sleep(Duration::from_millis(50));

                        continue;
                    }
                }

                error_counter = 0;
            }

            // Destroy all resources
            *decoder_sink.lock() = SinkState::Closed; // Make sure the shared ref is deleted first
            decoder.stop()?;
            drop(decoder);

            Ok(())
        }
    }
}

// Create a sink/source pair
pub fn video_decoder_split(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (VideoDecoderSink, VideoDecoderSource) {
    let running = Arc::new(RelaxedAtomic::new(true));
    let decoder_sink = Arc::new(Mutex::new(SinkState::Starting));
    let async_input = Arc::new(AsyncInputQueue::new());
    let async_output = Arc::new(AsyncOutputQueue::new());
    let (decoder_ready, ready_receiver) = mpsc::sync_channel(1);
    // Keep the target buffering in the middle of the queue, reserving room for a held image,
    // its replacement, the currently presented zero-copy frame, and an in-flight GPU submit.
    // Never exceed ImageReader's MAX_BUFFERING_FRAMES limit.
    let queue_capacity = ((2. * config.max_buffering_frames).ceil() as usize)
        .saturating_add(1)
        .clamp(2, MAX_BUFFERING_FRAMES.saturating_sub(3).max(2));
    let image_queue = Arc::new(Mutex::new(DecoderImages::Alive(ImageQueue::new(
        queue_capacity,
    ))));
    let reader_keepalive: ReaderKeepAlive = Arc::new(Mutex::new(None));
    let frame_notify = Arc::new(Condvar::new());
    let buffering = BufferingMode::from_config(&config);

    let dequeue_thread = thread::spawn({
        let running = Arc::clone(&running);
        let decoder_sink = Arc::clone(&decoder_sink);
        let async_input = Arc::clone(&async_input);
        let async_output = Arc::clone(&async_output);
        let image_queue = Arc::clone(&image_queue);
        let reader_keepalive = Arc::clone(&reader_keepalive);
        let frame_notify = Arc::clone(&frame_notify);
        move || {
            crate::raise_thread_priority();
            let mut image_reader = match ImageReader::new_with_usage(
                1,
                1,
                ImageFormat::PRIVATE,
                HardwareBufferUsage::GPU_SAMPLED_IMAGE,
                MAX_BUFFERING_FRAMES as i32,
            ) {
                Ok(reader) => reader,
                Err(e) => {
                    async_input.close();
                    *decoder_sink.lock() = SinkState::Closed;
                    drop(decoder_ready);
                    frame_notify.notify_all();
                    frame_result_callback(Err(anyhow!("{e}")));
                    return;
                }
            };

            let frame_result_callback = Arc::new(frame_result_callback);

            if let Err(e) = decoder_lifecycle(
                config,
                csd_0,
                Arc::downgrade(&frame_result_callback),
                running,
                Arc::clone(&decoder_sink),
                Arc::clone(&async_input),
                async_output,
                decoder_ready,
                Arc::clone(&image_queue),
                Arc::clone(&reader_keepalive),
                Arc::clone(&frame_notify),
                &mut image_reader,
            ) {
                async_input.close();
                *decoder_sink.lock() = SinkState::Closed;
                frame_result_callback(Err(e));
            }

            {
                let mut images = image_queue.lock();
                if let DecoderImages::Alive(queue) = &mut *images {
                    queue.discard_unconsumed();
                }
                frame_notify.notify_all();
            }
            // Detach the image listener before storing `image_reader` in `reader_keepalive` so
            // no late callback can acquire new images or retain captured handles after teardown.
            let _ = image_reader.set_image_listener(Box::new(|_| {}));
            // Move ImageReader into the shared keepalive so it stays alive until every leased
            // AImage (including in-flight Vulkan submits) has been dropped, then destroys cleanly
            // without holding `image_queue`'s lock.
            *reader_keepalive.lock() = Some(FakeThreadSafe(image_reader));
        }
    });

    // Wait until the worker has published the codec or failed during setup.
    let _ = ready_receiver.recv();

    let sink = VideoDecoderSink {
        state: decoder_sink,
    };
    let source = VideoDecoderSource {
        running,
        async_input,
        async_output,
        dequeue_thread: Some(dequeue_thread),
        image_queue,
        reader_keepalive,
        frame_notify,
        buffering,
    };

    (sink, source)
}
