use balvr_common::SlidingWindowAverage;
use balvr_packets::ClientStatistics;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
enum EyeTiming {
    Pending,
    Received {
        at: Instant,
        bytes: usize,
    },
    Decoded {
        received_at: Instant,
        decoded_at: Instant,
        bytes: usize,
    },
}

#[derive(Clone, Copy)]
enum FrameStage {
    InputAcquired,
    PacketReceived {
        at: Instant,
    },
    Decoded {
        received_at: Instant,
        decode: Duration,
    },
    Compositing {
        received_at: Instant,
        decode: Duration,
        decoder_queue: Duration,
    },
    Submitted,
}

struct HistoryFrame {
    input_acquired: Instant,
    stage: FrameStage,
    // When each eye's picture finished arriving and decoding, and its encoded size. Only
    // per-eye streams set eye 1.
    eyes: [EyeTiming; 2],
    client_stats: ClientStatistics,
}

/// How much later the right eye's picture got through each stage than the left eye's, in
/// seconds (negative when the right eye was first), and each eye's encoded size.
#[derive(Clone, Copy)]
pub struct EyeSkew {
    pub received: f32,
    pub decoded: f32,
    pub bytes: [usize; 2],
}

pub struct StatisticsManager {
    // SoA split: dense 16-byte timestamps scanned without pulling ~208-byte HistoryFrames into L1.
    timestamps: VecDeque<Duration>,
    history_buffer: VecDeque<HistoryFrame>,
    max_history_size: usize,
    prev_vsync: Instant,
    total_pipeline_latency_average: SlidingWindowAverage<Duration>,
}

impl StatisticsManager {
    pub fn new(max_history_size: usize) -> Self {
        Self {
            max_history_size,
            timestamps: VecDeque::with_capacity(max_history_size + 1),
            history_buffer: VecDeque::with_capacity(max_history_size + 1),
            prev_vsync: Instant::now(),
            total_pipeline_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
        }
    }

    #[inline]
    fn find_index(&self, target_timestamp: Duration) -> Option<usize> {
        self.timestamps
            .iter()
            .position(|&ts| ts == target_timestamp)
    }

    #[inline]
    fn push_frame(&mut self, target_timestamp: Duration, frame: HistoryFrame) {
        self.timestamps.push_front(target_timestamp);
        self.history_buffer.push_front(frame);
        if self.history_buffer.len() > self.max_history_size {
            self.timestamps.pop_back();
            self.history_buffer.pop_back();
        }
    }

    pub fn report_input_acquired(&mut self, target_timestamp: Duration) {
        // O(1) fast path for monotonic tracking timestamps (avoids scanning the entire history
        // buffer on every 270-360 Hz tracking tick).
        let already_present = match self.timestamps.front() {
            None => false,
            Some(&front) if target_timestamp > front => false,
            Some(&front) if target_timestamp == front => true,
            Some(_) => self.find_index(target_timestamp).is_some(),
        };

        if !already_present {
            self.push_frame(
                target_timestamp,
                HistoryFrame {
                    input_acquired: Instant::now(),
                    stage: FrameStage::InputAcquired,
                    eyes: [EyeTiming::Pending; 2],
                    client_stats: ClientStatistics {
                        target_timestamp,
                        ..Default::default()
                    },
                },
            );
        }
    }

    pub fn report_video_packet_received(&mut self, target_timestamp: Duration) {
        let now = Instant::now();
        if let Some(frame) = self.frame_mut(target_timestamp) {
            if matches!(frame.stage, FrameStage::InputAcquired) {
                frame.stage = FrameStage::PacketReceived { at: now };
            }
        } else {
            // Desktop frames carry a server capture timestamp with no client tracking poll.
            // Recording arrival here measures client dwell (decode + queue + render) and lets
            // the server subtract it from round-trip time to get exact network latency.
            self.push_frame(
                target_timestamp,
                HistoryFrame {
                    input_acquired: now,
                    stage: FrameStage::PacketReceived { at: now },
                    eyes: [EyeTiming::Pending; 2],
                    client_stats: ClientStatistics {
                        target_timestamp,
                        ..Default::default()
                    },
                },
            );
        }
    }

    pub fn report_frame_decoded(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self.frame_mut(target_timestamp) {
            let now = Instant::now();
            match frame.stage {
                FrameStage::PacketReceived { at } => {
                    let decode = now.saturating_duration_since(at);
                    frame.client_stats.video_decode = decode;
                    frame.stage = FrameStage::Decoded {
                        received_at: at,
                        decode,
                    };
                }
                FrameStage::Decoded {
                    received_at,
                    decode,
                } => {
                    let next_decode = decode.max(now.saturating_duration_since(received_at));
                    frame.client_stats.video_decode = next_decode;
                    frame.stage = FrameStage::Decoded {
                        received_at,
                        decode: next_decode,
                    };
                }
                FrameStage::InputAcquired
                | FrameStage::Compositing { .. }
                | FrameStage::Submitted => {}
            }
        }
    }

    pub fn report_eye_frame_received(
        &mut self,
        target_timestamp: Duration,
        eye: usize,
        bytes: usize,
    ) {
        if let Some(frame) = self.frame_mut(target_timestamp) {
            let now = Instant::now();
            frame.eyes[eye] = match frame.eyes[eye] {
                EyeTiming::Decoded { decoded_at, .. } => EyeTiming::Decoded {
                    received_at: now,
                    decoded_at,
                    bytes,
                },
                EyeTiming::Pending | EyeTiming::Received { .. } => {
                    EyeTiming::Received { at: now, bytes }
                }
            };
        }
    }

    pub fn report_eye_frame_decoded(&mut self, target_timestamp: Duration, eye: usize) {
        if let Some(frame) = self.frame_mut(target_timestamp) {
            let now = Instant::now();
            if let EyeTiming::Received { at, bytes }
            | EyeTiming::Decoded {
                received_at: at,
                bytes,
                ..
            } = frame.eyes[eye]
            {
                frame.eyes[eye] = EyeTiming::Decoded {
                    received_at: at,
                    decoded_at: now,
                    bytes,
                };
            }
        }
    }

    /// None until both eyes of this frame have arrived and decoded.
    pub fn eye_skew(&self, target_timestamp: Duration) -> Option<EyeSkew> {
        let idx = self.find_index(target_timestamp)?;
        let frame = &self.history_buffer[idx];
        let [
            EyeTiming::Decoded {
                received_at: left_rx,
                decoded_at: left_dec,
                bytes: left_bytes,
            },
            EyeTiming::Decoded {
                received_at: right_rx,
                decoded_at: right_dec,
                bytes: right_bytes,
            },
        ] = frame.eyes
        else {
            return None;
        };
        let skew = |left: Instant, right: Instant| {
            if right >= left {
                (right - left).as_secs_f32()
            } else {
                -(left - right).as_secs_f32()
            }
        };
        Some(EyeSkew {
            received: skew(left_rx, right_rx),
            decoded: skew(left_dec, right_dec),
            bytes: [left_bytes, right_bytes],
        })
    }

    #[inline]
    fn frame_mut(&mut self, target_timestamp: Duration) -> Option<&mut HistoryFrame> {
        let idx = self.find_index(target_timestamp)?;
        self.history_buffer.get_mut(idx)
    }

    pub fn report_compositor_start(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self.frame_mut(target_timestamp)
            && let FrameStage::Decoded {
                received_at,
                decode,
            } = frame.stage
        {
            let decoder_queue = Instant::now().saturating_duration_since(received_at + decode);
            frame.client_stats.video_decoder_queue = decoder_queue;
            frame.stage = FrameStage::Compositing {
                received_at,
                decode,
                decoder_queue,
            };
        }
    }

    // vsync_queue is the latency between this call and the vsync. it cannot be measured by BALVR and
    // should be reported by the VR runtime
    #[cfg(test)]
    pub fn report_submit(&mut self, target_timestamp: Duration, vsync_queue: Duration) -> bool {
        self.report_submit_summary(target_timestamp, vsync_queue)
            .is_some()
    }

    /// Submits frame timing and returns the resulting `ClientStatistics` summary and updated
    /// average pipeline latency in one pass so callers can send statistics after releasing the lock.
    pub fn report_submit_summary(
        &mut self,
        target_timestamp: Duration,
        vsync_queue: Duration,
    ) -> Option<(ClientStatistics, Duration)> {
        let now = Instant::now();

        let idx = self.find_index(target_timestamp)?;
        let frame = &mut self.history_buffer[idx];
        if matches!(frame.stage, FrameStage::Submitted) {
            return None;
        }
        match frame.stage {
            FrameStage::Compositing {
                received_at,
                decode,
                decoder_queue,
            } => {
                frame.client_stats.rendering =
                    now.saturating_duration_since(received_at + decode + decoder_queue);
            }
            FrameStage::Decoded {
                received_at,
                decode,
            } => {
                frame.client_stats.rendering = now.saturating_duration_since(received_at + decode);
            }
            FrameStage::PacketReceived { at } => {
                frame.client_stats.rendering = now.saturating_duration_since(at);
            }
            FrameStage::InputAcquired | FrameStage::Submitted => {}
        }
        frame.stage = FrameStage::Submitted;
        frame.client_stats.vsync_queue = vsync_queue;
        frame.client_stats.total_pipeline_latency =
            now.saturating_duration_since(frame.input_acquired) + vsync_queue;
        let total_latency = frame.client_stats.total_pipeline_latency;

        let vsync = now + vsync_queue;
        frame.client_stats.frame_interval = vsync.saturating_duration_since(self.prev_vsync);
        let summary = frame.client_stats.clone();
        self.prev_vsync = vsync;
        self.total_pipeline_latency_average
            .submit_sample(total_latency);
        let avg = self.total_pipeline_latency_average.get_average();
        Some((summary, avg))
    }

    #[cfg(test)]
    pub fn summary(&self, target_timestamp: Duration) -> Option<ClientStatistics> {
        let idx = self.find_index(target_timestamp)?;
        Some(self.history_buffer[idx].client_stats.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_frame_without_input_acquired_records_decode_and_submits_once() {
        let mut stats = StatisticsManager::new(16);
        let ts = Duration::from_millis(42);

        stats.report_video_packet_received(ts);
        std::thread::sleep(Duration::from_millis(2));
        stats.report_frame_decoded(ts);
        stats.report_compositor_start(ts);
        assert!(stats.report_submit(ts, Duration::from_millis(3)));

        let summary = stats.summary(ts).expect("summary should be recorded");
        assert!(summary.video_decode >= Duration::from_millis(1));
        assert!(summary.total_pipeline_latency >= summary.video_decode + Duration::from_millis(3));
        // Re-submitting the same timestamp returns false so duplicate packets are not sent.
        assert!(!stats.report_submit(ts, Duration::from_millis(3)));
    }

    #[test]
    fn per_eye_decode_tracks_until_both_eyes_finish_without_inflating_decoder_queue() {
        let mut stats = StatisticsManager::new(16);
        let ts = Duration::from_millis(99);

        stats.report_input_acquired(ts);
        // Out-of-order decode before any video packet arrives must be ignored.
        stats.report_frame_decoded(ts);
        assert_eq!(stats.summary(ts).unwrap().video_decode, Duration::ZERO);

        stats.report_video_packet_received(ts);
        std::thread::sleep(Duration::from_millis(4));
        // Eye 0 finishes first.
        stats.report_frame_decoded(ts);
        let eye0_decode = stats.summary(ts).unwrap().video_decode;

        std::thread::sleep(Duration::from_millis(6));
        // Eye 1 arrives and finishes later: video_packet_received stays anchored to Eye 0, while
        // video_decode extends to Eye 1's completion so decoder_queue only counts post-pair idle.
        stats.report_video_packet_received(ts);
        stats.report_frame_decoded(ts);
        stats.report_compositor_start(ts);

        let summary = stats.summary(ts).unwrap();
        assert!(summary.video_decode > eye0_decode + Duration::from_millis(4));
        assert!(summary.video_decoder_queue < Duration::from_millis(4));
    }
}
