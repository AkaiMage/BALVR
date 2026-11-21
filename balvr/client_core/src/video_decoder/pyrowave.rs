//! Quest decoder for PyroWave.
//!
//! The server sends one intra frame per BALVR video packet: a 16-byte `PWV1`
//! config, then each frame as repeated `u32le` size + PyroWave packet bytes.
//! Decode stays on one thread. The inverse wavelet and the BT.709 full-range
//! YUV to RGB conversion run on the GPU in one submission. 4:4:4 writes RGBA
//! in the wavelet. 4:2:0 writes full-size brightness and half-size color, then
//! expands that into the `AHardwareBuffer` the GLES staging pass samples.

use super::{DecodedFrame, FrameAt, VideoDecoderConfig};
use balvr_common::{
    anyhow::{Context, Result, bail},
    error, info,
    parking_lot::{Condvar, Mutex},
};
use ndk::hardware_buffer::{
    HardwareBuffer, HardwareBufferDesc, HardwareBufferRef, HardwareBufferUsage,
};
use ndk::hardware_buffer_format::HardwareBufferFormat;
use std::{
    collections::VecDeque,
    ffi::c_void,
    os::fd::{FromRawFd, IntoRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// Decoded frames kept until taken. The foveal inset decodes ahead of the H.264/HEVC
// pair it belongs to, so holding 8 frames (~89 ms at 90 Hz) absorbs HEVC/H.264 decoder
// pipeline latency and brief spikes without evicting the matching inset and dropping pairs.
const READY_HOLD: usize = 8;
// Total AHardwareBuffer pool: 8 queued + 1 decoding + up to 3 pinned (presented / pending /
// in-flight Vulkan submit). Must stay <= kMaxBuffers (12) in pyrowave_gpu.cpp.
const POOL: usize = 12;
const CHROMA_420: i32 = 0;
const CHROMA_444: i32 = 1;

struct GpuDecoder(*mut c_void);

impl Drop for GpuDecoder {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { pyro_gpu_destroy(self.0) };
        }
    }
}

unsafe extern "C" {
    fn pyro_gpu_create(
        width: i32,
        height: i32,
        chroma: i32,
        buffers: *const *mut c_void,
        buffer_count: i32,
        error: *mut u8,
        error_len: usize,
    ) -> *mut c_void;
    fn pyro_gpu_destroy(gpu: *mut c_void);
    fn pyro_gpu_decode(
        gpu: *mut c_void,
        packets: *const *const u8,
        sizes: *const usize,
        packet_count: i32,
        buffer_index: i32,
        out_sync_fd: *mut i32,
        error: *mut u8,
        error_len: usize,
    ) -> i32;
}

struct SharedBuffer {
    buffer: HardwareBufferRef,
}

unsafe impl Send for SharedBuffer {}

struct ReadyFrame {
    timestamp: Duration,
    index: usize,
    acquire_fence_fd: Option<OwnedFd>,
}

struct Frames {
    buffers: Vec<SharedBuffer>,
    ready: VecDeque<ReadyFrame>,
    // Per-slot active lease count. A buffer cannot be decoded into again while pinned > 0.
    pinned: Vec<u32>,
}

struct PyroWaveLease {
    frames: Arc<Mutex<Frames>>,
    index: usize,
}

impl Drop for PyroWaveLease {
    fn drop(&mut self) {
        let mut frames = self.frames.lock();
        if let Some(count) = frames.pinned.get_mut(self.index) {
            *count = count.saturating_sub(1);
        }
    }
}

struct Job {
    timestamp: Duration,
    payload: Vec<u8>,
}

#[derive(Default)]
struct JobQueue {
    pending: VecDeque<Job>,
    /// Recycled payload buffer returned by `decode_loop` so `push_frame` avoids a 150 KB–1.4 MB
    /// heap allocation on `vr_video_receive_loop` every frame.
    recycle: Option<Vec<u8>>,
}

pub struct DecoderSink {
    queue: Arc<Mutex<JobQueue>>,
    notify: Arc<Condvar>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DecoderSink {
    pub fn push_frame(&mut self, timestamp: Duration, payload: &[u8]) -> bool {
        if payload.is_empty() || !self.running.load(Ordering::Relaxed) {
            return false;
        }
        // Keep one allocation across frames: take the recycled buffer (or overwrite an unconsumed
        // pending job's buffer) in a single lock acquisition, copy outside the lock, then publish.
        let mut buffer = {
            let mut queue = self.queue.lock();
            let buf = queue
                .pending
                .pop_front()
                .map(|job| job.payload)
                .or_else(|| queue.recycle.take())
                .unwrap_or_default();
            queue.pending.clear();
            buf
        };
        buffer.clear();
        buffer.extend_from_slice(payload);
        let mut queue = self.queue.lock();
        if let Some(old) = queue.pending.pop_front() {
            queue.recycle = Some(old.payload);
        }
        queue.pending.clear();
        queue.pending.push_back(Job {
            timestamp,
            payload: buffer,
        });
        self.notify.notify_one();
        true
    }
}

impl Drop for DecoderSink {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.notify.notify_one();
        if let Some(thread) = self.thread.take() {
            // The decode thread can be inside a GPU wait that never returns.
            // Detach it instead of freezing whichever thread drops the sink.
            balvr_common::join_or_detach(thread, Duration::from_secs(2), "PyroWave decode");
        }
    }
}

pub struct DecoderSource {
    frames: Arc<Mutex<Frames>>,
    notify: Arc<Condvar>,
}

impl DecoderSource {
    pub fn dequeue_frame(&mut self) -> Option<(Duration, DecodedFrame)> {
        let mut frames = self.frames.lock();
        take_ready(&self.frames, &mut frames)
    }

    pub fn peek_latest_timestamp(&self) -> Option<Duration> {
        let frames = self.frames.lock();
        frames.ready.back().map(|entry| entry.timestamp)
    }

    /// Sleep until the decode thread publishes a frame or `timeout` elapses.
    pub fn wait_frame(&mut self, timeout: Duration) -> Option<(Duration, DecodedFrame)> {
        let deadline = Instant::now() + timeout;
        let mut frames = self.frames.lock();
        loop {
            if let Some(frame) = take_ready(&self.frames, &mut frames) {
                return Some(frame);
            }
            if Instant::now() >= deadline {
                return None;
            }
            self.notify.wait_until(&mut frames, deadline);
        }
    }

    /// Takes the frame for `timestamp`, waiting up to `timeout` for it to be decoded. Older
    /// decoded frames are released; later ones stay for their own timestamps.
    pub fn wait_frame_at(&mut self, timestamp: Duration, timeout: Duration) -> FrameAt {
        let deadline = Instant::now() + timeout;
        let mut frames = self.frames.lock();
        loop {
            let frame = take_ready_at(&self.frames, &mut frames, timestamp);
            if !matches!(frame, FrameAt::Pending) || Instant::now() >= deadline {
                return frame;
            }
            self.notify.wait_until(&mut frames, deadline);
        }
    }
}

/// Ready frames are in decode order, which is arrival order, so frames are oldest first.
fn take_ready_at(
    frames_arc: &Arc<Mutex<Frames>>,
    frames: &mut Frames,
    timestamp: Duration,
) -> FrameAt {
    while frames
        .ready
        .front()
        .is_some_and(|entry| entry.timestamp < timestamp)
    {
        frames.ready.pop_front();
    }
    match frames.ready.front() {
        Some(entry) if entry.timestamp == timestamp => {
            let entry = frames.ready.pop_front().unwrap();
            FrameAt::Ready(pin_frame(
                frames_arc,
                frames,
                entry.index,
                entry.acquire_fence_fd,
            ))
        }
        Some(_) => FrameAt::Superseded,
        None => FrameAt::Pending,
    }
}

fn take_ready(
    frames_arc: &Arc<Mutex<Frames>>,
    frames: &mut Frames,
) -> Option<(Duration, DecodedFrame)> {
    let entry = frames.ready.pop_back()?;
    frames.ready.clear();
    Some((
        entry.timestamp,
        pin_frame(frames_arc, frames, entry.index, entry.acquire_fence_fd),
    ))
}

fn pin_frame(
    frames_arc: &Arc<Mutex<Frames>>,
    frames: &mut Frames,
    index: usize,
    acquire_fence_fd: Option<OwnedFd>,
) -> DecodedFrame {
    frames.pinned[index] += 1;
    let ptr = frames.buffers[index].buffer.as_ptr().cast::<c_void>();
    DecodedFrame::with_lease(
        ptr,
        Arc::new(PyroWaveLease {
            frames: Arc::clone(frames_arc),
            index,
        }),
        acquire_fence_fd.map(IntoRawFd::into_raw_fd),
    )
}

pub fn create(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (DecoderSink, DecoderSource) {
    let queue = Arc::new(Mutex::new(JobQueue::default()));
    let notify = Arc::new(Condvar::new());
    let running = Arc::new(AtomicBool::new(true));
    let frames = Arc::new(Mutex::new(Frames {
        buffers: Vec::new(),
        ready: VecDeque::new(),
        pinned: Vec::new(),
    }));
    let ready_notify = Arc::new(Condvar::new());

    let thread = thread::spawn({
        let queue = Arc::clone(&queue);
        let notify = Arc::clone(&notify);
        let running = Arc::clone(&running);
        let frames = Arc::clone(&frames);
        let ready_notify = Arc::clone(&ready_notify);
        move || {
            decode_loop(
                config,
                report_frame_decoded,
                queue,
                notify,
                running,
                frames,
                ready_notify,
            )
        }
    });

    (
        DecoderSink {
            queue,
            notify,
            running,
            thread: Some(thread),
        },
        DecoderSource {
            frames,
            notify: ready_notify,
        },
    )
}

fn decode_loop(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>),
    queue: Arc<Mutex<JobQueue>>,
    notify: Arc<Condvar>,
    running: Arc<AtomicBool>,
    frames: Arc<Mutex<Frames>>,
    ready_notify: Arc<Condvar>,
) {
    crate::raise_thread_priority();
    let (width, height, chroma) = match parse_config(&config.config_buffer) {
        Ok(size) => size,
        Err(error) => {
            error!("PyroWave config rejected: {error:#}");
            report_frame_decoded(Err(error));
            return;
        }
    };

    let buffers = match allocate_buffers(width, height) {
        Ok(buffers) => buffers,
        Err(error) => {
            error!("PyroWave image allocation failed: {error:#}");
            report_frame_decoded(Err(error));
            return;
        }
    };
    let pointers: Vec<*mut c_void> = buffers
        .iter()
        .map(|buffer| buffer.buffer.as_ptr().cast())
        .collect();
    let mut error_bytes = [0u8; 512];
    let gpu = unsafe {
        pyro_gpu_create(
            width,
            height,
            chroma,
            pointers.as_ptr(),
            pointers.len() as i32,
            error_bytes.as_mut_ptr(),
            error_bytes.len(),
        )
    };
    if gpu.is_null() {
        let error = c_message(&error_bytes);
        error!("PyroWave decoder init failed: {error}");
        report_frame_decoded(Err(balvr_common::anyhow::anyhow!(error)));
        return;
    }
    let gpu = GpuDecoder(gpu);
    {
        let mut locked = frames.lock();
        locked.pinned = vec![0; buffers.len()];
        locked.buffers = buffers;
    }

    let mut decoded_frames = 0u32;
    let mut decode_time = Duration::ZERO;
    let mut scratch_pointers: Vec<*const u8> = Vec::with_capacity(64);
    let mut scratch_sizes: Vec<usize> = Vec::with_capacity(64);

    loop {
        let job = {
            let mut queue = queue.lock();
            while queue.pending.is_empty() && running.load(Ordering::Relaxed) {
                notify.wait(&mut queue);
            }
            if queue.pending.is_empty() {
                break;
            }
            queue.pending.pop_front()
        };
        let Some(job) = job else {
            break;
        };

        let started = Instant::now();
        let result = decode_one(
            &gpu,
            &frames,
            &ready_notify,
            &job,
            &mut scratch_pointers,
            &mut scratch_sizes,
        );
        // Return the payload Vec to the sink so `push_frame` can reuse its backing allocation.
        {
            let mut queue = queue.lock();
            if queue.recycle.is_none() {
                queue.recycle = Some(job.payload);
            }
        }
        match result {
            Ok(()) => {
                decode_time += started.elapsed();
                decoded_frames += 1;
                if decoded_frames % 120 == 0 {
                    info!(
                        "PyroWave GPU decode {:.2} ms average",
                        decode_time.as_secs_f32() * 1000.0 / decoded_frames as f32
                    );
                }
                report_frame_decoded(Ok(job.timestamp));
            }
            Err(error) => error!("PyroWave dropped a frame: {error:#}"),
        }
    }
}

fn parse_config(buffer: &[u8]) -> Result<(i32, i32, i32)> {
    if buffer.len() < 16 {
        bail!("config is {} bytes, expected 16", buffer.len());
    }
    if &buffer[..4] != b"PWV1" {
        bail!("config magic is not PWV1");
    }
    let width = u32::from_le_bytes(buffer[4..8].try_into().unwrap());
    let height = u32::from_le_bytes(buffer[8..12].try_into().unwrap());
    let chroma = u32::from_le_bytes(buffer[12..16].try_into().unwrap());
    if chroma != CHROMA_420 as u32 && chroma != CHROMA_444 as u32 {
        bail!("chroma mode {chroma} is not 4:2:0 or 4:4:4");
    }
    if width == 0 || height == 0 {
        bail!("resolution {width}x{height} is not positive");
    }
    if chroma == CHROMA_420 as u32 && (width % 2 != 0 || height % 2 != 0) {
        bail!("4:2:0 resolution {width}x{height} must be even");
    }
    Ok((width as i32, height as i32, chroma as i32))
}

fn allocate_buffers(width: i32, height: i32) -> Result<Vec<SharedBuffer>> {
    let sampled = HardwareBufferUsage::GPU_SAMPLED_IMAGE
        | HardwareBufferUsage::GPU_COLOR_OUTPUT
        | HardwareBufferUsage::GPU_FRAMEBUFFER;
    let cpu_write = HardwareBufferUsage::CPU_WRITE_OFTEN
        | HardwareBufferUsage::GPU_SAMPLED_IMAGE
        | HardwareBufferUsage::GPU_COLOR_OUTPUT;
    // GPU_DATA_BUFFER is an SSBO usage and requires AHARDWAREBUFFER_FORMAT_BLOB.
    // On RGBA8 the Quest allocator returns status 1, and the ndk wrapper treats
    // that as unreachable and kills the decode thread. Vulkan STORAGE_BIT is
    // requested only when the compute path writes this image, and a missing
    // storage feature falls back to the fragment path.
    let usages = [sampled, cpu_write];
    let mut last_error = None;
    for usage in usages {
        match allocate_pool(width, height, usage) {
            Ok(buffers) => {
                info!(
                    "PyroWave allocated {} hardware buffers, cpu write {}",
                    buffers.len(),
                    usage.contains(HardwareBufferUsage::CPU_WRITE_OFTEN),
                );
                return Ok(buffers);
            }
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => bail!("AHardwareBuffer allocation failed"),
    }
}

fn allocate_pool(width: i32, height: i32, usage: HardwareBufferUsage) -> Result<Vec<SharedBuffer>> {
    let mut buffers = Vec::with_capacity(POOL);
    for _ in 0..POOL {
        let buffer = HardwareBuffer::allocate(HardwareBufferDesc {
            width: width as u32,
            height: height as u32,
            layers: 1,
            format: HardwareBufferFormat::R8G8B8A8_UNORM,
            usage,
            stride: 0,
        })
        .map_err(|error| balvr_common::anyhow::anyhow!(error))?;
        buffers.push(SharedBuffer { buffer });
    }
    Ok(buffers)
}

fn decode_one(
    gpu: &GpuDecoder,
    frames: &Mutex<Frames>,
    ready_notify: &Condvar,
    job: &Job,
    pointers: &mut Vec<*const u8>,
    sizes: &mut Vec<usize>,
) -> Result<()> {
    fill_packets(&job.payload, pointers, sizes)?;
    let index = {
        let frames = frames.lock();
        free_buffer(&frames).context("no free hardware buffer")?
    };

    let mut sync_fd: i32 = -1;
    let mut error_bytes = [0u8; 512];
    let result = unsafe {
        pyro_gpu_decode(
            gpu.0,
            pointers.as_ptr(),
            sizes.as_ptr(),
            pointers.len() as i32,
            index as i32,
            &mut sync_fd,
            error_bytes.as_mut_ptr(),
            error_bytes.len(),
        )
    };
    let acquire_fence_fd = (sync_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(sync_fd) });
    if result != 0 {
        bail!("{}", c_message(&error_bytes));
    }

    let mut frames = frames.lock();
    if frames.pinned[index] > 0 || frames.ready.iter().any(|frame| frame.index == index) {
        bail!("hardware buffer {index} was reused while it was still queued");
    }
    frames.ready.push_back(ReadyFrame {
        timestamp: job.timestamp,
        index,
        acquire_fence_fd,
    });
    while frames.ready.len() > READY_HOLD {
        frames.ready.pop_front();
    }
    ready_notify.notify_one();
    Ok(())
}

fn free_buffer(frames: &Frames) -> Option<usize> {
    (0..frames.buffers.len()).find(|index| {
        frames.pinned[*index] == 0 && frames.ready.iter().all(|frame| frame.index != *index)
    })
}

fn c_message(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn fill_packets(
    payload: &[u8],
    pointers: &mut Vec<*const u8>,
    sizes: &mut Vec<usize>,
) -> Result<()> {
    pointers.clear();
    sizes.clear();
    let mut offset = 0;
    while offset + 4 <= payload.len() {
        let size = u32::from_le_bytes(payload[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if size == 0 || offset + size > payload.len() {
            bail!("packet framing is truncated");
        }
        pointers.push(payload[offset..offset + size].as_ptr());
        sizes.push(size);
        offset += size;
    }
    if offset != payload.len() || pointers.is_empty() {
        bail!("packet framing has trailing bytes");
    }
    Ok(())
}
