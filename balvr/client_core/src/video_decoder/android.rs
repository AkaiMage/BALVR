use super::{VideoDecoderConfig, image_queue::ImageQueue};
use balvr_common::{
    RelaxedAtomic, ToAny,
    anyhow::{Context, Result, anyhow, bail},
    error, info,
    parking_lot::Mutex,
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
    ffi::c_void,
    ops::Deref,
    ptr,
    sync::{Arc, Weak, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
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

struct QueuedImage {
    timestamp: Duration,
    buffer: *mut c_void,
    _image: Image,
}
unsafe impl Send for QueuedImage {}

const MAX_BUFFERING_FRAMES: usize = 10;

struct DecoderImages {
    queue: ImageQueue<QueuedImage>,
    // A stopped decoder may still have an image borrowed by the source. Keep its reader alive
    // until source teardown, and drop queued images before the reader.
    retired_reader: Option<FakeThreadSafe<ImageReader>>,
    source_alive: bool,
}

// Access the image queue synchronously.
pub struct VideoDecoderSource {
    running: Arc<RelaxedAtomic>,
    dequeue_thread: Option<JoinHandle<()>>,
    image_queue: Arc<Mutex<DecoderImages>>,
    config: VideoDecoderConfig,
    buffering_running_average: f32,
}

unsafe impl Send for VideoDecoderSource {}

impl VideoDecoderSource {
    // The returned buffer stays valid until a later call returns a newer one.
    pub fn dequeue_frame(&mut self) -> Option<(Duration, *mut c_void)> {
        let mut images = self.image_queue.lock();
        let image_queue = &mut images.queue;

        if image_queue.has_held_image() && image_queue.pending_len() == 0 {
            return None;
        }

        // use running average to give more weight to recent samples
        self.buffering_running_average = self.buffering_running_average
            * self.config.buffering_history_weight
            + image_queue.pending_len() as f32 * (1. - self.config.buffering_history_weight);
        let discard_oldest =
            self.buffering_running_average > self.config.max_buffering_frames as f32;

        image_queue
            .dequeue(discard_oldest)
            .map(|queued_image| (queued_image.timestamp, queued_image.buffer))
    }
}

impl Drop for VideoDecoderSource {
    fn drop(&mut self) {
        self.running.set(false);

        // Destruction of decoder, buffered images and ImageReader. A codec
        // dequeue that never returns must not freeze the thread dropping this.
        if let Some(thread) = self.dequeue_thread.take() {
            balvr_common::join_or_detach(thread, Duration::from_secs(2), "media codec dequeue");
        }

        let retired_reader = {
            let mut images = self.image_queue.lock();
            images.source_alive = false;
            images.queue.release_all();
            images.retired_reader.take()
        };
        // Reader destruction may wait for a callback, so never hold the callback's queue lock.
        drop(retired_reader);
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

// The reader listener must not keep either the client context or its own queue alive.
fn decoder_lifecycle(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: Weak<impl Fn(Result<Duration>) + Send + Sync + 'static>,
    running: Arc<RelaxedAtomic>,
    decoder_sink: Arc<Mutex<Option<SharedMediaCodec>>>,
    decoder_ready: mpsc::SyncSender<()>,
    image_queue: Arc<Mutex<DecoderImages>>,
    image_reader: &mut ImageReader,
) -> Result<()> {
    image_reader.set_image_listener(Box::new({
        let image_queue = Arc::downgrade(&image_queue);
        move |image_reader| {
            let Some(image_queue) = image_queue.upgrade() else {
                return;
            };
            let mut images = image_queue.lock();
            if !images.source_alive {
                return;
            }
            let image_queue = &mut images.queue;

            if image_queue.prepare_for_acquire() {
                warn!("Video frame queue overflow!");
            }

            match image_reader.acquire_next_image() {
                Ok(AcquireResult::Image(image)) => {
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

                    if let Some(callback) = frame_result_callback.upgrade() {
                        callback(Ok(timestamp));
                    }

                    image_queue.push(QueuedImage {
                        timestamp,
                        buffer,
                        _image: image,
                    });
                }
                Ok(e) => {
                    error!("ImageReader error: {e:?}");

                    image_queue.discard_oldest_unconsumed();
                }
                Err(e) => {
                    error!("ImageReader error: {e}");

                    image_queue.discard_unconsumed();
                }
            }
        }
    }))?;

    // Documentation says that this call is necessary to properly dispose acquired buffers.
    image_reader.set_buffer_removed_listener(Box::new(|_, _| ()))?;

    let mime = mime_for_codec(config.codec);

    let mut format = MediaFormat::new();
    format.set_str("mime", mime);
    // Given https://github.com/alvr-org/ALVR/pull/1933#discussion_r1431902906 - change at own risk.
    // It might be harmless, it might not be, but it's definitely a risk.
    format.set_i32("width", 512);
    format.set_i32("height", 1024);
    format.set_buffer("csd-0", &csd_0);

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

    info!("Using AMediaCodec format:{} ", format);

    let decoder = if config.force_software_decoder {
        decoder_setup(config.codec, true, &format, &image_reader)?
    } else {
        // Hardware decoders sometimes fail at the CSD-0.
        // May as well fall back if this occurs.
        match decoder_setup(config.codec, false, &format, &image_reader) {
            Ok(d) => d,
            Err(e) => {
                // would be "warn!" but this is a severe caveat and a pretty major error.
                error!("Attempting software fallback due to error in default decoder: {e:#}");

                decoder_setup(config.codec, true, &format, &image_reader)?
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
    // Keep the target buffering in the middle of the queue, reserving room for a held image
    // and its replacement even when buffering is disabled. Never exceed ImageReader's limit.
    let queue_capacity = ((2. * config.max_buffering_frames).ceil() as usize)
        .saturating_add(1)
        .clamp(2, MAX_BUFFERING_FRAMES);
    let image_queue = Arc::new(Mutex::new(DecoderImages {
        queue: ImageQueue::new(queue_capacity),
        retired_reader: None,
        source_alive: true,
    }));

    let dequeue_thread = thread::spawn({
        let config = config.clone();
        let running = Arc::clone(&running);
        let decoder_sink = Arc::clone(&decoder_sink);
        let image_queue = Arc::clone(&image_queue);
        move || {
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
                &mut image_reader,
            ) {
                frame_result_callback(Err(e));
            }

            let mut images = image_queue.lock();
            images.queue.discard_unconsumed();
            if images.source_alive {
                images.retired_reader = Some(FakeThreadSafe(image_reader));
            } else {
                // A detached worker can finish after source teardown. Destroy the reader here,
                // while this thread still owns the queue, never on the final callback's thread.
                drop(images);
                drop(image_reader);
            }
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
        config,
        buffering_running_average: 0.0,
    };

    (sink, source)
}
