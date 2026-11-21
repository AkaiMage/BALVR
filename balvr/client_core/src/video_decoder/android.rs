use super::{DecodedFrame, VideoDecoderConfig, image_queue::ImageQueue};
use balvr_common::{
    RelaxedAtomic, ToAny,
    anyhow::{Context, Result, anyhow, bail},
    error, info,
    parking_lot::{Condvar, Mutex},
    warn,
};
use balvr_session::{CodecType, MediacodecPropType};
use ndk::{
    hardware_buffer::HardwareBufferUsage,
    media::{
        image_reader::{AcquireResult, Image, ImageFormat, ImageReader},
        media_codec::{
            DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec,
            MediaCodecDirection, MediaFormat,
        },
    },
};
use std::{
    ops::Deref,
    os::fd::IntoRawFd,
    ptr,
    sync::{Arc, Weak, mpsc},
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

pub struct VideoDecoderSink {
    inner: Arc<Mutex<Option<SharedMediaCodec>>>,
}

unsafe impl Send for VideoDecoderSink {}

impl VideoDecoderSink {
    // Block until the buffer has been written or timeout is reached. Returns false if timeout.
    pub fn push_frame_nal(&mut self, timestamp: Duration, data: &[u8]) -> Result<bool> {
        let Some(decoder) = &*self.inner.lock() else {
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

struct DecoderImages {
    queue: ImageQueue<QueuedImage>,
    source_alive: bool,
}

// Access the image queue synchronously.
pub struct VideoDecoderSource {
    running: Arc<RelaxedAtomic>,
    dequeue_thread: Option<JoinHandle<()>>,
    image_queue: Arc<Mutex<DecoderImages>>,
    reader_keepalive: ReaderKeepAlive,
    frame_notify: Arc<Condvar>,
    config: VideoDecoderConfig,
    buffering_running_average: f32,
}

unsafe impl Send for VideoDecoderSource {}

fn dequeue_from_locked(
    image_queue: &mut ImageQueue<QueuedImage>,
    config: &VideoDecoderConfig,
    buffering_running_average: &mut f32,
) -> Option<(Duration, DecodedFrame)> {
    if image_queue.has_held_image() && image_queue.pending_len() == 0 {
        return None;
    }

    // Strict zero-buffer mode: immediately drain to the single newest decoded picture
    // instead of waiting for the slow buffering EMA to climb past 0.
    if config.max_buffering_frames <= 0.0 {
        *buffering_running_average = 0.0;
        return image_queue
            .dequeue_latest()
            .map(|queued_image| (queued_image.timestamp, queued_image.frame.clone()));
    }

    // use running average to give more weight to recent samples
    *buffering_running_average = *buffering_running_average * config.buffering_history_weight
        + image_queue.pending_len() as f32 * (1. - config.buffering_history_weight);
    let discard_oldest = *buffering_running_average > config.max_buffering_frames;

    image_queue
        .dequeue(discard_oldest)
        .map(|queued_image| (queued_image.timestamp, queued_image.frame.clone()))
}

impl VideoDecoderSource {
    // The returned DecodedFrame owns an RAII lease keeping the AImage valid until dropped.
    pub fn dequeue_frame(&mut self) -> Option<(Duration, DecodedFrame)> {
        let mut images = self.image_queue.lock();
        dequeue_from_locked(
            &mut images.queue,
            &self.config,
            &mut self.buffering_running_average,
        )
    }

    pub fn peek_latest_timestamp(&self) -> Option<Duration> {
        let images = self.image_queue.lock();
        images.queue.latest_pending().map(|image| image.timestamp)
    }

    /// Blocks until a decoded frame is available or `timeout` elapses, waking immediately via
    /// condvar when MediaCodec delivers an image to the `ImageReader`.
    pub fn wait_frame(&mut self, timeout: Duration) -> Option<(Duration, DecodedFrame)> {
        let deadline = Instant::now() + timeout;
        let mut images = self.image_queue.lock();
        loop {
            if let Some(frame) = dequeue_from_locked(
                &mut images.queue,
                &self.config,
                &mut self.buffering_running_average,
            ) {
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
                return dequeue_from_locked(
                    &mut images.queue,
                    &self.config,
                    &mut self.buffering_running_average,
                );
            }
        }
    }
}

impl Drop for VideoDecoderSource {
    fn drop(&mut self) {
        self.running.set(false);
        self.frame_notify.notify_all();

        // Destruction of decoder, buffered images and ImageReader. A codec
        // dequeue that never returns must not freeze the thread dropping this.
        if let Some(thread) = self.dequeue_thread.take() {
            balvr_common::join_or_detach(thread, Duration::from_secs(2), "media codec dequeue");
        }

        {
            let mut images = self.image_queue.lock();
            images.source_alive = false;
            images.queue.release_all();
        }
        // Any remaining ImageLease clones still in flight on the GPU also hold a clone of
        // `reader_keepalive`; the final Arc drop destroys the ImageReader after every AImage.
        let _ = &self.reader_keepalive;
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

// Attempts to create a MediaCodec, and then configure and start it.
fn decoder_setup(
    codec_type: CodecType,
    is_software: bool,
    format: &MediaFormat,
    image_reader: &ImageReader,
) -> Result<MediaCodec> {
    let decoder = if is_software {
        let sw_codec_name = match codec_type {
            CodecType::H264 => "OMX.google.h264.decoder",
            CodecType::Hevc => "OMX.google.hevc.decoder",
            CodecType::AV1 => bail!("AV1 is not supported for software decoding"),
            CodecType::Pyrowave => bail!("Pyrowave does not use MediaCodec"),
        };
        MediaCodec::from_codec_name(&sw_codec_name)
            .ok_or(anyhow!("no such codec: {}", &sw_codec_name))?
    } else {
        let mime = mime_for_codec(codec_type);
        MediaCodec::from_decoder_type(&mime)
            .ok_or(anyhow!("unable to find decoder for mime type: {}", &mime))?
    };
    decoder
        .configure(
            &format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| format!("failed to configure decoder"))?;

    decoder
        .start()
        .with_context(|| format!("failed to start decoder"))?;

    Ok(decoder)
}

fn build_media_format(
    config: &VideoDecoderConfig,
    csd_0: &[u8],
    inject_low_latency: bool,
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
    decoder_sink: Arc<Mutex<Option<SharedMediaCodec>>>,
    decoder_ready: mpsc::SyncSender<()>,
    image_queue: Arc<Mutex<DecoderImages>>,
    reader_keepalive: ReaderKeepAlive,
    frame_notify: Arc<Condvar>,
    image_reader: &mut ImageReader,
) -> Result<()> {
    let warn_on_overflow = config.max_buffering_frames > 0.0;
    let listener_prio_once = std::sync::Once::new();
    image_reader.set_image_listener(Box::new({
        let image_queue = Arc::downgrade(&image_queue);
        move |image_reader| {
            listener_prio_once.call_once(crate::raise_render_thread_priority);
            let Some(image_queue) = image_queue.upgrade() else {
                return;
            };
            let decoded_timestamp = {
                let mut images = image_queue.lock();
                if !images.source_alive {
                    return;
                }
                let image_queue = &mut images.queue;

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

    let user_set_low_latency = config.options.iter().any(|(key, _)| key == "low-latency");
    let try_low_latency = !config.force_software_decoder
        && !user_set_low_latency
        && balvr_system_info::get_api_level() >= 30;

    let decoder = if config.force_software_decoder {
        let format = build_media_format(&config, &csd_0, false);
        info!("Using AMediaCodec format:{format} ");
        decoder_setup(config.codec, true, &format, image_reader)?
    } else {
        // On Android 11+ (API 30+, e.g. Pico 4 / XR2, Quest 3), request standard KEY_LOW_LATENCY
        // first and fall back to the plain format before software decoding if a vendor rejects it.
        let hw_result = if try_low_latency {
            let low_latency_format = build_media_format(&config, &csd_0, true);
            info!("Using AMediaCodec format:{low_latency_format} ");
            match decoder_setup(config.codec, false, &low_latency_format, image_reader) {
                Ok(d) => Ok(d),
                Err(e) => {
                    warn!("Hardware decoder rejected low-latency=1 ({e:#}); retrying without it");
                    let plain_format = build_media_format(&config, &csd_0, false);
                    info!("Using AMediaCodec format:{plain_format} ");
                    decoder_setup(config.codec, false, &plain_format, image_reader)
                }
            }
        } else {
            let plain_format = build_media_format(&config, &csd_0, false);
            info!("Using AMediaCodec format:{plain_format} ");
            decoder_setup(config.codec, false, &plain_format, image_reader)
        };

        // Hardware decoders sometimes fail at the CSD-0.
        // May as well fall back if this occurs.
        match hw_result {
            Ok(d) => d,
            Err(e) => {
                // would be "warn!" but this is a severe caveat and a pretty major error.
                error!("Attempting software fallback due to error in default decoder: {e:#}");
                let sw_format = build_media_format(&config, &csd_0, false);
                decoder_setup(config.codec, true, &sw_format, image_reader)?
            }
        }
    };

    let decoder = Arc::new(FakeThreadSafe(decoder));

    *decoder_sink.lock() = Some(Arc::clone(&decoder));
    let _ = decoder_ready.send(());
    drop(decoder_ready);

    let mut error_counter = 0;
    while running.value() {
        match decoder.dequeue_output_buffer(Duration::from_millis(1)) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                // The buffer timestamp is actually nanoseconds
                let presentation_time_ns = buffer.info().presentation_time_us();

                if let Err(e) = decoder.release_output_buffer_at_time(buffer, presentation_time_ns)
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
    decoder_sink.lock().take(); // Make sure the shared ref is deleted first
    decoder.stop()?;
    drop(decoder);

    Ok(())
}

// Create a sink/source pair
pub fn video_decoder_split(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (VideoDecoderSink, VideoDecoderSource) {
    let running = Arc::new(RelaxedAtomic::new(true));
    let decoder_sink = Arc::new(Mutex::new(None::<SharedMediaCodec>));
    let (decoder_ready, ready_receiver) = mpsc::sync_channel(1);
    // Keep the target buffering in the middle of the queue, reserving room for a held image,
    // its replacement, the currently presented zero-copy frame, and an in-flight GPU submit.
    // Never exceed ImageReader's MAX_BUFFERING_FRAMES limit.
    let queue_capacity = ((2. * config.max_buffering_frames).ceil() as usize)
        .saturating_add(1)
        .clamp(2, MAX_BUFFERING_FRAMES.saturating_sub(3).max(2));
    let image_queue = Arc::new(Mutex::new(DecoderImages {
        queue: ImageQueue::new(queue_capacity),
        source_alive: true,
    }));
    let reader_keepalive: ReaderKeepAlive = Arc::new(Mutex::new(None));
    let frame_notify = Arc::new(Condvar::new());

    let dequeue_thread = thread::spawn({
        let config = config.clone();
        let running = Arc::clone(&running);
        let decoder_sink = Arc::clone(&decoder_sink);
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
                decoder_sink,
                decoder_ready,
                Arc::clone(&image_queue),
                Arc::clone(&reader_keepalive),
                Arc::clone(&frame_notify),
                &mut image_reader,
            ) {
                frame_result_callback(Err(e));
            }

            {
                let mut images = image_queue.lock();
                images.queue.discard_unconsumed();
                frame_notify.notify_all();
            }
            // Move ImageReader into the shared keepalive so it stays alive until every leased
            // AImage (including in-flight Vulkan submits) has been dropped, then destroys cleanly
            // without holding `image_queue`'s lock.
            *reader_keepalive.lock() = Some(FakeThreadSafe(image_reader));
        }
    });

    // Wait until the worker has published the codec or failed during setup.
    let _ = ready_receiver.recv();

    let sink = VideoDecoderSink {
        inner: decoder_sink,
    };
    let source = VideoDecoderSource {
        running,
        dequeue_thread: Some(dequeue_thread),
        image_queue,
        reader_keepalive,
        frame_notify,
        config,
        buffering_running_average: 0.0,
    };

    (sink, source)
}
