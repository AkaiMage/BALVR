//! Pure-Rust virtual USB Audio Class 1.0 (UAC1) headset exposed over USB/IP (`127.0.0.1`).
//!
//! Paired with the Microsoft WHLK-signed, 2-Clause BSD `usbip-win2` client driver on Windows,
//! Windows loads its built-in `usbaudio.sys` driver and exposes native:
//! - **Speakers (`BALVR Headset`)**: 48 kHz, 16-bit Stereo (EP 1 OUT, 192 B/ms)
//! - **Microphone (`BALVR Headset`)**: 48 kHz, 16-bit Mono (EP 2 IN, 96 B/ms)
//!
//! No third-party virtual audio cable, no WASAPI loopback double-hop, and no kernel driver signing.

use balvr_common::{
    ConnectionError,
    anyhow::{Context, Result, bail},
    debug, info,
    parking_lot::Mutex,
    warn,
};
use balvr_session::AudioBufferingConfig;
use balvr_sockets::{StreamReceiver, StreamSender};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const DEFAULT_USBIP_PORT: u16 = 3240;
pub const USB_BUS_ID: &str = "1-1";
pub const SAMPLE_RATE: u32 = 48_000;
pub const SPEAKER_CHANNELS: u16 = 2;
pub const MIC_CHANNELS: u16 = 1;
pub const SPEAKER_BYTES_PER_MS: usize =
    (SAMPLE_RATE as usize / 1000) * SPEAKER_CHANNELS as usize * 2; // 192
pub const MIC_BYTES_PER_MS: usize = (SAMPLE_RATE as usize / 1000) * MIC_CHANNELS as usize * 2; // 96

const USBIP_VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;

const USBIP_CMD_SUBMIT: u32 = 0x0000_0001;
const USBIP_CMD_UNLINK: u32 = 0x0000_0002;
const USBIP_RET_SUBMIT: u32 = 0x0000_0003;
const USBIP_RET_UNLINK: u32 = 0x0000_0004;

const USBIP_DIR_OUT: u32 = 0;
const USBIP_DIR_IN: u32 = 1;
const USB_SPEED_FULL: u32 = 2;

const LINUX_EPIPE: i32 = -32;
const LINUX_ECONNRESET: i32 = -104;

const USB_VID: u16 = 0x1209;
const USB_PID: u16 = 0xBA17;
const USB_BCD_DEVICE: u16 = 0x0100;

const EP_SPEAKER_OUT: u8 = 0x01;
const EP_MIC_IN: u8 = 0x82;

const FU_SPEAKER_ID: u8 = 2;
const FU_MIC_ID: u8 = 5;

const UAC_SET_CUR: u8 = 0x01;
const UAC_GET_CUR: u8 = 0x81;
const UAC_GET_MIN: u8 = 0x82;
const UAC_GET_MAX: u8 = 0x83;
const UAC_GET_RES: u8 = 0x84;

const FU_MUTE_CONTROL: u8 = 0x01;
const FU_VOLUME_CONTROL: u8 = 0x02;

const MAX_RING_BYTES: usize = 48_000 * 2 * 2 / 4; // 250 ms safety cap

enum SpeakerOutput {
    Buffered(VecDeque<u8>),
    Callback(Box<dyn FnMut(&[u8]) + Send>),
}

const USB_STATE_DETACHED: u8 = 0;
const USB_STATE_ATTACHED: u8 = 1 << 0;
const USB_STATE_SPEAKER: u8 = 1 << 1;
const USB_STATE_MIC: u8 = 1 << 2;

/// Exclusive RAII lease for an active USB/IP `OP_REQ_IMPORT` attachment.
/// Guarantees at most one client is attached at a time and resets device state + Feature Unit
/// atomics on disconnect or early error.
struct ImportLease {
    audio: Arc<UsbHeadsetAudio>,
}

impl Drop for ImportLease {
    fn drop(&mut self) {
        self.audio
            .device_state
            .store(USB_STATE_DETACHED, Ordering::Release);
        let unity = 1.0f32.to_bits();
        self.audio.speaker_muted.store(false, Ordering::Relaxed);
        self.audio.speaker_gain_l.store(unity, Ordering::Relaxed);
        self.audio.speaker_gain_r.store(unity, Ordering::Relaxed);
        self.audio.mic_muted.store(false, Ordering::Relaxed);
        self.audio.mic_gain.store(unity, Ordering::Relaxed);
    }
}

/// Shared PCM buffers and stats between the USB/IP device and the BALVR audio pipeline.
pub struct UsbHeadsetAudio {
    /// Stereo 48 kHz i16 LE PCM output: either a ring buffer or a direct low-latency callback.
    speaker_output: Mutex<SpeakerOutput>,
    /// Mono 48 kHz i16 LE PCM injected into `Microphone (BALVR Headset)`.
    mic_pcm: Mutex<VecDeque<u8>>,
    /// When enabled, downmixes `Speakers (BALVR Headset)` straight into `Microphone (BALVR Headset)`.
    pub loopback: AtomicBool,
    /// Packed `USB_STATE_*` bitmask; `USB_STATE_SPEAKER`/`USB_STATE_MIC` require `USB_STATE_ATTACHED`.
    device_state: AtomicU8,
    pub speaker_bytes_total: AtomicU64,
    pub mic_bytes_total: AtomicU64,
    /// Live Windows Feature Unit volume/mute controls (linear gain stored as `f32::to_bits`).
    speaker_muted: AtomicBool,
    speaker_gain_l: AtomicU32,
    speaker_gain_r: AtomicU32,
    mic_muted: AtomicBool,
    mic_gain: AtomicU32,
}

impl Default for UsbHeadsetAudio {
    fn default() -> Self {
        let unity = 1.0f32.to_bits();
        Self {
            speaker_output: Mutex::new(SpeakerOutput::Buffered(VecDeque::with_capacity(
                SPEAKER_BYTES_PER_MS * 64,
            ))),
            mic_pcm: Mutex::new(VecDeque::with_capacity(MIC_BYTES_PER_MS * 64)),
            loopback: AtomicBool::new(false),
            device_state: AtomicU8::new(USB_STATE_DETACHED),
            speaker_bytes_total: AtomicU64::new(0),
            mic_bytes_total: AtomicU64::new(0),
            speaker_muted: AtomicBool::new(false),
            speaker_gain_l: AtomicU32::new(unity),
            speaker_gain_r: AtomicU32::new(unity),
            mic_muted: AtomicBool::new(false),
            mic_gain: AtomicU32::new(unity),
        }
    }
}

impl UsbHeadsetAudio {
    pub fn is_attached(&self) -> bool {
        (self.device_state.load(Ordering::Acquire) & USB_STATE_ATTACHED) != 0
    }

    pub fn is_speaker_active(&self) -> bool {
        let s = self.device_state.load(Ordering::Acquire);
        (s & (USB_STATE_ATTACHED | USB_STATE_SPEAKER)) == (USB_STATE_ATTACHED | USB_STATE_SPEAKER)
    }

    pub fn is_mic_active(&self) -> bool {
        let s = self.device_state.load(Ordering::Acquire);
        (s & (USB_STATE_ATTACHED | USB_STATE_MIC)) == (USB_STATE_ATTACHED | USB_STATE_MIC)
    }

    fn try_acquire_import(self: &Arc<Self>) -> Option<ImportLease> {
        self.device_state
            .compare_exchange(
                USB_STATE_DETACHED,
                USB_STATE_ATTACHED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok()
            .map(|_| ImportLease {
                audio: Arc::clone(self),
            })
    }

    fn set_streaming_interfaces(&self, speaker: bool, mic: bool) {
        let mut next_bits = USB_STATE_ATTACHED;
        if speaker {
            next_bits |= USB_STATE_SPEAKER;
        }
        if mic {
            next_bits |= USB_STATE_MIC;
        }
        let _ = self
            .device_state
            .fetch_update(Ordering::Release, Ordering::Acquire, |cur| {
                ((cur & USB_STATE_ATTACHED) != 0).then_some(next_bits)
            });
    }
}

#[inline]
fn uac_vol_q8_to_linear(vol_q8: i16) -> f32 {
    if vol_q8 <= -96 * 256 {
        0.0
    } else if vol_q8 == 0 {
        1.0
    } else {
        10.0f32.powf((vol_q8 as f32 / 256.0) / 20.0)
    }
}

impl UsbHeadsetAudio {
    /// Installs a callback invoked with raw 48 kHz stereo i16 LE PCM whenever Windows writes to
    /// `Speakers (BALVR Headset)`.
    pub fn set_speaker_callback(&self, cb: Option<Box<dyn FnMut(&[u8]) + Send>>) {
        *self.speaker_output.lock() = match cb {
            Some(cb) => SpeakerOutput::Callback(cb),
            None => SpeakerOutput::Buffered(VecDeque::with_capacity(SPEAKER_BYTES_PER_MS * 64)),
        };
    }

    /// Pushes 48 kHz mono i16 LE PCM bytes to be read by Windows from `Microphone (BALVR Headset)`.
    pub fn push_mic_pcm(&self, pcm_le: &[u8]) {
        self.push_mic_pcm_bounded(pcm_le, MAX_RING_BYTES, MAX_RING_BYTES / 2);
    }

    pub fn push_mic_pcm_bounded(&self, pcm_le: &[u8], max_bytes: usize, target_bytes: usize) {
        let mut q = self.mic_pcm.lock();
        q.extend(pcm_le);
        let max_bytes = (max_bytes & !1).max(MIC_BYTES_PER_MS * 4);
        let target_bytes = (target_bytes & !1).min(max_bytes);
        if q.len() > max_bytes {
            let drop_bytes = (q.len() - target_bytes) & !1;
            drop(q.drain(..drop_bytes));
        }
    }

    pub fn mic_buffered_bytes(&self) -> usize {
        self.mic_pcm.lock().len()
    }

    /// Drains up to `out.len()` bytes of 48 kHz stereo i16 LE PCM written by Windows to
    /// `Speakers (BALVR Headset)`, returning the number of bytes copied.
    pub fn pop_speaker_pcm(&self, out: &mut [u8]) -> usize {
        let mut output = self.speaker_output.lock();
        let SpeakerOutput::Buffered(q) = &mut *output else {
            return 0;
        };
        let take = q.len().min(out.len());
        let (a, b) = q.as_slices();
        let n1 = a.len().min(take);
        out[..n1].copy_from_slice(&a[..n1]);
        if n1 < take {
            out[n1..take].copy_from_slice(&b[..take - n1]);
        }
        drop(q.drain(..take));
        take
    }

    fn on_speaker_urb_pcm(&self, pcm_le: &[u8]) {
        if pcm_le.is_empty() {
            return;
        }
        self.speaker_bytes_total
            .fetch_add(pcm_le.len() as u64, Ordering::Relaxed);

        if self.loopback.load(Ordering::Relaxed) {
            // Stereo i16 -> Mono i16 average directly into mic ring buffer.
            let mut mono = Vec::with_capacity(pcm_le.len() / 2);
            for frame in pcm_le.chunks_exact(4) {
                let l = i16::from_le_bytes([frame[0], frame[1]]) as i32;
                let r = i16::from_le_bytes([frame[2], frame[3]]) as i32;
                let m = ((l + r) / 2) as i16;
                mono.extend_from_slice(&m.to_le_bytes());
            }
            self.push_mic_pcm(&mono);
        }

        match &mut *self.speaker_output.lock() {
            SpeakerOutput::Callback(cb) => cb(pcm_le),
            SpeakerOutput::Buffered(q) => {
                if q.len() + pcm_le.len() > MAX_RING_BYTES {
                    let excess = (q.len() + pcm_le.len()) - MAX_RING_BYTES;
                    let drop_bytes = (excess & !3).min(q.len());
                    drop(q.drain(..drop_bytes));
                }
                q.extend(pcm_le);
            }
        }
    }

    fn apply_speaker_gain(&self, pcm_le: &mut [u8]) {
        if self.speaker_muted.load(Ordering::Relaxed) {
            pcm_le.fill(0);
            return;
        }
        let gl = f32::from_bits(self.speaker_gain_l.load(Ordering::Relaxed));
        let gr = f32::from_bits(self.speaker_gain_r.load(Ordering::Relaxed));
        if (gl - 1.0).abs() < 1e-5 && (gr - 1.0).abs() < 1e-5 {
            return;
        }
        for frame in pcm_le.chunks_exact_mut(4) {
            let l = (i16::from_le_bytes([frame[0], frame[1]]) as f32 * gl)
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            let r = (i16::from_le_bytes([frame[2], frame[3]]) as f32 * gr)
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            let lb = l.to_le_bytes();
            let rb = r.to_le_bytes();
            frame[0] = lb[0];
            frame[1] = lb[1];
            frame[2] = rb[0];
            frame[3] = rb[1];
        }
    }

    fn fill_mic_urb_pcm(&self, out: &mut [u8]) {
        if self.mic_muted.load(Ordering::Relaxed) {
            // Still drain ring buffer so audio stays in sync while muted.
            let mut q = self.mic_pcm.lock();
            let drop_n = q.len().min(out.len()) & !1;
            drop(q.drain(..drop_n));
            out.fill(0);
            self.mic_bytes_total
                .fetch_add(out.len() as u64, Ordering::Relaxed);
            return;
        }
        let mut q = self.mic_pcm.lock();
        let take = q.len().min(out.len()) & !1;
        if take > 0 {
            let (a, b) = q.as_slices();
            let n1 = a.len().min(take);
            out[..n1].copy_from_slice(&a[..n1]);
            if n1 < take {
                out[n1..take].copy_from_slice(&b[..take - n1]);
            }
            drop(q.drain(..take));
        }
        drop(q);
        if take < out.len() {
            out[take..].fill(0);
        }
        let g = f32::from_bits(self.mic_gain.load(Ordering::Relaxed));
        if take > 0 && (g - 1.0).abs() >= 1e-5 {
            for sample in out[..take].chunks_exact_mut(2) {
                let s = (i16::from_le_bytes([sample[0], sample[1]]) as f32 * g)
                    .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                let sb = s.to_le_bytes();
                sample[0] = sb[0];
                sample[1] = sb[1];
            }
        }
        self.mic_bytes_total
            .fetch_add(out.len() as u64, Ordering::Relaxed);
    }
}

/// Locates `usbip.exe` from `usbip-win2` if installed on Windows.
pub fn find_usbip_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            let candidate = PathBuf::from(pf).join("USBip").join("usbip.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let fallback = PathBuf::from(r"C:\Program Files\USBip\usbip.exe");
        if fallback.is_file() {
            return Some(fallback);
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let candidate = dir.join("usbip.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn is_usbip_available() -> bool {
    find_usbip_exe().is_some()
}

/// Running USB/IP virtual headset server handle. Stops cleanly (detaching the virtual USB device)
/// on drop.
pub struct UsbHeadsetServer {
    addr: SocketAddr,
    audio: Arc<UsbHeadsetAudio>,
    running: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
    speaker_device_id: Option<String>,
    mic_device_id: Option<String>,
}

impl UsbHeadsetServer {
    pub fn start(bind_addr: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr)
            .with_context(|| format!("Failed to bind USB/IP virtual headset on {bind_addr}"))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let audio = Arc::new(UsbHeadsetAudio::default());
        let running = Arc::new(AtomicBool::new(true));

        let accept_audio = Arc::clone(&audio);
        let accept_running = Arc::clone(&running);
        let accept_thread = thread::Builder::new()
            .name("usbip-headset-accept".into())
            .spawn(move || {
                while accept_running.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, peer)) => {
                            let audio = Arc::clone(&accept_audio);
                            let running = Arc::clone(&accept_running);
                            let _ = thread::Builder::new()
                                .name("usbip-headset-conn".into())
                                .spawn(move || {
                                    if let Err(e) = handle_client(stream, peer, audio, running) {
                                        debug!("USB/IP client {peer} ended: {e}");
                                    }
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(e) => {
                            warn!("USB/IP accept error: {e}");
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })?;

        info!("USB/IP virtual headset listening on {addr} (busid {USB_BUS_ID})");
        Ok(Self {
            addr,
            audio,
            running,
            accept_thread: Some(accept_thread),
            speaker_device_id: None,
            mic_device_id: None,
        })
    }

    /// Starts the USB/IP virtual headset on an ephemeral localhost port, attaches it via
    /// `usbip-win2` (`usbip.exe`), and waits until Windows enumerates `BALVR Headset`.
    pub fn start_and_attach() -> Result<Self> {
        let Some(usbip_exe) = find_usbip_exe() else {
            bail!("usbip-win2 not installed");
        };

        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut server = Self::start("127.0.0.1:0".parse().unwrap())?;
        let port = server.addr.port();

        let mut cmd = Command::new(&usbip_exe);
        cmd.args([
            "-t",
            &port.to_string(),
            "attach",
            "-r",
            "127.0.0.1",
            "-b",
            USB_BUS_ID,
            "--once",
            "--receive-mode",
            "low-latency",
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let output = cmd
            .output()
            .with_context(|| format!("Failed to launch {}", usbip_exe.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            bail!(
                "usbip attach failed (exit {:?}): {} {}",
                output.status.code(),
                stdout.trim(),
                stderr.trim()
            );
        }

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if server.audio.is_attached() {
                #[cfg(windows)]
                {
                    if server.speaker_device_id.is_none() {
                        server.speaker_device_id =
                            crate::windows::find_windows_device_id_by_substring(
                                "BALVR Headset",
                                true,
                            )
                            .ok();
                    }
                    if server.mic_device_id.is_none() {
                        server.mic_device_id = crate::windows::find_windows_device_id_by_substring(
                            "BALVR Headset",
                            false,
                        )
                        .ok();
                    }
                    if server.speaker_device_id.is_some() && server.mic_device_id.is_some() {
                        info!(
                            "BALVR Virtual USB Headset ready (port {port}, speakers + microphone active)"
                        );
                        return Ok(server);
                    }
                }
                #[cfg(not(windows))]
                return Ok(server);
            }
            thread::sleep(Duration::from_millis(25));
        }

        if !server.audio.is_attached() {
            bail!("Timed out waiting for usbip-win2 to attach BALVR Headset");
        }
        warn!(
            "BALVR Virtual USB Headset attached, but Windows audio endpoints took longer than expected (spk={}, mic={})",
            server.speaker_device_id.is_some(),
            server.mic_device_id.is_some(),
        );
        Ok(server)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn audio(&self) -> Arc<UsbHeadsetAudio> {
        Arc::clone(&self.audio)
    }

    pub fn speaker_device_id(&self) -> Option<&str> {
        self.speaker_device_id.as_deref()
    }

    pub fn mic_device_id(&self) -> Option<&str> {
        self.mic_device_id.as_deref()
    }
}

/// Streams 48 kHz stereo i16 LE PCM directly from `Speakers (BALVR Headset)` over `sender` with
/// zero WASAPI loopback and zero steady-state heap allocations.
pub fn stream_usb_speaker_audio(
    is_running: Arc<dyn Fn() -> bool + Send + Sync>,
    mut sender: StreamSender<()>,
    audio: Arc<UsbHeadsetAudio>,
) -> Result<()> {
    const BATCH_BYTES: usize = SPEAKER_BYTES_PER_MS * 10; // 10 ms (1920 bytes)
    const QUEUE_DEPTH: usize = 32;

    let (batches_tx, batches_rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_DEPTH);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_DEPTH + 2);
    for _ in 0..QUEUE_DEPTH {
        let _ = recycle_tx.try_send(Vec::with_capacity(BATCH_BYTES + SPEAKER_BYTES_PER_MS * 4));
    }

    let mut pending = Vec::<u8>::with_capacity(BATCH_BYTES * 2);
    let cb_recycle_tx = recycle_tx.clone();
    audio.set_speaker_callback(Some(Box::new(move |pcm_le: &[u8]| {
        pending.extend_from_slice(pcm_le);
        while pending.len() >= BATCH_BYTES {
            if let Ok(mut buf) = recycle_rx.try_recv() {
                buf.clear();
                buf.extend_from_slice(&pending[..BATCH_BYTES]);
                if let Err(mpsc::TrySendError::Full(b) | mpsc::TrySendError::Disconnected(b)) =
                    batches_tx.try_send(b_or(buf))
                {
                    let _ = cb_recycle_tx.try_send(b);
                }
            }
            pending.drain(..BATCH_BYTES);
        }
    })));

    #[cfg(windows)]
    let _priority = crate::windows::raise_audio_thread_priority();

    while is_running() {
        match batches_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(batch) => {
                if let Err(e) = sender.send_header_with_payload(&(), &batch) {
                    debug!("Failed to send USB headset speaker batch: {e}");
                }
                let _ = recycle_tx.try_send(batch);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    audio.set_speaker_callback(None);
    Ok(())
}

#[inline]
fn b_or(buf: Vec<u8>) -> Vec<u8> {
    buf
}

/// Phase-continuous linear resampler for mono i16 PCM (`in_rate` -> `48_000` Hz).
struct LinearMonoResampler {
    step: f64,
    frac: f64,
    prev: Option<f32>,
}

impl LinearMonoResampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            step: in_rate.max(1) as f64 / out_rate.max(1) as f64,
            frac: 0.0,
            prev: None,
        }
    }

    fn resample_i16_le(&mut self, in_le: &[u8], out_le: &mut Vec<u8>) {
        out_le.clear();
        if (self.step - 1.0).abs() < 1e-6 {
            let aligned = in_le.len() & !1;
            out_le.extend_from_slice(&in_le[..aligned]);
            return;
        }
        let n = in_le.len() / 2;
        if n == 0 {
            return;
        }
        let sample_at =
            |idx: usize| -> f32 { i16::from_le_bytes([in_le[idx * 2], in_le[idx * 2 + 1]]) as f32 };

        let prev = *self.prev.get_or_insert_with(|| sample_at(0));

        // Virtual stream indices: -1 is `prev`, 0..n are `in_le`.
        let mut pos = self.frac;
        let limit = n as f64;
        while pos < limit {
            let idx = pos.floor() as isize;
            let t = (pos - idx as f64) as f32;
            let s0 = if idx < 0 {
                prev
            } else {
                sample_at(idx as usize)
            };
            let s1 = if idx + 1 < n as isize {
                sample_at((idx + 1) as usize)
            } else {
                sample_at(n - 1)
            };
            let val = (s0 + (s1 - s0) * t).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            out_le.extend_from_slice(&val.to_le_bytes());
            pos += self.step;
        }
        self.frac = pos - limit;
        self.prev = Some(sample_at(n - 1));
    }
}

/// Receives headset microphone PCM from `receiver`, resamples `in_sample_rate -> 48 kHz`, and
/// feeds `Microphone (BALVR Headset)` directly with zero WASAPI/rodio hops.
pub fn receive_usb_mic_loop(
    is_running: impl Fn() -> bool,
    receiver: &mut StreamReceiver<()>,
    audio: Arc<UsbHeadsetAudio>,
    in_sample_rate: u32,
    config: AudioBufferingConfig,
) -> Result<()> {
    #[derive(Clone, Copy)]
    enum MicStreamState {
        AwaitingFadeIn,
        Streaming,
    }

    let target_ms = config.average_buffering_ms.max(20) as usize;
    let target_bytes = target_ms * MIC_BYTES_PER_MS;
    let max_bytes = (target_ms * 2 + 20) * MIC_BYTES_PER_MS;

    let mut resampler = LinearMonoResampler::new(in_sample_rate, SAMPLE_RATE);
    let mut resampled = Vec::<u8>::with_capacity(MIC_BYTES_PER_MS * 32);
    let mut stream_state = MicStreamState::AwaitingFadeIn;

    while is_running() {
        let data = match receiver.recv(Duration::from_millis(500)) {
            Ok(data) => data,
            Err(ConnectionError::TryAgain(_)) => continue,
            Err(ConnectionError::Other(_)) => return Ok(()),
        };
        let (_, packet) = data.get()?;

        if data.had_packet_loss() || audio.mic_buffered_bytes() < MIC_BYTES_PER_MS * 2 {
            stream_state = MicStreamState::AwaitingFadeIn;
        }

        resampler.resample_i16_le(packet, &mut resampled);
        if matches!(stream_state, MicStreamState::AwaitingFadeIn) && !resampled.is_empty() {
            // 5 ms linear fade-in (240 samples @ 48 kHz) to prevent clicks on start/recovery.
            let fade_samples = (SAMPLE_RATE as usize / 200).min(resampled.len() / 2);
            for i in 0..fade_samples {
                let s = i16::from_le_bytes([resampled[i * 2], resampled[i * 2 + 1]]) as f32;
                let scaled = (s * (i as f32 / fade_samples as f32)) as i16;
                let bytes = scaled.to_le_bytes();
                resampled[i * 2] = bytes[0];
                resampled[i * 2 + 1] = bytes[1];
            }
            stream_state = MicStreamState::Streaming;
        }

        audio.push_mic_pcm_bounded(&resampled, max_bytes, target_bytes);
    }

    Ok(())
}

impl Drop for UsbHeadsetServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IsoPacketDesc {
    offset: u32,
    length: u32,
    actual_length: u32,
    status: i32,
}

impl IsoPacketDesc {
    fn read_from(buf: &[u8]) -> Self {
        Self {
            offset: u32::from_be_bytes(buf[0..4].try_into().unwrap()),
            length: u32::from_be_bytes(buf[4..8].try_into().unwrap()),
            actual_length: u32::from_be_bytes(buf[8..12].try_into().unwrap()),
            status: i32::from_be_bytes(buf[12..16].try_into().unwrap()),
        }
    }

    fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(&self.length.to_be_bytes());
        out.extend_from_slice(&self.actual_length.to_be_bytes());
        out.extend_from_slice(&self.status.to_be_bytes());
    }
}

#[derive(Clone, Copy, Default)]
enum UsbConfigState {
    #[default]
    Unconfigured,
    Configured {
        speaker_streaming: bool,
        mic_streaming: bool,
    },
}

struct ControlState {
    config: UsbConfigState,
    speaker_mute: bool,
    speaker_vol: [i16; 2], // 1/256 dB, 0 = 0 dB
    mic_mute: bool,
    mic_vol: i16,
}

impl Default for ControlState {
    fn default() -> Self {
        Self {
            config: UsbConfigState::Unconfigured,
            speaker_mute: false,
            speaker_vol: [0, 0],
            mic_mute: false,
            mic_vol: 0,
        }
    }
}

struct PendingIsoUrb {
    seqnum: u32,
    direction: u32,
    start_frame: i32,
    out_payload: Vec<u8>,
    iso_descs: Vec<IsoPacketDesc>,
}

/// Builds the 18-byte USB 1.1 Device Descriptor for `BALVR Headset`.
pub fn device_descriptor() -> [u8; 18] {
    [
        18,                            // bLength
        0x01,                          // bDescriptorType = DEVICE
        0x10,                          // bcdUSB lo (1.10)
        0x01,                          // bcdUSB hi
        0x00,                          // bDeviceClass (defined per interface)
        0x00,                          // bDeviceSubClass
        0x00,                          // bDeviceProtocol
        64,                            // bMaxPacketSize0
        (USB_VID & 0xFF) as u8,        // idVendor lo
        (USB_VID >> 8) as u8,          // idVendor hi
        (USB_PID & 0xFF) as u8,        // idProduct lo
        (USB_PID >> 8) as u8,          // idProduct hi
        (USB_BCD_DEVICE & 0xFF) as u8, // bcdDevice lo
        (USB_BCD_DEVICE >> 8) as u8,   // bcdDevice hi
        1,                             // iManufacturer
        2,                             // iProduct
        3,                             // iSerialNumber
        1,                             // bNumConfigurations
    ]
}

/// Builds the complete UAC1 Configuration Descriptor (AC + Speaker AS + Mic AS).
pub fn config_descriptor() -> Vec<u8> {
    // Class-specific Audio Control descriptors
    let mut ac_body = Vec::with_capacity(64);
    // Input Terminal 1: USB Streaming -> Speaker (Stereo L+R)
    ac_body.extend_from_slice(&[
        12, 0x24, 0x02, // bLength, CS_INTERFACE, INPUT_TERMINAL
        1,    // bTerminalID
        0x01, 0x01, // wTerminalType = USB Streaming (0x0101)
        0,    // bAssocTerminal
        2,    // bNrChannels = 2
        0x03, 0x00, // wChannelConfig = Left Front | Right Front
        0,    // iChannelNames
        0,    // iTerminal
    ]);
    // Feature Unit 2: Speaker Mute (Master) + Volume (L, R)
    ac_body.extend_from_slice(&[
        10,
        0x24,
        0x06,          // bLength, CS_INTERFACE, FEATURE_UNIT
        FU_SPEAKER_ID, // bUnitID
        1,             // bSourceID (IT 1)
        1,             // bControlSize = 1 byte per channel
        0x01,          // bmaControls[0] (Master): Mute
        0x02,          // bmaControls[1] (L): Volume
        0x02,          // bmaControls[2] (R): Volume
        0,             // iFeature
    ]);
    // Output Terminal 3: Headset / Headphones
    ac_body.extend_from_slice(&[
        9,
        0x24,
        0x03, // bLength, CS_INTERFACE, OUTPUT_TERMINAL
        3,    // bTerminalID
        0x02,
        0x03,          // wTerminalType = Headphones (0x0302)
        0,             // bAssocTerminal
        FU_SPEAKER_ID, // bSourceID
        0,             // iTerminal
    ]);
    // Input Terminal 4: Microphone (Mono)
    ac_body.extend_from_slice(&[
        12, 0x24, 0x02, // bLength, CS_INTERFACE, INPUT_TERMINAL
        4,    // bTerminalID
        0x01, 0x02, // wTerminalType = Microphone (0x0201)
        0,    // bAssocTerminal
        1,    // bNrChannels = 1
        0x00, 0x00, // wChannelConfig = Mono
        0,    // iChannelNames
        0,    // iTerminal
    ]);
    // Feature Unit 5: Microphone Mute + Volume (Master)
    ac_body.extend_from_slice(&[
        9, 0x24, 0x06,      // bLength, CS_INTERFACE, FEATURE_UNIT
        FU_MIC_ID, // bUnitID
        4,         // bSourceID (IT 4)
        1,         // bControlSize = 1
        0x03,      // bmaControls[0] (Master): Mute | Volume
        0x00,      // bmaControls[1] (Ch 1): none
        0,         // iFeature
    ]);
    // Output Terminal 6: USB Streaming (Mic -> Host)
    ac_body.extend_from_slice(&[
        9, 0x24, 0x03, // bLength, CS_INTERFACE, OUTPUT_TERMINAL
        6,    // bTerminalID
        0x01, 0x01,      // wTerminalType = USB Streaming (0x0101)
        0,         // bAssocTerminal
        FU_MIC_ID, // bSourceID
        0,         // iTerminal
    ]);

    let ac_header_len = 10u16;
    let ac_total_len = ac_header_len + ac_body.len() as u16;

    let mut cfg = Vec::with_capacity(200);
    // Configuration Descriptor (9 bytes; wTotalLength patched at end)
    cfg.extend_from_slice(&[
        9, 0x02, // bLength, CONFIGURATION
        0, 0,    // wTotalLength placeholder
        3,    // bNumInterfaces (AC + Speaker AS + Mic AS)
        1,    // bConfigurationValue
        0,    // iConfiguration
        0x80, // bmAttributes = Bus Powered
        50,   // bMaxPower = 100 mA
    ]);

    // Interface 0: Audio Control
    cfg.extend_from_slice(&[
        9, 0x04, // bLength, INTERFACE
        0,    // bInterfaceNumber = 0
        0,    // bAlternateSetting = 0
        0,    // bNumEndpoints = 0
        0x01, // bInterfaceClass = Audio
        0x01, // bInterfaceSubClass = Audio Control
        0x00, // bInterfaceProtocol
        2,    // iInterface ("BALVR Headset")
    ]);
    // CS AC Interface Header (10 bytes)
    cfg.extend_from_slice(&[
        ac_header_len as u8,
        0x24,
        0x01, // CS_INTERFACE, HEADER
        0x00,
        0x01, // bcdADC = 1.00
        (ac_total_len & 0xFF) as u8,
        (ac_total_len >> 8) as u8,
        2, // bInCollection = 2 AS interfaces
        1, // baInterfaceNr[0] = Interface 1 (Speaker)
        2, // baInterfaceNr[1] = Interface 2 (Mic)
    ]);
    cfg.extend_from_slice(&ac_body);

    // Interface 1, Alt 0: Speaker AS (Zero Bandwidth)
    cfg.extend_from_slice(&[9, 0x04, 1, 0, 0, 0x01, 0x02, 0x00, 0]);
    // Interface 1, Alt 1: Speaker AS (Active, 48 kHz 16-bit Stereo)
    cfg.extend_from_slice(&[9, 0x04, 1, 1, 1, 0x01, 0x02, 0x00, 0]);
    // CS AS General
    cfg.extend_from_slice(&[
        7, 0x24, 0x01, // bLength, CS_INTERFACE, AS_GENERAL
        1,    // bTerminalLink = IT 1
        1,    // bDelay = 1 frame
        0x01, 0x00, // wFormatTag = PCM (0x0001)
    ]);
    // CS AS Format Type I (48000 Hz, 2ch, 16-bit)
    cfg.extend_from_slice(&[
        11,
        0x24,
        0x02, // bLength, CS_INTERFACE, FORMAT_TYPE
        0x01, // FORMAT_TYPE_I
        SPEAKER_CHANNELS as u8,
        2,  // bSubframeSize = 2 bytes
        16, // bBitResolution = 16 bits
        1,  // bSamFreqType = 1 discrete frequency
        (SAMPLE_RATE & 0xFF) as u8,
        ((SAMPLE_RATE >> 8) & 0xFF) as u8,
        ((SAMPLE_RATE >> 16) & 0xFF) as u8,
    ]);
    // Standard AS Isochronous OUT Endpoint (UAC1 = 9 bytes)
    let spk_mps = SPEAKER_BYTES_PER_MS as u16;
    cfg.extend_from_slice(&[
        9,
        0x05, // bLength, ENDPOINT
        EP_SPEAKER_OUT,
        0x09, // Isochronous | Adaptive (no explicit feedback endpoint required)
        (spk_mps & 0xFF) as u8,
        (spk_mps >> 8) as u8,
        1, // bInterval = 1 ms
        0, // bRefresh
        0, // bSynchAddress
    ]);
    // CS AS Isochronous Audio Data Endpoint
    cfg.extend_from_slice(&[7, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00]);

    // Interface 2, Alt 0: Mic AS (Zero Bandwidth)
    cfg.extend_from_slice(&[9, 0x04, 2, 0, 0, 0x01, 0x02, 0x00, 0]);
    // Interface 2, Alt 1: Mic AS (Active, 48 kHz 16-bit Mono)
    cfg.extend_from_slice(&[9, 0x04, 2, 1, 1, 0x01, 0x02, 0x00, 0]);
    // CS AS General
    cfg.extend_from_slice(&[
        7, 0x24, 0x01, // bLength, CS_INTERFACE, AS_GENERAL
        6,    // bTerminalLink = OT 6
        1,    // bDelay = 1 frame
        0x01, 0x00, // wFormatTag = PCM
    ]);
    // CS AS Format Type I (48000 Hz, 1ch, 16-bit)
    cfg.extend_from_slice(&[
        11,
        0x24,
        0x02, // bLength, CS_INTERFACE, FORMAT_TYPE
        0x01, // FORMAT_TYPE_I
        MIC_CHANNELS as u8,
        2,  // bSubframeSize = 2 bytes
        16, // bBitResolution = 16 bits
        1,  // bSamFreqType = 1 discrete frequency
        (SAMPLE_RATE & 0xFF) as u8,
        ((SAMPLE_RATE >> 8) & 0xFF) as u8,
        ((SAMPLE_RATE >> 16) & 0xFF) as u8,
    ]);
    // Standard AS Isochronous IN Endpoint (UAC1 = 9 bytes)
    let mic_mps = MIC_BYTES_PER_MS as u16;
    cfg.extend_from_slice(&[
        9,
        0x05, // bLength, ENDPOINT
        EP_MIC_IN,
        0x05, // Isochronous | Asynchronous
        (mic_mps & 0xFF) as u8,
        (mic_mps >> 8) as u8,
        1, // bInterval = 1 ms
        0, // bRefresh
        0, // bSynchAddress
    ]);
    // CS AS Isochronous Audio Data Endpoint
    cfg.extend_from_slice(&[7, 0x25, 0x01, 0x00, 0x00, 0x00, 0x00]);

    let total_len = cfg.len() as u16;
    cfg[2] = (total_len & 0xFF) as u8;
    cfg[3] = (total_len >> 8) as u8;
    cfg
}

fn string_descriptor(index: u8) -> Option<Vec<u8>> {
    if index == 0 {
        // Supported language: US English (0x0409)
        return Some(vec![4, 0x03, 0x09, 0x04]);
    }
    let text = match index {
        1 => "BALVR",
        2 => "BALVR Headset",
        3 => "BALVR-AUDIO-0001",
        _ => return None,
    };
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let len = 2 + utf16.len() * 2;
    let mut out = Vec::with_capacity(len);
    out.push(len as u8);
    out.push(0x03);
    for ch in utf16 {
        out.extend_from_slice(&ch.to_le_bytes());
    }
    Some(out)
}

fn write_usbip_device_info(out: &mut Vec<u8>) {
    let mut path = [0u8; 256];
    let path_str = b"/sys/devices/virtual/usbip/1-1";
    path[..path_str.len()].copy_from_slice(path_str);
    out.extend_from_slice(&path);

    let mut busid = [0u8; 32];
    let bus_bytes = USB_BUS_ID.as_bytes();
    busid[..bus_bytes.len()].copy_from_slice(bus_bytes);
    out.extend_from_slice(&busid);

    out.extend_from_slice(&1u32.to_be_bytes()); // busnum
    out.extend_from_slice(&1u32.to_be_bytes()); // devnum
    out.extend_from_slice(&USB_SPEED_FULL.to_be_bytes());
    out.extend_from_slice(&USB_VID.to_be_bytes());
    out.extend_from_slice(&USB_PID.to_be_bytes());
    out.extend_from_slice(&USB_BCD_DEVICE.to_be_bytes());
    out.push(0x00); // bDeviceClass
    out.push(0x00); // bDeviceSubClass
    out.push(0x00); // bDeviceProtocol
    out.push(1); // bConfigurationValue
    out.push(1); // bNumConfigurations
    out.push(3); // bNumInterfaces
}

fn build_devlist_reply() -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + 312 + 12);
    out.extend_from_slice(&USBIP_VERSION.to_be_bytes());
    out.extend_from_slice(&OP_REP_DEVLIST.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // status = OK
    out.extend_from_slice(&1u32.to_be_bytes()); // nExportedDevices = 1
    write_usbip_device_info(&mut out);
    // 3 interfaces: AC (01, 01, 00), Speaker AS (01, 02, 00), Mic AS (01, 02, 00)
    out.extend_from_slice(&[0x01, 0x01, 0x00, 0x00]);
    out.extend_from_slice(&[0x01, 0x02, 0x00, 0x00]);
    out.extend_from_slice(&[0x01, 0x02, 0x00, 0x00]);
    out
}

fn build_import_reply(busid_req: &str) -> (bool, Vec<u8>) {
    let mut out = Vec::with_capacity(8 + 312);
    out.extend_from_slice(&USBIP_VERSION.to_be_bytes());
    out.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
    if busid_req == USB_BUS_ID {
        out.extend_from_slice(&0u32.to_be_bytes()); // status = OK
        write_usbip_device_info(&mut out);
        (true, out)
    } else {
        out.extend_from_slice(&1u32.to_be_bytes()); // status = error
        (false, out)
    }
}

#[allow(clippy::too_many_arguments)]
fn write_ret_submit_into(
    out: &mut Vec<u8>,
    seqnum: u32,
    status: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    data: &[u8],
    iso_descs: &[IsoPacketDesc],
) {
    out.clear();
    out.reserve(48 + data.len() + iso_descs.len() * 16);
    out.extend_from_slice(&USBIP_RET_SUBMIT.to_be_bytes());
    out.extend_from_slice(&seqnum.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // devid
    out.extend_from_slice(&0u32.to_be_bytes()); // direction
    out.extend_from_slice(&0u32.to_be_bytes()); // ep
    out.extend_from_slice(&status.to_be_bytes());
    out.extend_from_slice(&actual_length.to_be_bytes());
    out.extend_from_slice(&start_frame.to_be_bytes());
    out.extend_from_slice(&number_of_packets.to_be_bytes());
    out.extend_from_slice(&error_count.to_be_bytes());
    out.extend_from_slice(&[0u8; 8]); // padding
    out.extend_from_slice(data);
    for d in iso_descs {
        d.write_to(out);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_ret_submit(
    seqnum: u32,
    status: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    data: &[u8],
    iso_descs: &[IsoPacketDesc],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(48 + data.len() + iso_descs.len() * 16);
    write_ret_submit_into(
        &mut out,
        seqnum,
        status,
        actual_length,
        start_frame,
        number_of_packets,
        error_count,
        data,
        iso_descs,
    );
    out
}

fn build_ret_unlink(seqnum: u32, status: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    out.extend_from_slice(&USBIP_RET_UNLINK.to_be_bytes());
    out.extend_from_slice(&seqnum.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&status.to_be_bytes());
    out.extend_from_slice(&[0u8; 24]);
    out
}

/// Handles EP0 standard & UAC1 class-specific setup requests.
/// Returns `(status, response_bytes)` where `response_bytes` is only non-empty for IN requests.
fn handle_control_setup(
    setup: [u8; 8],
    out_data: &[u8],
    state: &mut ControlState,
    audio: &UsbHeadsetAudio,
) -> (i32, Vec<u8>) {
    let bm_request_type = setup[0];
    let b_request = setup[1];
    let w_value = u16::from_le_bytes([setup[2], setup[3]]);
    let w_index = u16::from_le_bytes([setup[4], setup[5]]);
    let w_length = u16::from_le_bytes([setup[6], setup[7]]) as usize;

    let req_type = (bm_request_type >> 5) & 0x03;
    let is_in = (bm_request_type & 0x80) != 0;

    // Standard USB requests (type == 0)
    if req_type == 0 {
        match b_request {
            // GET_STATUS
            0x00 if is_in => {
                let mut data = vec![0u8, 0u8];
                data.truncate(w_length);
                return (0, data);
            }
            // CLEAR_FEATURE / SET_FEATURE
            0x01 | 0x03 => return (0, Vec::new()),
            // GET_DESCRIPTOR
            0x06 if is_in => {
                let desc_type = (w_value >> 8) as u8;
                let desc_index = (w_value & 0xFF) as u8;
                let desc = match desc_type {
                    0x01 => Some(device_descriptor().to_vec()),
                    0x02 => Some(config_descriptor()),
                    0x03 => string_descriptor(desc_index),
                    _ => None,
                };
                return match desc {
                    Some(mut bytes) => {
                        bytes.truncate(w_length);
                        (0, bytes)
                    }
                    None => (LINUX_EPIPE, Vec::new()),
                };
            }
            // GET_CONFIGURATION
            0x08 if is_in => {
                let cfg = match state.config {
                    UsbConfigState::Unconfigured => 0u8,
                    UsbConfigState::Configured { .. } => 1u8,
                };
                let mut data = vec![cfg];
                data.truncate(w_length);
                return (0, data);
            }
            // SET_CONFIGURATION
            0x09 => {
                let cfg = (w_value & 0xFF) as u8;
                match cfg {
                    0 => {
                        state.config = UsbConfigState::Unconfigured;
                        audio.set_streaming_interfaces(false, false);
                        debug!("USB/IP headset: SET_CONFIGURATION(0)");
                        return (0, Vec::new());
                    }
                    1 => {
                        state.config = UsbConfigState::Configured {
                            speaker_streaming: false,
                            mic_streaming: false,
                        };
                        audio.set_streaming_interfaces(false, false);
                        debug!("USB/IP headset: SET_CONFIGURATION(1)");
                        return (0, Vec::new());
                    }
                    other => {
                        debug!("USB/IP headset: rejecting invalid SET_CONFIGURATION({other})");
                        return (LINUX_EPIPE, Vec::new());
                    }
                }
            }
            // GET_INTERFACE
            0x0A if is_in => {
                let iface = (w_index & 0xFF) as usize;
                let UsbConfigState::Configured {
                    speaker_streaming,
                    mic_streaming,
                } = state.config
                else {
                    return (LINUX_EPIPE, Vec::new());
                };
                let alt = match iface {
                    0 => 0u8,
                    1 => u8::from(speaker_streaming),
                    2 => u8::from(mic_streaming),
                    _ => return (LINUX_EPIPE, Vec::new()),
                };
                let mut data = vec![alt];
                data.truncate(w_length);
                return (0, data);
            }
            // SET_INTERFACE
            0x0B => {
                let iface = (w_index & 0xFF) as usize;
                let alt = (w_value & 0xFF) as u8;
                let UsbConfigState::Configured {
                    speaker_streaming,
                    mic_streaming,
                } = &mut state.config
                else {
                    return (LINUX_EPIPE, Vec::new());
                };
                match (iface, alt) {
                    (0, 0) => return (0, Vec::new()),
                    (1, 0 | 1) => {
                        *speaker_streaming = alt == 1;
                        audio.set_streaming_interfaces(*speaker_streaming, *mic_streaming);
                        info!(
                            "USB/IP headset: Speakers stream {}",
                            if *speaker_streaming {
                                "STARTED"
                            } else {
                                "stopped"
                            }
                        );
                        return (0, Vec::new());
                    }
                    (2, 0 | 1) => {
                        *mic_streaming = alt == 1;
                        audio.set_streaming_interfaces(*speaker_streaming, *mic_streaming);
                        info!(
                            "USB/IP headset: Microphone stream {}",
                            if *mic_streaming { "STARTED" } else { "stopped" }
                        );
                        return (0, Vec::new());
                    }
                    _ => return (LINUX_EPIPE, Vec::new()),
                }
            }
            _ => {
                debug!(
                    "USB/IP headset: unhandled std request bm=0x{bm_request_type:02x} req=0x{b_request:02x} val=0x{w_value:04x} idx=0x{w_index:04x}"
                );
                return (LINUX_EPIPE, Vec::new());
            }
        }
    }

    // Class-specific UAC1 requests (type == 1)
    if req_type == 1 {
        let recipient = bm_request_type & 0x1F;
        // Interface recipient -> Feature Unit control
        if recipient == 0x01 {
            let unit_id = (w_index >> 8) as u8;
            let cs = (w_value >> 8) as u8;
            let ch = (w_value & 0xFF) as u8;
            return handle_feature_unit(
                unit_id, cs, ch, b_request, is_in, w_length, out_data, state, audio,
            );
        }
        // Endpoint recipient -> Sampling Frequency Control (0x01)
        if recipient == 0x02 {
            let cs = (w_value >> 8) as u8;
            if cs == 0x01 {
                if is_in {
                    let mut freq = vec![
                        (SAMPLE_RATE & 0xFF) as u8,
                        ((SAMPLE_RATE >> 8) & 0xFF) as u8,
                        ((SAMPLE_RATE >> 16) & 0xFF) as u8,
                    ];
                    freq.truncate(w_length);
                    return (0, freq);
                } else {
                    return (0, Vec::new());
                }
            }
        }
    }

    debug!(
        "USB/IP headset: stalling setup bm=0x{bm_request_type:02x} req=0x{b_request:02x} val=0x{w_value:04x} idx=0x{w_index:04x}"
    );
    (LINUX_EPIPE, Vec::new())
}

#[allow(clippy::too_many_arguments)]
fn handle_feature_unit(
    unit_id: u8,
    cs: u8,
    ch: u8,
    b_request: u8,
    is_in: bool,
    w_length: usize,
    out_data: &[u8],
    state: &mut ControlState,
    audio: &UsbHeadsetAudio,
) -> (i32, Vec<u8>) {
    // Volume range: -96.0 dB to 0.0 dB in 1.0 dB steps (UAC1 uses 1/256 dB signed i16)
    const VOL_MIN: i16 = -96 * 256;
    const VOL_MAX: i16 = 0;
    const VOL_RES: i16 = 256;

    match (unit_id, cs) {
        (FU_SPEAKER_ID, FU_MUTE_CONTROL) => {
            if !is_in && b_request == UAC_SET_CUR {
                if let Some(&b) = out_data.first() {
                    state.speaker_mute = b != 0;
                    audio
                        .speaker_muted
                        .store(state.speaker_mute, Ordering::Relaxed);
                }
                (0, Vec::new())
            } else if is_in && b_request == UAC_GET_CUR {
                let mut v = vec![u8::from(state.speaker_mute)];
                v.truncate(w_length);
                (0, v)
            } else {
                (LINUX_EPIPE, Vec::new())
            }
        }
        (FU_SPEAKER_ID, FU_VOLUME_CONTROL) => {
            let idx = match ch {
                1 => Some(0),
                2 => Some(1),
                0 | 0xFF => Some(0),
                _ => None,
            };
            let Some(i) = idx else {
                return (LINUX_EPIPE, Vec::new());
            };
            if !is_in && b_request == UAC_SET_CUR {
                if out_data.len() >= 2 {
                    let val = i16::from_le_bytes([out_data[0], out_data[1]]);
                    let gain_bits = uac_vol_q8_to_linear(val).to_bits();
                    if ch == 0 || ch == 0xFF {
                        state.speaker_vol = [val, val];
                        audio.speaker_gain_l.store(gain_bits, Ordering::Relaxed);
                        audio.speaker_gain_r.store(gain_bits, Ordering::Relaxed);
                    } else {
                        state.speaker_vol[i] = val;
                        if i == 0 {
                            audio.speaker_gain_l.store(gain_bits, Ordering::Relaxed);
                        } else {
                            audio.speaker_gain_r.store(gain_bits, Ordering::Relaxed);
                        }
                    }
                }
                (0, Vec::new())
            } else if is_in {
                let val = match b_request {
                    UAC_GET_CUR => state.speaker_vol[i],
                    UAC_GET_MIN => VOL_MIN,
                    UAC_GET_MAX => VOL_MAX,
                    UAC_GET_RES => VOL_RES,
                    _ => return (LINUX_EPIPE, Vec::new()),
                };
                let mut v = val.to_le_bytes().to_vec();
                v.truncate(w_length);
                (0, v)
            } else {
                (LINUX_EPIPE, Vec::new())
            }
        }
        (FU_MIC_ID, FU_MUTE_CONTROL) => {
            if !is_in && b_request == UAC_SET_CUR {
                if let Some(&b) = out_data.first() {
                    state.mic_mute = b != 0;
                    audio.mic_muted.store(state.mic_mute, Ordering::Relaxed);
                }
                (0, Vec::new())
            } else if is_in && b_request == UAC_GET_CUR {
                let mut v = vec![u8::from(state.mic_mute)];
                v.truncate(w_length);
                (0, v)
            } else {
                (LINUX_EPIPE, Vec::new())
            }
        }
        (FU_MIC_ID, FU_VOLUME_CONTROL) => {
            if !is_in && b_request == UAC_SET_CUR {
                if out_data.len() >= 2 {
                    state.mic_vol = i16::from_le_bytes([out_data[0], out_data[1]]);
                    audio.mic_gain.store(
                        uac_vol_q8_to_linear(state.mic_vol).to_bits(),
                        Ordering::Relaxed,
                    );
                }
                (0, Vec::new())
            } else if is_in {
                let val = match b_request {
                    UAC_GET_CUR => state.mic_vol,
                    UAC_GET_MIN => VOL_MIN,
                    UAC_GET_MAX => VOL_MAX,
                    UAC_GET_RES => VOL_RES,
                    _ => return (LINUX_EPIPE, Vec::new()),
                };
                let mut v = val.to_le_bytes().to_vec();
                v.truncate(w_length);
                (0, v)
            } else {
                (LINUX_EPIPE, Vec::new())
            }
        }
        _ => (LINUX_EPIPE, Vec::new()),
    }
}

/// High-resolution sleep helper (uses Windows high-res waitable timer when available so 1 ms
/// isochronous USB pacing stays tight without burning CPU).
struct IsoPacer {
    next_deadline: Instant,
    #[cfg(windows)]
    timer_handle: Option<windows::Win32::Foundation::HANDLE>,
}

impl IsoPacer {
    fn new() -> Self {
        #[cfg(windows)]
        let timer_handle = unsafe {
            use windows::Win32::System::Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
            };
            const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
            CreateWaitableTimerExW(
                None,
                windows::core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
            .ok()
        };
        Self {
            next_deadline: Instant::now(),
            #[cfg(windows)]
            timer_handle,
        }
    }

    fn wait_ms(&mut self, ms: u64) {
        let now = Instant::now();
        let step = Duration::from_millis(ms.max(1));
        // If we fell behind by more than 40 ms (e.g., stream just started), re-anchor cleanly.
        if now.saturating_duration_since(self.next_deadline) > Duration::from_millis(40) {
            self.next_deadline = now + step;
        } else {
            self.next_deadline += step;
        }

        let remaining = self.next_deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return;
        }

        #[cfg(windows)]
        if let Some(handle) = self.timer_handle {
            use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
            // Relative time in negative 100-nanosecond intervals
            let due_100ns = -((remaining.as_nanos() / 100).max(1) as i64);
            unsafe {
                if SetWaitableTimer(handle, &due_100ns, 0, None, None, false).is_ok() {
                    let _ = WaitForSingleObject(handle, 100);
                    return;
                }
            }
        }
        thread::sleep(remaining);
    }
}

#[cfg(windows)]
impl Drop for IsoPacer {
    fn drop(&mut self) {
        if let Some(handle) = self.timer_handle.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_iso_worker(
    name: &'static str,
    rx: mpsc::Receiver<PendingIsoUrb>,
    urb_pool: Arc<Mutex<Vec<PendingIsoUrb>>>,
    tx_writer: mpsc::Sender<Vec<u8>>,
    reply_pool: Arc<Mutex<Vec<Vec<u8>>>>,
    audio: Arc<UsbHeadsetAudio>,
    cancelled: Arc<(AtomicUsize, Mutex<VecDeque<u32>>)>,
    frame_counter: Arc<AtomicU32>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            #[cfg(windows)]
            let _priority = crate::windows::raise_audio_thread_priority();

            let mut pacer = IsoPacer::new();
            let mut scratch = Vec::with_capacity(SPEAKER_BYTES_PER_MS * 16);
            let recycle_urb = |pool: &Mutex<Vec<PendingIsoUrb>>, mut u: PendingIsoUrb| {
                u.out_payload.clear();
                u.iso_descs.clear();
                let mut guard = pool.lock();
                if guard.len() < 32 {
                    guard.push(u);
                }
            };
            let take_reply_buf = |pool: &Mutex<Vec<Vec<u8>>>| -> Vec<u8> {
                pool.lock()
                    .pop()
                    .unwrap_or_else(|| Vec::with_capacity(SPEAKER_BYTES_PER_MS * 16 + 512))
            };

            while let Ok(mut urb) = rx.recv() {
                let num_pkts = urb.iso_descs.len().max(1);

                // For Speaker OUT, unpack and forward PCM *immediately* before pacing the USB/IP
                // completion ACK — shaves a full URB (~8-10 ms) off game audio latency while
                // preserving the exact 48 kHz 1 ms/packet USB bus clock.
                let mut out_total_bytes = 0usize;
                if urb.direction == USBIP_DIR_OUT {
                    let mut packed_cursor = 0usize;
                    scratch.clear();
                    for d in &mut urb.iso_descs {
                        let len = d.length as usize;
                        let off = d.offset as usize;
                        if off + len <= urb.out_payload.len() {
                            scratch.extend_from_slice(&urb.out_payload[off..off + len]);
                            d.actual_length = d.length;
                            d.status = 0;
                            out_total_bytes += len;
                        } else if packed_cursor + len <= urb.out_payload.len() {
                            scratch.extend_from_slice(
                                &urb.out_payload[packed_cursor..packed_cursor + len],
                            );
                            packed_cursor += len;
                            d.actual_length = d.length;
                            d.status = 0;
                            out_total_bytes += len;
                        } else {
                            d.actual_length = 0;
                            d.status = 0;
                        }
                    }
                    if !scratch.is_empty() {
                        audio.apply_speaker_gain(&mut scratch);
                        audio.on_speaker_urb_pcm(&scratch);
                    }
                }

                pacer.wait_ms(num_pkts as u64);

                let was_cancelled = if cancelled.0.load(Ordering::Acquire) == 0 {
                    false
                } else {
                    let mut c = cancelled.1.lock();
                    if let Some(pos) = c.iter().position(|&s| s == urb.seqnum) {
                        c.remove(pos);
                        cancelled.0.store(c.len(), Ordering::Release);
                        true
                    } else {
                        false
                    }
                };
                if was_cancelled {
                    let mut reply = take_reply_buf(&reply_pool);
                    write_ret_submit_into(
                        &mut reply,
                        urb.seqnum,
                        LINUX_ECONNRESET,
                        0,
                        urb.start_frame,
                        urb.iso_descs.len() as i32,
                        0,
                        &[],
                        &urb.iso_descs,
                    );
                    recycle_urb(&urb_pool, urb);
                    if tx_writer.send(reply).is_err() {
                        break;
                    }
                    continue;
                }

                let start_frame = if urb.start_frame > 0 {
                    urb.start_frame
                } else {
                    (frame_counter.fetch_add(num_pkts as u32, Ordering::Relaxed) & 0x7FFF_FFFF)
                        as i32
                };

                let mut reply = take_reply_buf(&reply_pool);
                if urb.direction == USBIP_DIR_OUT {
                    write_ret_submit_into(
                        &mut reply,
                        urb.seqnum,
                        0,
                        out_total_bytes as i32,
                        start_frame,
                        urb.iso_descs.len() as i32,
                        0,
                        &[],
                        &urb.iso_descs,
                    );
                } else {
                    // Microphone IN: fill requested packet lengths from mic ring buffer right as
                    // the 1 ms frames elapse so headset mic audio is as fresh as possible.
                    let total_len: usize = urb.iso_descs.iter().map(|d| d.length as usize).sum();
                    scratch.resize(total_len, 0);
                    audio.fill_mic_urb_pcm(&mut scratch);
                    for d in &mut urb.iso_descs {
                        d.actual_length = d.length;
                        d.status = 0;
                    }
                    write_ret_submit_into(
                        &mut reply,
                        urb.seqnum,
                        0,
                        total_len as i32,
                        start_frame,
                        urb.iso_descs.len() as i32,
                        0,
                        &scratch,
                        &urb.iso_descs,
                    );
                }
                recycle_urb(&urb_pool, urb);
                if tx_writer.send(reply).is_err() {
                    break;
                }
            }
        })
        .expect("failed to spawn USB/IP ISO worker")
}

fn handle_client(
    mut stream: TcpStream,
    peer: SocketAddr,
    audio: Arc<UsbHeadsetAudio>,
    running: Arc<AtomicBool>,
) -> Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;

    // Handshake: 8-byte OP header
    let mut op_hdr = [0u8; 8];
    read_exact_poll(&mut stream, &mut op_hdr, &running)?;
    let version = u16::from_be_bytes([op_hdr[0], op_hdr[1]]);
    let code = u16::from_be_bytes([op_hdr[2], op_hdr[3]]);
    if version != USBIP_VERSION {
        warn!("USB/IP client {peer} sent unexpected version 0x{version:04x}");
    }

    let _import_lease = match code {
        OP_REQ_DEVLIST => {
            let reply = build_devlist_reply();
            stream.write_all(&reply)?;
            stream.flush()?;
            debug!("USB/IP client {peer}: answered OP_REQ_DEVLIST");
            return Ok(());
        }
        OP_REQ_IMPORT => {
            let mut busid_buf = [0u8; 32];
            read_exact_poll(&mut stream, &mut busid_buf, &running)?;
            let end = busid_buf.iter().position(|&b| b == 0).unwrap_or(32);
            let busid = String::from_utf8_lossy(&busid_buf[..end]).into_owned();
            let lease = if busid == USB_BUS_ID {
                audio.try_acquire_import()
            } else {
                None
            };
            let (ok, reply) = if lease.is_some() {
                build_import_reply(&busid)
            } else {
                build_import_reply("")
            };
            stream.write_all(&reply)?;
            stream.flush()?;
            let Some(lease) = lease else {
                if busid == USB_BUS_ID {
                    warn!("USB/IP client {peer}: rejected import for '{busid}' (already attached)");
                } else {
                    warn!("USB/IP client {peer}: rejected import for unknown busid '{busid}'");
                }
                return Ok(());
            };
            debug_assert!(ok);
            info!("USB/IP headset ATTACHED by {peer} (busid '{busid}')");
            lease
        }
        other => {
            warn!("USB/IP client {peer}: unknown op code 0x{other:04x}");
            return Ok(());
        }
    };

    let mut write_stream = stream.try_clone()?;
    let reply_pool = Arc::new(Mutex::new(Vec::<Vec<u8>>::with_capacity(32)));
    let urb_pool = Arc::new(Mutex::new(Vec::<PendingIsoUrb>::with_capacity(32)));
    let (tx_writer, rx_writer) = mpsc::channel::<Vec<u8>>();
    let writer_thread = thread::Builder::new()
        .name("usbip-headset-writer".into())
        .spawn({
            let reply_pool = Arc::clone(&reply_pool);
            move || {
                #[cfg(windows)]
                let _priority = crate::windows::raise_audio_thread_priority();

                while let Ok(mut packet) = rx_writer.recv() {
                    if write_stream.write_all(&packet).is_err() {
                        break;
                    }
                    if packet.capacity() <= 64 * 1024 {
                        packet.clear();
                        let mut pool = reply_pool.lock();
                        if pool.len() < 32 {
                            pool.push(packet);
                        }
                    }
                }
            }
        })?;

    let cancelled = Arc::new((
        AtomicUsize::new(0),
        Mutex::new(VecDeque::<u32>::with_capacity(32)),
    ));
    let frame_counter = Arc::new(AtomicU32::new(1));

    let (tx_spk, rx_spk) = mpsc::channel::<PendingIsoUrb>();
    let (tx_mic, rx_mic) = mpsc::channel::<PendingIsoUrb>();
    let spk_worker = spawn_iso_worker(
        "usbip-iso-spk",
        rx_spk,
        Arc::clone(&urb_pool),
        tx_writer.clone(),
        Arc::clone(&reply_pool),
        Arc::clone(&audio),
        Arc::clone(&cancelled),
        Arc::clone(&frame_counter),
    );
    let mic_worker = spawn_iso_worker(
        "usbip-iso-mic",
        rx_mic,
        Arc::clone(&urb_pool),
        tx_writer.clone(),
        Arc::clone(&reply_pool),
        Arc::clone(&audio),
        Arc::clone(&cancelled),
        Arc::clone(&frame_counter),
    );

    let mut reader = io::BufReader::with_capacity(8 * 1024, stream);
    let mut ctrl_state = ControlState::default();
    let mut hdr = [0u8; 48];
    let mut ctrl_payload_buf = Vec::<u8>::with_capacity(256);
    let mut iso_raw = Vec::<u8>::with_capacity(16 * 32);

    while running.load(Ordering::Acquire) {
        if let Err(e) = read_exact_poll(&mut reader, &mut hdr, &running) {
            debug!("USB/IP read loop stopped: {e}");
            break;
        }
        let command = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let seqnum = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
        let direction = u32::from_be_bytes(hdr[12..16].try_into().unwrap());
        let ep = u32::from_be_bytes(hdr[16..20].try_into().unwrap());

        match command {
            USBIP_CMD_SUBMIT => {
                let transfer_len =
                    i32::from_be_bytes(hdr[24..28].try_into().unwrap()).max(0) as usize;
                let start_frame = i32::from_be_bytes(hdr[28..32].try_into().unwrap());
                let raw_num_pkts = i32::from_be_bytes(hdr[32..36].try_into().unwrap());
                let num_pkts = if raw_num_pkts > 0 {
                    raw_num_pkts as usize
                } else {
                    0
                };
                let mut setup = [0u8; 8];
                setup.copy_from_slice(&hdr[40..48]);

                let is_spk_out = ep == (EP_SPEAKER_OUT & 0x0F) as u32 && direction == USBIP_DIR_OUT;
                let is_mic_in = ep == (EP_MIC_IN & 0x0F) as u32 && direction == USBIP_DIR_IN;

                if is_spk_out || is_mic_in {
                    let mut urb = urb_pool.lock().pop().unwrap_or_else(|| PendingIsoUrb {
                        seqnum: 0,
                        direction: 0,
                        start_frame: 0,
                        out_payload: Vec::with_capacity(SPEAKER_BYTES_PER_MS * 16),
                        iso_descs: Vec::with_capacity(16),
                    });
                    urb.seqnum = seqnum;
                    urb.direction = direction;
                    urb.start_frame = start_frame;
                    urb.out_payload.clear();
                    if is_spk_out && transfer_len > 0 {
                        urb.out_payload.resize(transfer_len, 0);
                        if read_exact_poll(&mut reader, &mut urb.out_payload, &running).is_err() {
                            break;
                        }
                    }
                    urb.iso_descs.clear();
                    if num_pkts > 0 {
                        iso_raw.resize(num_pkts * 16, 0);
                        if read_exact_poll(&mut reader, &mut iso_raw, &running).is_err() {
                            break;
                        }
                        for chunk in iso_raw.chunks_exact(16) {
                            urb.iso_descs.push(IsoPacketDesc::read_from(chunk));
                        }
                    }
                    let send_res = if is_spk_out {
                        tx_spk.send(urb)
                    } else {
                        tx_mic.send(urb)
                    };
                    if send_res.is_err() {
                        break;
                    }
                } else {
                    ctrl_payload_buf.clear();
                    if direction == USBIP_DIR_OUT && transfer_len > 0 {
                        ctrl_payload_buf.resize(transfer_len, 0);
                        if read_exact_poll(&mut reader, &mut ctrl_payload_buf, &running).is_err() {
                            break;
                        }
                    }
                    if num_pkts > 0 {
                        iso_raw.resize(num_pkts * 16, 0);
                        if read_exact_poll(&mut reader, &mut iso_raw, &running).is_err() {
                            break;
                        }
                    }

                    if ep == 0 {
                        let (status, resp_data) =
                            handle_control_setup(setup, &ctrl_payload_buf, &mut ctrl_state, &audio);
                        let actual_len = if direction == USBIP_DIR_IN {
                            resp_data.len() as i32
                        } else {
                            transfer_len as i32
                        };
                        let wire_data = if direction == USBIP_DIR_IN {
                            resp_data.as_slice()
                        } else {
                            &[]
                        };
                        let reply =
                            build_ret_submit(seqnum, status, actual_len, 0, 0, 0, wire_data, &[]);
                        if tx_writer.send(reply).is_err() {
                            break;
                        }
                    } else {
                        debug!("USB/IP headset: stalling unknown ep={ep} dir={direction}");
                        let reply = build_ret_submit(seqnum, LINUX_EPIPE, 0, 0, 0, 0, &[], &[]);
                        if tx_writer.send(reply).is_err() {
                            break;
                        }
                    }
                }
            }
            USBIP_CMD_UNLINK => {
                let unlink_seq = u32::from_be_bytes(hdr[20..24].try_into().unwrap());
                {
                    let mut c = cancelled.1.lock();
                    if c.len() >= 128 {
                        c.pop_front();
                    }
                    c.push_back(unlink_seq);
                    cancelled.0.store(c.len(), Ordering::Release);
                }
                let reply = build_ret_unlink(seqnum, 0);
                if tx_writer.send(reply).is_err() {
                    break;
                }
            }
            other => {
                warn!("USB/IP headset: unknown URB command 0x{other:08x}");
                break;
            }
        }
    }

    drop(tx_spk);
    drop(tx_mic);
    drop(tx_writer);
    let _ = spk_worker.join();
    let _ = mic_worker.join();
    let _ = writer_thread.join();
    drop(_import_lease);
    info!("USB/IP headset DETACHED from {peer}");
    Ok(())
}

fn read_exact_poll(
    stream: &mut impl Read,
    mut buf: &mut [u8],
    running: &AtomicBool,
) -> io::Result<()> {
    while !buf.is_empty() {
        if !running.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "server stopping",
            ));
        }
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "USB/IP peer closed connection",
                ));
            }
            Ok(n) => {
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uac1_descriptors_have_exact_lengths_and_valid_structure() {
        let dev = device_descriptor();
        assert_eq!(dev.len(), 18);
        assert_eq!(dev[0], 18);
        assert_eq!(dev[1], 0x01);

        let cfg = config_descriptor();
        let w_total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
        assert_eq!(w_total, cfg.len());

        // Walk every sub-descriptor to verify exact length chain and 9-byte UAC1 endpoints.
        let mut off = 0usize;
        let mut endpoint_count = 0usize;
        while off < cfg.len() {
            let b_len = cfg[off] as usize;
            let b_type = cfg[off + 1];
            assert!(b_len >= 2, "invalid descriptor length at {off}");
            assert!(
                off + b_len <= cfg.len(),
                "descriptor overflows config at {off}"
            );
            if b_type == 0x05 {
                assert_eq!(b_len, 9, "UAC1 standard audio endpoints must be 9 bytes");
                endpoint_count += 1;
            }
            off += b_len;
        }
        assert_eq!(off, cfg.len());
        assert_eq!(endpoint_count, 2);
    }

    #[test]
    fn usbip_devlist_and_import_wire_sizes_match_spec() {
        let devlist = build_devlist_reply();
        // 8-byte op hdr + 4-byte count + 312-byte device + 3*4-byte interfaces
        assert_eq!(devlist.len(), 12 + 312 + 12);

        let (ok, import_ok) = build_import_reply(USB_BUS_ID);
        assert!(ok);
        assert_eq!(import_ok.len(), 8 + 312);

        let (ok_bad, import_bad) = build_import_reply("9-9");
        assert!(!ok_bad);
        assert_eq!(import_bad.len(), 8);
    }

    #[test]
    fn control_requests_serve_descriptors_and_feature_units() {
        let audio = Arc::new(UsbHeadsetAudio::default());
        let lease = audio.try_acquire_import().expect("initial import succeeds");
        assert!(
            audio.try_acquire_import().is_none(),
            "double import rejected"
        );
        let mut state = ControlState::default();

        // GET_DESCRIPTOR(DEVICE)
        let (st, dev) = handle_control_setup(
            [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0],
            &[],
            &mut state,
            &audio,
        );
        assert_eq!(st, 0);
        assert_eq!(dev.len(), 18);

        // GET_DESCRIPTOR(CONFIG)
        let (st, cfg) = handle_control_setup(
            [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, 0xFF, 0x00],
            &[],
            &mut state,
            &audio,
        );
        assert_eq!(st, 0);
        assert_eq!(cfg, config_descriptor());

        // SET_CUR / GET_CUR speaker mute
        let (st, _) = handle_control_setup(
            [
                0x21,
                UAC_SET_CUR,
                0x00,
                FU_MUTE_CONTROL,
                0x00,
                FU_SPEAKER_ID,
                1,
                0,
            ],
            &[1],
            &mut state,
            &audio,
        );
        assert_eq!(st, 0);
        let (st, mute) = handle_control_setup(
            [
                0xA1,
                UAC_GET_CUR,
                0x00,
                FU_MUTE_CONTROL,
                0x00,
                FU_SPEAKER_ID,
                1,
                0,
            ],
            &[],
            &mut state,
            &audio,
        );
        assert_eq!(st, 0);
        assert_eq!(mute, vec![1]);

        // SET_INTERFACE before SET_CONFIGURATION(1) stalls
        let (st, _) = handle_control_setup([0x01, 0x0B, 1, 0, 1, 0, 0, 0], &[], &mut state, &audio);
        assert_eq!(st, LINUX_EPIPE);
        assert!(!audio.is_speaker_active());

        // SET_CONFIGURATION(1), then SET_INTERFACE(1, 1) activates speakers
        let (st, _) = handle_control_setup([0x00, 0x09, 1, 0, 0, 0, 0, 0], &[], &mut state, &audio);
        assert_eq!(st, 0);
        let (st, _) = handle_control_setup([0x01, 0x0B, 1, 0, 1, 0, 0, 0], &[], &mut state, &audio);
        assert_eq!(st, 0);
        assert!(audio.is_speaker_active());

        // Out-of-range alt setting stalls
        let (st, _) = handle_control_setup([0x01, 0x0B, 2, 0, 1, 0, 0, 0], &[], &mut state, &audio);
        assert_eq!(st, LINUX_EPIPE);
        assert!(audio.is_speaker_active());

        // SET_CONFIGURATION(0) deactivates streaming interfaces
        let (st, _) = handle_control_setup([0x00, 0x09, 0, 0, 0, 0, 0, 0], &[], &mut state, &audio);
        assert_eq!(st, 0);
        assert!(!audio.is_speaker_active());

        // Dropping the import lease detaches and resets Feature Unit mute/gain atomics
        drop(lease);
        assert!(!audio.is_attached());
        assert!(!audio.speaker_muted.load(Ordering::Relaxed));
    }

    #[test]
    fn loopback_downmixes_stereo_speakers_into_mono_mic() {
        let audio = UsbHeadsetAudio::default();
        audio.loopback.store(true, Ordering::Relaxed);

        let mut stereo = Vec::new();
        for _ in 0..48 {
            stereo.extend_from_slice(&1000i16.to_le_bytes());
            stereo.extend_from_slice(&3000i16.to_le_bytes());
        }
        audio.on_speaker_urb_pcm(&stereo);

        let mut mic = vec![0u8; 96];
        audio.fill_mic_urb_pcm(&mut mic);
        for sample in mic.chunks_exact(2) {
            assert_eq!(i16::from_le_bytes([sample[0], sample[1]]), 2000);
        }
    }

    #[test]
    fn tcp_devlist_import_control_and_iso_loopback_roundtrip() {
        let server = UsbHeadsetServer::start("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.addr();
        server.audio().loopback.store(true, Ordering::Relaxed);

        // 1) OP_REQ_DEVLIST
        {
            let mut s = TcpStream::connect(addr).unwrap();
            let mut req = Vec::new();
            req.extend_from_slice(&USBIP_VERSION.to_be_bytes());
            req.extend_from_slice(&OP_REQ_DEVLIST.to_be_bytes());
            req.extend_from_slice(&0u32.to_be_bytes());
            s.write_all(&req).unwrap();

            let mut rep = vec![0u8; 12 + 312 + 12];
            s.read_exact(&mut rep).unwrap();
            assert_eq!(u16::from_be_bytes([rep[2], rep[3]]), OP_REP_DEVLIST);
            assert_eq!(u32::from_be_bytes([rep[8], rep[9], rep[10], rep[11]]), 1);
        }

        // 2) OP_REQ_IMPORT + EP0 GET_DESCRIPTOR + ISO OUT (Speaker) -> ISO IN (Mic loopback)
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        let mut import_req = Vec::new();
        import_req.extend_from_slice(&USBIP_VERSION.to_be_bytes());
        import_req.extend_from_slice(&OP_REQ_IMPORT.to_be_bytes());
        import_req.extend_from_slice(&0u32.to_be_bytes());
        let mut busid = [0u8; 32];
        busid[..USB_BUS_ID.len()].copy_from_slice(USB_BUS_ID.as_bytes());
        import_req.extend_from_slice(&busid);
        s.write_all(&import_req).unwrap();

        let mut import_rep = vec![0u8; 8 + 312];
        s.read_exact(&mut import_rep).unwrap();
        assert_eq!(
            u16::from_be_bytes([import_rep[2], import_rep[3]]),
            OP_REP_IMPORT
        );
        assert_eq!(
            u32::from_be_bytes([import_rep[4], import_rep[5], import_rep[6], import_rep[7]]),
            0
        );

        // Send 1 ms ISO OUT packet (192 bytes stereo = 48 frames of (1200, 1200))
        let mut spk_payload = Vec::with_capacity(SPEAKER_BYTES_PER_MS);
        for _ in 0..48 {
            spk_payload.extend_from_slice(&1200i16.to_le_bytes());
            spk_payload.extend_from_slice(&1200i16.to_le_bytes());
        }
        let mut out_urb = Vec::new();
        out_urb.extend_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        out_urb.extend_from_slice(&1u32.to_be_bytes()); // seqnum
        out_urb.extend_from_slice(&0x0001_0001u32.to_be_bytes()); // devid
        out_urb.extend_from_slice(&USBIP_DIR_OUT.to_be_bytes());
        out_urb.extend_from_slice(&1u32.to_be_bytes()); // ep 1
        out_urb.extend_from_slice(&0u32.to_be_bytes()); // flags
        out_urb.extend_from_slice(&(SPEAKER_BYTES_PER_MS as i32).to_be_bytes());
        out_urb.extend_from_slice(&0i32.to_be_bytes()); // start_frame
        out_urb.extend_from_slice(&1i32.to_be_bytes()); // 1 iso pkt
        out_urb.extend_from_slice(&1i32.to_be_bytes()); // interval
        out_urb.extend_from_slice(&[0u8; 8]); // setup
        out_urb.extend_from_slice(&spk_payload);
        IsoPacketDesc {
            offset: 0,
            length: SPEAKER_BYTES_PER_MS as u32,
            actual_length: 0,
            status: 0,
        }
        .write_to(&mut out_urb);
        s.write_all(&out_urb).unwrap();

        let mut out_rep = vec![0u8; 48 + 16];
        s.read_exact(&mut out_rep).unwrap();
        assert_eq!(
            u32::from_be_bytes(out_rep[0..4].try_into().unwrap()),
            USBIP_RET_SUBMIT
        );
        assert_eq!(i32::from_be_bytes(out_rep[20..24].try_into().unwrap()), 0);
        assert_eq!(
            i32::from_be_bytes(out_rep[24..28].try_into().unwrap()),
            SPEAKER_BYTES_PER_MS as i32
        );

        // Send 1 ms ISO IN packet (96 bytes mono) and verify loopback PCM arrived!
        let mut in_urb = Vec::new();
        in_urb.extend_from_slice(&USBIP_CMD_SUBMIT.to_be_bytes());
        in_urb.extend_from_slice(&2u32.to_be_bytes()); // seqnum
        in_urb.extend_from_slice(&0x0001_0001u32.to_be_bytes());
        in_urb.extend_from_slice(&USBIP_DIR_IN.to_be_bytes());
        in_urb.extend_from_slice(&2u32.to_be_bytes()); // ep 2
        in_urb.extend_from_slice(&0u32.to_be_bytes());
        in_urb.extend_from_slice(&(MIC_BYTES_PER_MS as i32).to_be_bytes());
        in_urb.extend_from_slice(&0i32.to_be_bytes());
        in_urb.extend_from_slice(&1i32.to_be_bytes());
        in_urb.extend_from_slice(&1i32.to_be_bytes());
        in_urb.extend_from_slice(&[0u8; 8]);
        IsoPacketDesc {
            offset: 0,
            length: MIC_BYTES_PER_MS as u32,
            actual_length: 0,
            status: 0,
        }
        .write_to(&mut in_urb);
        s.write_all(&in_urb).unwrap();

        let mut in_rep = vec![0u8; 48 + MIC_BYTES_PER_MS + 16];
        s.read_exact(&mut in_rep).unwrap();
        assert_eq!(
            u32::from_be_bytes(in_rep[0..4].try_into().unwrap()),
            USBIP_RET_SUBMIT
        );
        assert_eq!(
            i32::from_be_bytes(in_rep[24..28].try_into().unwrap()),
            MIC_BYTES_PER_MS as i32
        );
        let mic_pcm = &in_rep[48..48 + MIC_BYTES_PER_MS];
        for sample in mic_pcm.chunks_exact(2) {
            assert_eq!(i16::from_le_bytes([sample[0], sample[1]]), 1200);
        }
    }

    #[test]
    fn resampler_converts_44100_to_48000_accurately() {
        let mut r = LinearMonoResampler::new(44_100, 48_000);
        let mut input = Vec::with_capacity(44_100 * 2);
        for i in 0..44_100usize {
            let v = ((i as f32 * std::f32::consts::TAU * 440.0 / 44_100.0).sin() * 10_000.0) as i16;
            input.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        let mut total_out_samples = 0usize;
        // Feed in realistic 10 ms chunks (441 samples = 882 bytes)
        for chunk in input.chunks(441 * 2) {
            r.resample_i16_le(chunk, &mut out);
            total_out_samples += out.len() / 2;
        }
        assert!((total_out_samples as isize - 48_000).abs() <= 2);
    }

    #[test]
    fn feature_unit_volume_and_mute_scale_speaker_and_mic_pcm() {
        let audio = UsbHeadsetAudio::default();
        let mut state = ControlState::default();

        // Set speaker volume to -6 dB (~0.5012 linear) on both channels.
        let vol_neg6 = (-6i16 * 256).to_le_bytes();
        handle_control_setup(
            [
                0x21,
                UAC_SET_CUR,
                0x00,
                FU_VOLUME_CONTROL,
                0x00,
                FU_SPEAKER_ID,
                2,
                0,
            ],
            &vol_neg6,
            &mut state,
            &audio,
        );
        let mut spk = Vec::new();
        spk.extend_from_slice(&10_000i16.to_le_bytes());
        spk.extend_from_slice(&(-10_000i16).to_le_bytes());
        audio.apply_speaker_gain(&mut spk);
        let l = i16::from_le_bytes([spk[0], spk[1]]);
        let r = i16::from_le_bytes([spk[2], spk[3]]);
        assert!((l - 5012).abs() <= 2);
        assert!((r + 5012).abs() <= 2);

        // Mute mic -> fill_mic_urb_pcm outputs silence while draining ring buffer.
        audio.push_mic_pcm(&[0x10, 0x20, 0x30, 0x40]);
        handle_control_setup(
            [
                0x21,
                UAC_SET_CUR,
                0x00,
                FU_MUTE_CONTROL,
                0x00,
                FU_MIC_ID,
                1,
                0,
            ],
            &[1],
            &mut state,
            &audio,
        );
        let mut mic = [0xFFu8; 4];
        audio.fill_mic_urb_pcm(&mut mic);
        assert_eq!(mic, [0, 0, 0, 0]);
        assert_eq!(audio.mic_buffered_bytes(), 0);
    }
}
