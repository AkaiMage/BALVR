use balvr_common::{ConnectionError, anyhow::Result, debug, error, parking_lot::Mutex};
use balvr_session::AudioBufferingConfig;
use balvr_sockets::{StreamReceiver, StreamSender};

use std::os::unix::fs::FileTypeExt;
use std::{
    collections::VecDeque,
    fs, io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, sleep},
    time::Duration,
};

use pipewire::{
    channel::Receiver,
    context::ContextRc,
    core::CoreRc,
    keys,
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::audio::{AudioFormat, AudioInfoRaw},
        pod::{self, Pod, Value, serialize::PodSerializer},
        utils::Direction,
    },
    stream::{StreamFlags, StreamListener, StreamRc, StreamState},
};

pub fn try_load_pipewire() -> Result<()> {
    if let Err(e) = probe_pipewire() {
        if !matches!(e, pipewire::Error::CreationFailed) {
            return Err(e.into());
        }
        error!("Could not initialize PipeWire.");

        let is_under_flatpak = std::env::var("FLATPAK_ID").is_ok();
        let is_pw_socket_available =
            std::env::var("XDG_RUNTIME_DIR").is_ok_and(|xdg_runtime_dir| {
                let pw_socket_path = Path::new(&xdg_runtime_dir).join("pipewire-0");
                fs::metadata(&pw_socket_path).is_ok_and(|m| m.file_type().is_socket())
            });

        if is_under_flatpak && !is_pw_socket_available {
            error!(
                "PipeWire socket not found inside Flatpak. Grant access to xdg-run/pipewire-0 for BALVR."
            );
        }
        error!("Make sure PipeWire is installed on your system, running and it's version is at least 0.3.49.
        To retry, please restart SteamVR with BALVR.");
    }
    Ok(())
}

fn probe_pipewire() -> Result<(), pipewire::Error> {
    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    context.connect(None)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channel_count: u32,
}

struct Terminate;

struct ActiveSpeakerTx {
    batch_tx: mpsc::SyncSender<Vec<u8>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
}

struct PersistentPwHost {
    speaker_info: Option<AudioInfo>,
    mic_info: Option<AudioInfo>,
    active_speaker_tx: Arc<Mutex<Option<ActiveSpeakerTx>>>,
    sample_queue: Arc<Mutex<VecDeque<f32>>>,
    mic_streaming: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    pw_sender: pipewire::channel::Sender<Terminate>,
    pw_thread: Option<thread::JoinHandle<()>>,
}

static PW_HOST: Mutex<Option<PersistentPwHost>> = Mutex::new(None);

fn acquire_pw_host(
    speaker_info: Option<AudioInfo>,
    mic_info: Option<AudioInfo>,
) -> (
    Arc<Mutex<Option<ActiveSpeakerTx>>>,
    Arc<Mutex<VecDeque<f32>>>,
    Arc<AtomicBool>,
) {
    let mut host_guard = PW_HOST.lock();
    if let Some(host) = host_guard.as_ref()
        && host.alive.load(Ordering::Acquire)
        && host.speaker_info == speaker_info
        && host.mic_info == mic_info
    {
        return (
            Arc::clone(&host.active_speaker_tx),
            Arc::clone(&host.sample_queue),
            Arc::clone(&host.mic_streaming),
        );
    }

    if let Some(mut old) = host_guard.take() {
        *old.active_speaker_tx.lock() = None;
        let _ = old.pw_sender.send(Terminate);
        if let Some(h) = old.pw_thread.take() {
            let _ = h.join();
        }
    }

    let active_speaker_tx: Arc<Mutex<Option<ActiveSpeakerTx>>> = Arc::new(Mutex::new(None));
    let sample_queue = Arc::new(Mutex::new(VecDeque::new()));
    let mic_streaming = Arc::new(AtomicBool::new(false));
    let alive = Arc::new(AtomicBool::new(true));
    let (pw_sender, pw_receiver) = pipewire::channel::channel();

    let pw_thread = thread::spawn({
        let active_speaker_tx = Arc::clone(&active_speaker_tx);
        let sample_queue = Arc::clone(&sample_queue);
        let mic_streaming = Arc::clone(&mic_streaming);
        let alive = Arc::clone(&alive);

        move || {
            if let Err(e) = pw_main_loop(
                pw_receiver,
                active_speaker_tx,
                speaker_info,
                sample_queue,
                mic_info,
                mic_streaming,
            ) {
                error!("Unhandled pipewire audio device error, please report it on GitHub: {e}");
            }
            alive.store(false, Ordering::Release);
            debug!("Pipewire audio loop exiting");
        }
    });

    *host_guard = Some(PersistentPwHost {
        speaker_info,
        mic_info,
        active_speaker_tx: Arc::clone(&active_speaker_tx),
        sample_queue: Arc::clone(&sample_queue),
        mic_streaming: Arc::clone(&mic_streaming),
        alive,
        pw_sender,
        pw_thread: Some(pw_thread),
    });

    (active_speaker_tx, sample_queue, mic_streaming)
}

// Persistent PipeWire virtual devices stay registered across wireless<->wired switches and
// reconnects so WirePlumber and Wine/Proton games never lose routing to BALVR Audio / Mic.
pub fn audio_loop(
    is_running: impl Fn() -> bool,
    mut sender: StreamSender<()>,
    speaker_info: Option<AudioInfo>,
    receiver: &mut StreamReceiver<()>,
    mic_info: Option<(AudioInfo, AudioBufferingConfig)>,
) {
    // Stall pipewire startup until we're actually streaming to not cause latency by packet buildup
    if !is_running() {
        return;
    }

    let mic_audio_info = mic_info.as_ref().map(|(info, _)| *info);
    let (active_speaker_tx, sample_queue, mic_streaming) =
        acquire_pw_host(speaker_info, mic_audio_info);

    sample_queue.lock().clear();

    // Decouple network sends from PipeWire's real-time audio callback (matching Windows
    // record_audio_blocking): a busy video socket must never stall PipeWire capture.
    let send_thread = if speaker_info.is_some() {
        const AUDIO_QUEUE_CAP: usize = 32;
        let (batch_tx, batch_rx) = mpsc::sync_channel::<Vec<u8>>(AUDIO_QUEUE_CAP);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(AUDIO_QUEUE_CAP + 2);
        for _ in 0..AUDIO_QUEUE_CAP + 2 {
            let _ = recycle_tx.try_send(Vec::with_capacity(4096));
        }

        let handle = thread::Builder::new()
            .name("balvr-pw-audio-tx".into())
            .spawn(move || {
                while let Ok(buf) = batch_rx.recv() {
                    let _ = sender.send_header_with_payload(&(), &buf);
                    let _ = recycle_tx.try_send(buf);
                }
            })
            .ok();

        *active_speaker_tx.lock() = Some(ActiveSpeakerTx {
            batch_tx,
            recycle_rx,
        });
        handle
    } else {
        *active_speaker_tx.lock() = None;
        None
    };

    while is_running() {
        if let Some((mic_info, buffering)) = &mic_info {
            let rate = mic_info.sample_rate as usize;

            let batch_frames_count = rate * buffering.batch_ms as usize / 1000;
            let average_buffer_frames_count = rate * buffering.average_buffering_ms as usize / 1000;

            if let Err(e) = crate::receive_samples_loop(
                || is_running() && mic_streaming.load(Ordering::Relaxed),
                receiver,
                sample_queue.clone(),
                mic_info.channel_count as usize,
                batch_frames_count,
                average_buffer_frames_count,
            ) {
                error!("Receive samples loop encountered error {e:?}");
            }

            // if we end up here then no consumer is currently connected to the output
            // so discard audio packets to not cause a buildup
            if matches!(
                receiver.recv(Duration::from_millis(500)),
                Err(ConnectionError::Other(_))
            ) {
                break;
            }
        } else {
            sleep(Duration::from_millis(500));
        }
    }

    // Detach this session's socket sender and silence the mic queue while keeping the
    // PipeWire virtual devices alive for seamless wireless<->wired reconnects.
    *active_speaker_tx.lock() = None;
    if let Some(h) = send_thread {
        let _ = h.join();
    }
    sample_queue.lock().clear();
}

fn pw_main_loop(
    pw_receiver: Receiver<Terminate>,
    active_speaker_tx: Arc<Mutex<Option<ActiveSpeakerTx>>>,
    speaker_info: Option<AudioInfo>,
    sample_queue: Arc<Mutex<VecDeque<f32>>>,
    mic_info: Option<AudioInfo>,
    mic_streaming: Arc<AtomicBool>,
) -> Result<(), pipewire::Error> {
    debug!("Starting pipewire thread");
    let mainloop = MainLoopRc::new(None)?;

    let _receiver = pw_receiver.attach(mainloop.as_ref(), {
        let mainloop = mainloop.clone();
        move |_| mainloop.quit()
    });

    let context = ContextRc::new(&mainloop, None)?;
    let pw_core = context.connect_rc(None)?;

    let _speaker = if let Some(info) = speaker_info {
        debug!("Creating pw output audio stream");
        Some(create_speaker_stream(
            &pw_core,
            active_speaker_tx,
            info.sample_rate,
            info.channel_count,
        )?)
    } else {
        None
    };

    let _mic = if let Some(info) = mic_info {
        debug!("Creating pw microphone stream");
        Some(create_mic_stream(
            &pw_core,
            sample_queue,
            info.sample_rate,
            info.channel_count,
            mic_streaming,
        )?)
    } else {
        None
    };

    debug!("Running pipewire thread");
    mainloop.run();

    Ok(())
}

fn audio_info_to_vec(audio_info: AudioInfoRaw) -> Vec<u8> {
    PodSerializer::serialize(
        io::Cursor::new(Vec::new()),
        &Value::Object(pod::Object {
            type_: libspa_sys::SPA_TYPE_OBJECT_Format,
            id: libspa_sys::SPA_PARAM_EnumFormat,
            properties: audio_info.into(),
        }),
    )
    .unwrap()
    .0
    .into_inner()
}

fn create_speaker_stream(
    pw_core: &CoreRc,
    active_speaker_tx: Arc<Mutex<Option<ActiveSpeakerTx>>>,
    sample_rate: u32,
    channel_count: u32,
) -> Result<(StreamRc, StreamListener<f32>), pipewire::Error> {
    // Request ~5 ms latency (256 frames @ 48 kHz) to match wired `batch_ms = 5` and VRChat's
    // 256-sample PipeWire quantum without starving the headset's 20 ms wired jitter buffer.
    let target_quantum = if sample_rate == 48_000 {
        256
    } else {
        (sample_rate / 200).max(64)
    };
    let latency_prop = format!("{target_quantum}/{sample_rate}");
    let stream = StreamRc::new(
        pw_core.clone(),
        "balvr-audio",
        properties::properties! {
            *keys::NODE_NAME => "BALVR Audio",
            *keys::NODE_DESCRIPTION => "BALVR Audio",
            *keys::MEDIA_NAME => "balvr-audio",
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_CLASS => "Audio/Sink",
            *keys::MEDIA_ROLE => "Game",
            *keys::NODE_LATENCY => latency_prop,
        },
    )?;

    // Only coalesce runt chunks (< ~2 ms); forward normal ~5 ms quanta immediately so the
    // headset's 20 ms wired audio buffer stays smoothly fed without 10+ ms burst swings.
    let min_batch_bytes = ((sample_rate as usize / 500).max(64)) * (channel_count as usize) * 2;
    let mut pending = Vec::with_capacity(min_batch_bytes.max(4096));
    let mut spare: Option<Vec<u8>> = None;

    let listener: StreamListener<f32> = stream
        .add_local_listener()
        .process(move |stream, _| {
            if let Some(mut pw_buf) = stream.dequeue_buffer()
                && let Some(pw_data) = pw_buf.datas_mut().first_mut()
            {
                let Some(guard) = active_speaker_tx.try_lock() else {
                    return;
                };
                let Some(active) = guard.as_ref() else {
                    pending.clear();
                    return;
                };

                let chunk = pw_data.chunk();
                let offset = chunk.offset() as usize;
                let size = chunk.size() as usize;

                if let Some(data) = pw_data.data()
                    && size >= 4
                    && offset + size <= data.len()
                {
                    let bytes = &data[offset..offset + size];
                    // Convert PipeWire's native F32LE mix to S16LE with clean clamping (avoids
                    // harsh integer wrap/peaking when float mix exceeds +/-1.0).
                    for sample_bytes in bytes.chunks_exact(4) {
                        let s = f32::from_le_bytes([
                            sample_bytes[0],
                            sample_bytes[1],
                            sample_bytes[2],
                            sample_bytes[3],
                        ]);
                        let clamped = if s.is_finite() {
                            s.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                        let i = (clamped * 32767.0).round() as i16;
                        pending.extend_from_slice(&i.to_le_bytes());
                    }

                    if pending.len() >= min_batch_bytes {
                        let next_buf = spare
                            .take()
                            .or_else(|| active.recycle_rx.try_recv().ok())
                            .unwrap_or_else(|| Vec::with_capacity(min_batch_bytes.max(4096)));
                        let out = std::mem::replace(&mut pending, next_buf);
                        pending.clear();
                        if let Err(mpsc::TrySendError::Full(mut returned)) =
                            active.batch_tx.try_send(out)
                        {
                            returned.clear();
                            spare = Some(returned);
                        }
                    }
                }
            }
        })
        .register()?;

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(sample_rate);
    audio_info.set_channels(channel_count);

    stream.connect(
        Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut [Pod::from_bytes(&audio_info_to_vec(audio_info)).unwrap()],
    )?;

    Ok((stream, listener))
}

fn create_mic_stream(
    pw_core: &CoreRc,
    sample_queue: Arc<Mutex<VecDeque<f32>>>,
    sample_rate: u32,
    channel_count: u32,
    mic_streaming: Arc<AtomicBool>,
) -> Result<(StreamRc, StreamListener<f32>), pipewire::Error> {
    let latency_prop = format!("{}/{}", (sample_rate / 100).max(64), sample_rate);
    let stream = StreamRc::new(
        pw_core.clone(),
        "balvr-mic",
        properties::properties! {
            *keys::NODE_NAME => "BALVR Microphone",
            *keys::NODE_DESCRIPTION => "BALVR Microphone",
            *keys::MEDIA_NAME => "balvr-mic",
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Playback",
            *keys::MEDIA_CLASS => "Audio/Source",
            *keys::MEDIA_ROLE => "Communication",
            *keys::NODE_LATENCY => latency_prop,
        },
    )?;

    let chan_size = std::mem::size_of::<f32>();
    let listener: StreamListener<f32> = stream
        .add_local_listener()
        .state_changed(move |_, _, _, new_state| {
            mic_streaming.store(new_state == StreamState::Streaming, Ordering::Relaxed);
        })
        .process(move |stream, _| {
            fill_pw_buf(
                sample_queue.clone(),
                chan_size,
                channel_count as usize,
                stream,
            );
        })
        .register()?;

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(sample_rate);
    audio_info.set_channels(channel_count);

    stream.connect(
        Direction::Output,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut [Pod::from_bytes(&audio_info_to_vec(audio_info)).unwrap()],
    )?;

    Ok((stream, listener))
}

fn fill_pw_buf(
    sample_queue: Arc<Mutex<VecDeque<f32>>>,
    chan_size: usize,
    chan_count: usize,
    stream: &pipewire::stream::Stream,
) {
    if let Some(mut pw_buf) = stream.dequeue_buffer() {
        let requested = pw_buf.requested() as usize;

        if let Some(pw_data) = pw_buf.datas_mut().first_mut()
            && let Some(slice) = pw_data.data()
        {
            let target_samples = (requested * chan_count).min(slice.len() / chan_size);
            let copied = if let Some(mut samples) = sample_queue.try_lock() {
                let mut it = slice.chunks_exact_mut(chan_size).take(target_samples);
                let (front, back) = samples.as_slices();
                let copy_sample = |(chunk, sample): (&mut [u8], &f32)| {
                    chunk.copy_from_slice(&sample.to_le_bytes());
                };
                it.by_ref().zip(front).for_each(copy_sample);
                it.zip(back).for_each(copy_sample);
                let n = target_samples.min(samples.len());
                drop(samples.drain(..n));
                n
            } else {
                0
            };

            // Zero-fill any underrun tail so PipeWire gets a full silent quantum instead of a glitch.
            if copied < target_samples {
                slice[copied * chan_size..target_samples * chan_size].fill(0);
            }

            let chunk = pw_data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = (chan_size * chan_count) as _;
            *chunk.size_mut() = (target_samples * chan_size) as _;
        }
    }
}
