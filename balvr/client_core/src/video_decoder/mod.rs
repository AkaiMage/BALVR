#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "android", test))]
mod image_queue;
#[cfg(target_os = "android")]
mod pyrowave;

use balvr_common::anyhow::Result;
use balvr_session::{CodecType, MediacodecProperty};
use std::time::Duration;
#[cfg(target_os = "android")]
use std::{thread, time::Instant};

#[derive(Clone, Default, PartialEq)]
pub struct VideoDecoderConfig {
    pub codec: CodecType,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub options: Vec<(String, MediacodecProperty)>,
    pub config_buffer: Vec<u8>,
}

/// The decoded frame for one timestamp, taken by `VideoDecoderSource::wait_frame_at`.
pub enum FrameAt {
    Ready(*mut std::ffi::c_void),
    /// A later frame is decoded instead: this one was skipped and never will be.
    Superseded,
    /// Neither this frame nor a later one is decoded yet.
    Pending,
}

#[cfg(target_os = "android")]
enum SinkInner {
    Media(android::VideoDecoderSink),
    Pyrowave(pyrowave::DecoderSink),
}

#[cfg(target_os = "android")]
enum SourceInner {
    Media(android::VideoDecoderSource),
    Pyrowave(pyrowave::DecoderSource),
}

pub struct VideoDecoderSink {
    #[cfg(target_os = "android")]
    inner: SinkInner,
}

impl VideoDecoderSink {
    // returns true if frame has been successfully enqueued
    #[allow(unused_variables)]
    pub fn push_nal(&mut self, timestamp: Duration, nal: &[u8]) -> bool {
        #[cfg(target_os = "android")]
        {
            let result = match &mut self.inner {
                SinkInner::Media(sink) => sink.push_frame_nal(timestamp, nal),
                SinkInner::Pyrowave(sink) => Ok(sink.push_frame(timestamp, nal)),
            };
            balvr_common::show_err(result).unwrap_or(false)
        }
        #[cfg(not(target_os = "android"))]
        false
    }
}

pub struct VideoDecoderSource {
    #[cfg(target_os = "android")]
    inner: SourceInner,
}

impl VideoDecoderSource {
    /// If a frame is available, return the timestamp and the AHardwareBuffer.
    pub fn get_frame(&mut self) -> Option<(Duration, *mut std::ffi::c_void)> {
        #[cfg(target_os = "android")]
        {
            match &mut self.inner {
                SourceInner::Media(source) => source.dequeue_frame(),
                SourceInner::Pyrowave(source) => source.dequeue_frame(),
            }
        }
        #[cfg(not(target_os = "android"))]
        None
    }

    /// Block until a frame is ready or `timeout` elapses.
    ///
    /// PyroWave wakes the caller as soon as the GPU decode finishes. Other
    /// codecs keep the old poll, but a frame that is already waiting is
    /// returned without the extra sleep.
    pub fn wait_frame(&mut self, timeout: Duration) -> Option<(Duration, *mut std::ffi::c_void)> {
        #[cfg(target_os = "android")]
        {
            match &mut self.inner {
                SourceInner::Pyrowave(source) => source.wait_frame(timeout),
                SourceInner::Media(source) => {
                    let deadline = Instant::now() + timeout;
                    loop {
                        if let Some(frame) = source.dequeue_frame() {
                            return Some(frame);
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            return None;
                        }
                        thread::sleep((deadline - now).min(Duration::from_micros(500)));
                    }
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = timeout;
            None
        }
    }

    /// Takes the frame for `timestamp`, waiting up to `timeout` for it. Decoded frames older
    /// than `timestamp` are released. PyroWave keeps later frames for their own timestamps;
    /// MediaCodec frames come out one by one, so a later one is consumed and lost.
    pub fn wait_frame_at(&mut self, timestamp: Duration, timeout: Duration) -> FrameAt {
        #[cfg(target_os = "android")]
        {
            match &mut self.inner {
                SourceInner::Pyrowave(source) => source.wait_frame_at(timestamp, timeout),
                SourceInner::Media(_) => {
                    let deadline = Instant::now() + timeout;
                    loop {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        match self.wait_frame(remaining) {
                            Some((frame_timestamp, buffer)) if frame_timestamp == timestamp => {
                                return FrameAt::Ready(buffer);
                            }
                            Some((frame_timestamp, _)) if frame_timestamp > timestamp => {
                                return FrameAt::Superseded;
                            }
                            Some(_) => {}
                            None => return FrameAt::Pending,
                        }
                    }
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (timestamp, timeout);
            FrameAt::Pending
        }
    }
}

// report_frame_decoded: (target_timestamp: Duration) -> ()
#[allow(unused_variables)]
pub fn create_decoder(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (VideoDecoderSink, VideoDecoderSource) {
    #[cfg(target_os = "android")]
    {
        if config.codec == CodecType::Pyrowave {
            let (sink, source) = pyrowave::create(config, report_frame_decoded);
            return (
                VideoDecoderSink {
                    inner: SinkInner::Pyrowave(sink),
                },
                VideoDecoderSource {
                    inner: SourceInner::Pyrowave(source),
                },
            );
        }

        let (sink, source) = android::video_decoder_split(
            config.clone(),
            config.config_buffer,
            report_frame_decoded,
        )
        .unwrap();

        (
            VideoDecoderSink {
                inner: SinkInner::Media(sink),
            },
            VideoDecoderSource {
                inner: SourceInner::Media(source),
            },
        )
    }
    #[cfg(not(target_os = "android"))]
    (VideoDecoderSink {}, VideoDecoderSource {})
}
