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

#[derive(Clone, Copy)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channel_count: u32,
}

struct Terminate;

// fixme: Opening pavucontrol while audio is actively streaming
//  will cause audio cut out for short time,
//  possibly related to fast state changes caused by pavucontrol
pub fn audio_loop(
    is_running: impl Fn() -> bool,
    sender: StreamSender<()>,
    speaker_info: Option<AudioInfo>,
    receiver: &mut StreamReceiver<()>,
    mic_info: Option<(AudioInfo, AudioBufferingConfig)>,
) {
    let sample_queue = Arc::new(Mutex::new(VecDeque::new()));
    let mic_streaming = Arc::new(AtomicBool::new(false));

    let (pw_sender, pw_receiver) = pipewire::channel::channel();

    // Stall pipewire startup until we're actually streaming to not cause latency by packet buildup
    if !is_running() {
        return;
    }

    let pw_thread = thread::spawn({
        let sample_queue = sample_queue.clone();
        let mic_streaming = Arc::clone(&mic_streaming);
        let mic_info = mic_info.as_ref().map(|(info, _)| *info);

        move || {
            if let Err(e) = pw_main_loop(
                pw_receiver,
                sender,
                speaker_info,
                sample_queue,
                mic_info,
                mic_streaming,
            ) {
                error!("Unhandled pipewire audio device error, please report it on GitHub: {e}");
            }
            debug!("Pipewire audio loop exiting");
        }
    });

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

    if pw_sender.send(Terminate).is_err() {
        error!(
            "Couldn't send pipewire termination signal, deinitializing forcefully.
                Restart the VR app to reinitialize the audio device."
        );

        unsafe { pipewire::deinit() };
    }

    pw_thread.join().ok();
}

fn pw_main_loop(
    pw_receiver: Receiver<Terminate>,
    audio_sender: StreamSender<()>,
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

    let speaker = if let Some(info) = speaker_info {
        debug!("Creating pw output audio stream");
        Some(create_speaker_stream(
            &pw_core,
            audio_sender,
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

    // Drop the speaker stream & listener before joining the sender thread so batch_tx closes.
    if let Some((stream, listener, send_thread)) = speaker {
        drop(listener);
        drop(stream);
        if let Some(h) = send_thread {
            let _ = h.join();
        }
    }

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
    mut sender: StreamSender<()>,
    sample_rate: u32,
    channel_count: u32,
) -> Result<(StreamRc, StreamListener<f32>, Option<thread::JoinHandle<()>>), pipewire::Error> {
    let latency_prop = format!("{}/{}", (sample_rate / 100).max(64), sample_rate);
    let stream = StreamRc::new(
        pw_core.clone(),
        "balvr-audio",
        properties::properties! {
            *keys::NODE_NAME => "BALVR Audio",
            *keys::MEDIA_NAME => "balvr-audio",
            *keys::MEDIA_TYPE => "Audio",
            *keys::MEDIA_CATEGORY => "Capture",
            *keys::MEDIA_CLASS => "Audio/Sink",
            *keys::MEDIA_ROLE => "Game",
            *keys::NODE_LATENCY => latency_prop,
        },
    )?;

    // Decouple network sends from PipeWire's real-time audio callback (matching Windows
    // record_audio_blocking): a busy video socket must never stall PipeWire capture.
    const AUDIO_QUEUE_CAP: usize = 8;
    let (batch_tx, batch_rx) = mpsc::sync_channel::<Vec<u8>>(AUDIO_QUEUE_CAP);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(AUDIO_QUEUE_CAP + 2);
    for _ in 0..AUDIO_QUEUE_CAP + 2 {
        let _ = recycle_tx.try_send(Vec::with_capacity(4096));
    }

    let send_thread = thread::Builder::new()
        .name("balvr-pw-audio-tx".into())
        .spawn(move || {
            while let Ok(buf) = batch_rx.recv() {
                let _ = sender.send_header_with_payload(&(), &buf);
                let _ = recycle_tx.try_send(buf);
            }
        })
        .ok();

    let listener: StreamListener<f32> = stream
        .add_local_listener()
        .process(move |stream, _| {
            if let Some(mut pw_buf) = stream.dequeue_buffer()
                && let Some(pw_data) = pw_buf.datas_mut().first_mut()
            {
                let chunk = pw_data.chunk();
                let offset = chunk.offset() as usize;
                let size = chunk.size() as usize;

                if let Some(data) = pw_data.data()
                    && size >= 4
                    && offset + size <= data.len()
                {
                    let bytes = &data[offset..offset + size];
                    let mut out = recycle_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(size / 2));
                    out.clear();
                    out.reserve(bytes.len() / 2);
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
                        out.extend_from_slice(&i.to_le_bytes());
                    }
                    if !out.is_empty() {
                        let _ = batch_tx.try_send(out);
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
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut [Pod::from_bytes(&audio_info_to_vec(audio_info)).unwrap()],
    )?;

    Ok((stream, listener, send_thread))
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
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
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
