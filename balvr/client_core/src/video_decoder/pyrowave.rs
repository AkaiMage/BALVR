//! Standalone Android GPU decoder for PyroWave.
//!
//! The server sends one intra frame per BALVR video packet: a 16-byte `PWV1`
//! config, then each frame as repeated `u32le` size + PyroWave packet bytes.
//! Decode stays on one thread. The inverse wavelet and the BT.709 full-range
//! YUV to RGB conversion run on the GPU in one submission. 4:4:4 writes RGBA
//! directly in the wavelet. 4:2:0 writes full-size brightness and half-size
//! color, then expands that into the RGBA target.
//!
//! When the OpenXR `GraphicsContext` exposes a dedicated 2nd queue on the shared
//! `VkDevice`, PyroWave decodes directly into plain `DEVICE_LOCAL` `VkImage`s in
//! `SHADER_READ_ONLY_OPTIMAL` and hands an intra-device binary `VkSemaphore` straight
//! to the Vulkan stream renderer (zero `AHardwareBuffer`s, zero `SYNC_FD` syscalls,
//! and per-queue idle isolation). If shared-device init is unavailable or fails, it
//! falls back automatically to a standalone Vulkan device + `AHardwareBuffer` + `SYNC_FD`.

use super::{DecodedFrame, FrameAt, VideoDecoderConfig, get_shared_vulkan_for_pyro};
use balvr_common::{
    anyhow::{Context, Result, bail},
    error,
    glam::UVec2,
    info,
    parking_lot::{Condvar, Mutex},
    warn,
};
use balvr_graphics::SharedVulkanForPyro;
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
// Total output pool: 8 queued + 1 decoding + up to 3 pinned (presented / pending /
// in-flight Vulkan submit). Must stay <= kMaxBuffers (12) in pyrowave_gpu.cpp.
const POOL: usize = 12;
const CHROMA_420: i32 = 0;
const CHROMA_444: i32 = 1;

#[repr(C)]
struct PyroSharedVk {
    get_instance_proc_addr: *const c_void,
    instance: u64,
    physical_device: u64,
    device: u64,
    queue: u64,
    queue_family: u32,
    _pad: u32,
    instance_create_info: *const c_void,
    device_create_info: *const c_void,
    leaked_flag: *mut u8,
}

/// Owns the C++ `PyroGpu*` instance. Wrapped in `Arc<GpuDecoder>` and retained by every live
/// `PyroWaveLease` and `ReadyFrame` so on the shared-`VkDevice` path `pyro_gpu_destroy` NEVER
/// destroys PyroWave's `VkImage`/`VkImageView`/`VkSemaphore` handles while a renderer on queue 0
/// is still sampling or waiting on them.
struct GpuDecoder {
    raw: *mut c_void,
    /// Keeps `VulkanCore` (and its `VkInstanceCreateInfo`/`VkDeviceCreateInfo` backing) alive
    /// until AFTER `pyro_gpu_destroy` finishes in `Drop`.
    _shared_vk: Option<SharedVulkanForPyro>,
}

unsafe impl Send for GpuDecoder {}
unsafe impl Sync for GpuDecoder {}

impl Drop for GpuDecoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { pyro_gpu_destroy(self.raw) };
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
    fn pyro_gpu_create_shared(
        width: i32,
        height: i32,
        chroma: i32,
        buffer_count: i32,
        shared: *const PyroSharedVk,
        out_images: *mut u64,
        out_views: *mut u64,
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
        prev_sem_consumed: i32,
        out_sync_fd: *mut i32,
        out_semaphore: *mut u64,
        error: *mut u8,
        error_len: usize,
    ) -> i32;
}

struct SharedBuffer {
    buffer: HardwareBufferRef,
}

unsafe impl Send for SharedBuffer {}

enum OutputPool {
    /// Standalone-device fallback: 12 `AHardwareBuffer`s + `SYNC_FD` handoff.
    Ahb(Vec<SharedBuffer>),
    /// Shared-device fast path: 12 plain `DEVICE_LOCAL` `VkImage`/`VkImageView`s owned by
    /// `GpuDecoder` + intra-device binary `VkSemaphore`s.
    NativeVk {
        images: Vec<u64>,
        views: Vec<u64>,
        /// Per-slot flag tracking whether queue 0 consumed the previous binary semaphore.
        sem_consumed: Vec<Arc<AtomicBool>>,
        size: UVec2,
    },
}

impl OutputPool {
    fn len(&self) -> usize {
        match self {
            Self::Ahb(v) => v.len(),
            Self::NativeVk { images, .. } => images.len(),
        }
    }
}

enum ReadySync {
    None,
    AhbFence(OwnedFd),
    NativeSemaphore { raw: u64, consumed: Arc<AtomicBool> },
}

struct ReadyFrame {
    timestamp: Duration,
    index: usize,
    sync: ReadySync,
    gpu: Arc<GpuDecoder>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Decoding,
    Ready,
    Pinned(u32),
}

struct ActiveFrames {
    pool: OutputPool,
    ready: VecDeque<ReadyFrame>,
    slots: Vec<SlotState>,
}

enum FramesState {
    Uninitialized,
    Active(ActiveFrames),
    /// Decoder exited; retain the `OutputPool` so any live `PyroWaveLease` keeps its backing
    /// `AHardwareBuffer`s valid until dropped, while dropping `ready`/`slots` immediately.
    Closed(Option<OutputPool>),
}

struct PyroWaveLease {
    frames: Arc<Mutex<FramesState>>,
    index: usize,
    _gpu: Arc<GpuDecoder>,
}

impl Drop for PyroWaveLease {
    fn drop(&mut self) {
        let mut frames = self.frames.lock();
        if let FramesState::Active(active) = &mut *frames
            && let Some(slot) = active.slots.get_mut(self.index)
        {
            *slot = match *slot {
                SlotState::Pinned(count) if count > 1 => SlotState::Pinned(count - 1),
                SlotState::Pinned(_) => SlotState::Free,
                other => other,
            };
        }
    }
}

struct Job {
    timestamp: Duration,
    payload: Vec<u8>,
}

enum JobQueueState {
    Open {
        pending: Option<Job>,
        /// Recycled payload buffer returned by `decode_loop` so `push_frame` avoids a
        /// 150 KB–1.4 MB heap allocation on `vr_video_receive_loop` every frame.
        recycle: Option<Vec<u8>>,
    },
    Closed,
}

impl Default for JobQueueState {
    fn default() -> Self {
        Self::Open {
            pending: None,
            recycle: None,
        }
    }
}

pub struct DecoderSink {
    queue: Arc<Mutex<JobQueueState>>,
    notify: Arc<Condvar>,
    thread: Option<JoinHandle<()>>,
}

impl DecoderSink {
    pub fn push_frame(&mut self, timestamp: Duration, payload: &[u8]) -> bool {
        if payload.is_empty() {
            return false;
        }
        // Keep one allocation across frames: take the recycled buffer (or overwrite an unconsumed
        // pending job's buffer) in a single lock acquisition, copy outside the lock, then publish.
        let mut buffer = {
            let mut queue = self.queue.lock();
            match &mut *queue {
                JobQueueState::Open { pending, recycle } => pending
                    .take()
                    .map(|job| job.payload)
                    .or_else(|| recycle.take())
                    .unwrap_or_default(),
                JobQueueState::Closed => return false,
            }
        };
        buffer.clear();
        buffer.extend_from_slice(payload);
        let mut queue = self.queue.lock();
        let JobQueueState::Open { pending, recycle } = &mut *queue else {
            return false;
        };
        if let Some(old) = pending.replace(Job {
            timestamp,
            payload: buffer,
        }) {
            *recycle = Some(old.payload);
        }
        self.notify.notify_one();
        true
    }
}

impl Drop for DecoderSink {
    fn drop(&mut self) {
        {
            let mut queue = self.queue.lock();
            *queue = JobQueueState::Closed;
            self.notify.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            // The decode thread can be inside a GPU wait that never returns.
            // Detach it instead of freezing whichever thread drops the sink.
            balvr_common::join_or_detach(thread, Duration::from_secs(2), "PyroWave decode");
        }
    }
}

pub struct DecoderSource {
    frames: Arc<Mutex<FramesState>>,
    notify: Arc<Condvar>,
}

impl DecoderSource {
    pub fn dequeue_frame(&mut self) -> Option<(Duration, DecodedFrame)> {
        let mut frames = self.frames.lock();
        take_ready(&self.frames, &mut frames)
    }

    pub fn peek_latest_timestamp(&self) -> Option<Duration> {
        let frames = self.frames.lock();
        match &*frames {
            FramesState::Active(active) => active.ready.back().map(|entry| entry.timestamp),
            FramesState::Uninitialized | FramesState::Closed(_) => None,
        }
    }

    pub fn has_frame_at(&self, timestamp: Duration) -> bool {
        let frames = self.frames.lock();
        match &*frames {
            FramesState::Active(active) => active
                .ready
                .iter()
                .any(|entry| entry.timestamp == timestamp),
            FramesState::Uninitialized | FramesState::Closed(_) => false,
        }
    }

    /// Sleep until the decode thread publishes a frame or `timeout` elapses.
    pub fn wait_frame(&mut self, timeout: Duration) -> Option<(Duration, DecodedFrame)> {
        let deadline = Instant::now() + timeout;
        let mut frames = self.frames.lock();
        loop {
            if let Some(frame) = take_ready(&self.frames, &mut frames) {
                return Some(frame);
            }
            if matches!(*frames, FramesState::Closed(_)) || Instant::now() >= deadline {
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
            if !matches!(frame, FrameAt::Pending)
                || matches!(*frames, FramesState::Closed(_))
                || Instant::now() >= deadline
            {
                return frame;
            }
            self.notify.wait_until(&mut frames, deadline);
        }
    }
}

/// Ready frames are in decode order, which is arrival order, so frames are oldest first.
fn take_ready_at(
    frames_arc: &Arc<Mutex<FramesState>>,
    frames: &mut FramesState,
    timestamp: Duration,
) -> FrameAt {
    let FramesState::Active(active) = frames else {
        return FrameAt::Pending;
    };
    while active
        .ready
        .front()
        .is_some_and(|entry| entry.timestamp < timestamp)
    {
        if let Some(dropped) = active.ready.pop_front()
            && active.slots[dropped.index] == SlotState::Ready
        {
            active.slots[dropped.index] = SlotState::Free;
        }
    }
    match active.ready.front() {
        Some(entry) if entry.timestamp == timestamp => {
            let entry = active.ready.pop_front().unwrap();
            FrameAt::Ready(pin_frame(frames_arc, active, entry))
        }
        Some(_) => FrameAt::Superseded,
        None => FrameAt::Pending,
    }
}

fn take_ready(
    frames_arc: &Arc<Mutex<FramesState>>,
    frames: &mut FramesState,
) -> Option<(Duration, DecodedFrame)> {
    let FramesState::Active(active) = frames else {
        return None;
    };
    let entry = active.ready.pop_back()?;
    for dropped in active.ready.drain(..) {
        if active.slots[dropped.index] == SlotState::Ready {
            active.slots[dropped.index] = SlotState::Free;
        }
    }
    let ts = entry.timestamp;
    Some((ts, pin_frame(frames_arc, active, entry)))
}

fn pin_frame(
    frames_arc: &Arc<Mutex<FramesState>>,
    active: &mut ActiveFrames,
    entry: ReadyFrame,
) -> DecodedFrame {
    let index = entry.index;
    active.slots[index] = match active.slots[index] {
        SlotState::Pinned(count) => SlotState::Pinned(count + 1),
        _ => SlotState::Pinned(1),
    };
    let lease = Arc::new(PyroWaveLease {
        frames: Arc::clone(frames_arc),
        index,
        _gpu: entry.gpu,
    });
    match &active.pool {
        OutputPool::Ahb(buffers) => {
            let ptr = buffers[index].buffer.as_ptr().cast::<c_void>();
            let fence_fd = match entry.sync {
                ReadySync::AhbFence(fd) => Some(fd.into_raw_fd()),
                _ => None,
            };
            DecodedFrame::with_lease(ptr, lease, fence_fd)
        }
        OutputPool::NativeVk {
            images,
            views,
            size,
            ..
        } => {
            let (raw_sem, sem_consumed) = match entry.sync {
                ReadySync::NativeSemaphore { raw, consumed } => (raw, consumed),
                _ => (0, Arc::new(AtomicBool::new(true))),
            };
            DecodedFrame::with_native_vulkan(
                images[index],
                views[index],
                *size,
                raw_sem,
                sem_consumed,
                lease,
            )
        }
    }
}

pub fn create(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (DecoderSink, DecoderSource) {
    let queue = Arc::new(Mutex::new(JobQueueState::default()));
    let notify = Arc::new(Condvar::new());
    let frames = Arc::new(Mutex::new(FramesState::Uninitialized));
    let ready_notify = Arc::new(Condvar::new());

    let thread = thread::spawn({
        let queue = Arc::clone(&queue);
        let notify = Arc::clone(&notify);
        let frames = Arc::clone(&frames);
        let ready_notify = Arc::clone(&ready_notify);
        move || {
            decode_loop(
                config,
                report_frame_decoded,
                queue,
                notify,
                frames,
                ready_notify,
            )
        }
    });

    (
        DecoderSink {
            queue,
            notify,
            thread: Some(thread),
        },
        DecoderSource {
            frames,
            notify: ready_notify,
        },
    )
}

fn init_gpu_decoder(width: i32, height: i32, chroma: i32) -> Result<(Arc<GpuDecoder>, OutputPool)> {
    // Prefer sharing the OpenXR VkDevice on its dedicated 2nd queue when available and healthy.
    if let Some(shared) = get_shared_vulkan_for_pyro() {
        if shared.is_leaked() {
            warn!(
                "PyroWave shared Vulkan queue was previously leaked; falling back to standalone device"
            );
        } else {
            let shared_vk = PyroSharedVk {
                get_instance_proc_addr: shared.get_instance_proc_addr(),
                instance: shared.instance_raw(),
                physical_device: shared.physical_device_raw(),
                device: shared.device_raw(),
                queue: shared.pyro_queue_raw(),
                queue_family: shared.queue_family_index(),
                _pad: 0,
                instance_create_info: shared.instance_create_info_ptr(),
                device_create_info: shared.device_create_info_ptr(),
                leaked_flag: shared.leaked_flag_ptr(),
            };
            let mut out_images = vec![0u64; POOL];
            let mut out_views = vec![0u64; POOL];
            let mut error_bytes = [0u8; 512];
            let raw = unsafe {
                pyro_gpu_create_shared(
                    width,
                    height,
                    chroma,
                    POOL as i32,
                    &shared_vk,
                    out_images.as_mut_ptr(),
                    out_views.as_mut_ptr(),
                    error_bytes.as_mut_ptr(),
                    error_bytes.len(),
                )
            };
            if !raw.is_null() {
                info!(
                    "PyroWave sharing OpenXR VkDevice on dedicated queue 1 ({POOL} native VkImages, {width}x{height})"
                );
                let gpu = Arc::new(GpuDecoder {
                    raw,
                    _shared_vk: Some(shared),
                });
                let pool = OutputPool::NativeVk {
                    images: out_images,
                    views: out_views,
                    sem_consumed: (0..POOL).map(|_| Arc::new(AtomicBool::new(true))).collect(),
                    size: UVec2::new(width as u32, height as u32),
                };
                return Ok((gpu, pool));
            }
            warn!(
                "PyroWave shared VkDevice init failed ({}); falling back to standalone Vulkan device",
                c_message(&error_bytes)
            );
        }
    }

    // Standalone Vulkan device + AHardwareBuffer fallback.
    let buffers = allocate_buffers(width, height)?;
    let pointers: Vec<*mut c_void> = buffers
        .iter()
        .map(|buffer| buffer.buffer.as_ptr().cast())
        .collect();
    let mut error_bytes = [0u8; 512];
    let raw = unsafe {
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
    if raw.is_null() {
        bail!("{}", c_message(&error_bytes));
    }
    let gpu = Arc::new(GpuDecoder {
        raw,
        _shared_vk: None,
    });
    Ok((gpu, OutputPool::Ahb(buffers)))
}

struct DecodeExitGuard {
    queue: Arc<Mutex<JobQueueState>>,
    notify: Arc<Condvar>,
    frames: Arc<Mutex<FramesState>>,
    ready_notify: Arc<Condvar>,
}

impl Drop for DecodeExitGuard {
    fn drop(&mut self) {
        {
            let mut queue = self.queue.lock();
            *queue = JobQueueState::Closed;
            self.notify.notify_all();
        }
        {
            let mut frames = self.frames.lock();
            let prev = std::mem::replace(&mut *frames, FramesState::Closed(None));
            *frames = match prev {
                FramesState::Active(active) => FramesState::Closed(Some(active.pool)),
                FramesState::Uninitialized => FramesState::Closed(None),
                FramesState::Closed(pool) => FramesState::Closed(pool),
            };
            self.ready_notify.notify_all();
        }
    }
}

fn decode_loop(
    config: VideoDecoderConfig,
    report_frame_decoded: impl Fn(Result<Duration>),
    queue: Arc<Mutex<JobQueueState>>,
    notify: Arc<Condvar>,
    frames: Arc<Mutex<FramesState>>,
    ready_notify: Arc<Condvar>,
) {
    let _exit_guard = DecodeExitGuard {
        queue: Arc::clone(&queue),
        notify: Arc::clone(&notify),
        frames: Arc::clone(&frames),
        ready_notify: Arc::clone(&ready_notify),
    };
    crate::raise_thread_priority();
    let (width, height, chroma) = match parse_config(&config.config_buffer) {
        Ok(size) => size,
        Err(error) => {
            error!("PyroWave config rejected: {error:#}");
            report_frame_decoded(Err(error));
            return;
        }
    };

    let (gpu, pool) = match init_gpu_decoder(width, height, chroma) {
        Ok(pair) => pair,
        Err(error) => {
            error!("PyroWave decoder init failed: {error:#}");
            report_frame_decoded(Err(error));
            return;
        }
    };
    {
        let pool_len = pool.len();
        *frames.lock() = FramesState::Active(ActiveFrames {
            pool,
            ready: VecDeque::with_capacity(READY_HOLD + 1),
            slots: vec![SlotState::Free; pool_len],
        });
    }

    let mut decoded_frames = 0u32;
    let mut decode_time = Duration::ZERO;
    let mut scratch_pointers: Vec<*const u8> = Vec::with_capacity(64);
    let mut scratch_sizes: Vec<usize> = Vec::with_capacity(64);

    loop {
        let job = {
            let mut queue = queue.lock();
            loop {
                match &mut *queue {
                    JobQueueState::Open { pending, .. } => {
                        if let Some(job) = pending.take() {
                            break Some(job);
                        }
                        notify.wait(&mut queue);
                    }
                    JobQueueState::Closed => break None,
                }
            }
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
            if let JobQueueState::Open { recycle, .. } = &mut *queue
                && recycle.is_none()
            {
                *recycle = Some(job.payload);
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
    gpu: &Arc<GpuDecoder>,
    frames: &Mutex<FramesState>,
    ready_notify: &Condvar,
    job: &Job,
    pointers: &mut Vec<*const u8>,
    sizes: &mut Vec<usize>,
) -> Result<()> {
    fill_packets(&job.payload, pointers, sizes)?;
    let (index, prev_sem_consumed, next_sem_consumed) = {
        let mut locked = frames.lock();
        let FramesState::Active(active) = &mut *locked else {
            bail!("PyroWave frames pool uninitialized");
        };
        let idx = active
            .slots
            .iter()
            .position(|slot| *slot == SlotState::Free)
            .or_else(|| {
                // Evict the oldest unpinned queued frame rather than dropping the newest frame
                // when `DirectStreamBackend` has >3 frames pinned (`FRAME_RING` + `retained_frame`).
                let pos = active
                    .ready
                    .iter()
                    .position(|frame| active.slots[frame.index] == SlotState::Ready)?;
                active.ready.remove(pos).map(|frame| frame.index)
            })
            .context("no free output slot")?;
        active.slots[idx] = SlotState::Decoding;
        // Slot is now exclusively in `Decoding`, so no live consumer holds it; reuse the existing
        // Arc<AtomicBool> in place with zero heap allocation per frame (NativeVk path only).
        let (prev, next) = match &active.pool {
            OutputPool::NativeVk { sem_consumed, .. } => {
                let prev = sem_consumed[idx].swap(false, Ordering::AcqRel);
                (prev, Some(Arc::clone(&sem_consumed[idx])))
            }
            OutputPool::Ahb(_) => (true, None),
        };
        (idx, prev, next)
    };

    let mut sync_fd: i32 = -1;
    let mut ready_semaphore: u64 = 0;
    let mut error_bytes = [0u8; 512];
    let result = unsafe {
        pyro_gpu_decode(
            gpu.raw,
            pointers.as_ptr(),
            sizes.as_ptr(),
            pointers.len() as i32,
            index as i32,
            i32::from(prev_sem_consumed),
            &mut sync_fd,
            &mut ready_semaphore,
            error_bytes.as_mut_ptr(),
            error_bytes.len(),
        )
    };
    let acquire_fence_fd = (sync_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(sync_fd) });
    if result != 0 {
        // Restore the previous consumed state if decode failed before signaling the semaphore,
        // so an unconsumed signaled semaphore from an earlier frame is still recreated next time.
        if let Some(consumed) = next_sem_consumed {
            consumed.store(prev_sem_consumed, Ordering::Release);
        }
        if let FramesState::Active(active) = &mut *frames.lock()
            && active.slots[index] == SlotState::Decoding
        {
            active.slots[index] = SlotState::Free;
        }
        bail!("{}", c_message(&error_bytes));
    }

    let sync = if ready_semaphore != 0
        && let Some(consumed) = next_sem_consumed
    {
        ReadySync::NativeSemaphore {
            raw: ready_semaphore,
            consumed,
        }
    } else if let Some(fd) = acquire_fence_fd {
        ReadySync::AhbFence(fd)
    } else {
        ReadySync::None
    };

    let mut locked = frames.lock();
    let FramesState::Active(active) = &mut *locked else {
        bail!("PyroWave frames pool uninitialized");
    };
    if active.slots[index] != SlotState::Decoding {
        bail!("output slot {index} changed state while decoding");
    }
    active.slots[index] = SlotState::Ready;
    active.ready.push_back(ReadyFrame {
        timestamp: job.timestamp,
        index,
        sync,
        gpu: Arc::clone(gpu),
    });
    while active.ready.len() > READY_HOLD {
        if let Some(dropped) = active.ready.pop_front()
            && active.slots[dropped.index] == SlotState::Ready
        {
            active.slots[dropped.index] = SlotState::Free;
        }
    }
    ready_notify.notify_one();
    Ok(())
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
