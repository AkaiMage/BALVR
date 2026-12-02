#[cfg(windows)]
mod windows;

pub mod usb_headset;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(windows)]
pub use crate::windows::*;

use balvr_common::{
    ConnectionError, ToAny,
    anyhow::{self, Context, Result, bail},
    info,
    parking_lot::Mutex,
};
use balvr_session::{AudioBufferingConfig, CustomAudioDeviceConfig, MicrophoneDevicesConfig};
use balvr_sockets::{StreamReceiver, StreamSender};
use cpal::{
    BufferSize, Host, Sample, SampleFormat, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rodio::{OutputStreamBuilder, Source};
use std::{
    collections::VecDeque,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

pub use cpal::Device;

fn device_from_custom_config(
    host: &Host,
    config: &CustomAudioDeviceConfig,
    is_output: bool,
) -> Result<Device> {
    let mut devices = if is_output {
        host.output_devices()?
    } else {
        host.input_devices()?
    };

    Ok(match config {
        CustomAudioDeviceConfig::NameSubstring(name_substring) => devices
            .find(|d| {
                d.name()
                    .map(|name| name.to_lowercase().contains(&name_substring.to_lowercase()))
                    .unwrap_or(false)
            })
            .with_context(|| {
                format!("Cannot find audio device which name contains \"{name_substring}\"")
            })?,
        CustomAudioDeviceConfig::Index(index) => devices
            .nth(*index)
            .with_context(|| format!("Cannot find audio device at index {index}"))?,
    })
}

pub fn new_output(config: Option<&CustomAudioDeviceConfig>) -> Result<Device> {
    let host = cpal::default_host();

    let device = match config {
        None => host
            .default_output_device()
            .context("No output audio device found")?,
        Some(config) => device_from_custom_config(&host, config, true)?,
    };

    Ok(device)
}

pub fn new_input(config: Option<CustomAudioDeviceConfig>) -> Result<Device> {
    let host = cpal::default_host();

    let device = match config {
        None => host
            .default_input_device()
            .context("No input audio device found")?,
        Some(config) => device_from_custom_config(&host, &config, false)?,
    };

    Ok(device)
}

// returns (sink, source)
pub fn new_virtual_microphone_pair(config: MicrophoneDevicesConfig) -> Result<(Device, Device)> {
    // No-op on Windows (this is windows specific code)
    let host = cpal::default_host();

    let (sink_name, source_name) = match config {
        MicrophoneDevicesConfig::Automatic => {
            // NOTE: This will iterate over all devices for every option it tries, if the audio
            // code is slow, change that first
            return [
                MicrophoneDevicesConfig::SteamStreamingMicrophone,
                MicrophoneDevicesConfig::VAC,
                MicrophoneDevicesConfig::VBCable,
                MicrophoneDevicesConfig::VoiceMeeter,
                MicrophoneDevicesConfig::VoiceMeeterAux,
                MicrophoneDevicesConfig::VoiceMeeterVaio3,
            ]
            .into_iter()
            .find_map(|cable_type| new_virtual_microphone_pair(cable_type).ok())
            .context("No microphones found");
        }

        MicrophoneDevicesConfig::SteamStreamingMicrophone => (
            "Speakers (Steam Streaming Microphone)",
            "Microphone (Steam Streaming Microphone)",
        ),
        MicrophoneDevicesConfig::VAC => ("Line 1", "Line 1"),
        MicrophoneDevicesConfig::VBCable => ("CABLE Input", "CABLE Output"),
        MicrophoneDevicesConfig::VoiceMeeter => ("VoiceMeeter Input", "VoiceMeeter Output"),
        MicrophoneDevicesConfig::VoiceMeeterAux => {
            ("VoiceMeeter Aux Input", "VoiceMeeter Aux Output")
        }
        MicrophoneDevicesConfig::VoiceMeeterVaio3 => {
            ("VoiceMeeter VAIO3 Input", "VoiceMeeter VAIO3 Output")
        }

        MicrophoneDevicesConfig::Custom { sink, source } => {
            return Ok((
                device_from_custom_config(&host, &sink, true)?,
                device_from_custom_config(&host, &source, false)?,
            ));
        }
    };

    let sink = host
            .output_devices()?
            .find(|d| d.name().unwrap_or_default().contains(sink_name))
            .context("Virtual Audio Cable, VB-CABLE or VoiceMeeter not found. Please install or reinstall one")?;

    let source = host
        .input_devices()?
        .find(|d| d.name().unwrap_or_default().contains(source_name))
        .context("Matching output microphone not found. Did you rename it?")?;

    Ok((sink, source))
}

pub fn input_sample_rate(dev: &Device) -> Result<u32> {
    let config = dev
        .default_input_config()
        // On Windows, loopback devices are not recognized as input devices. Use output config.
        .or_else(|_| dev.default_output_config())?;

    Ok(config.sample_rate().0)
}

pub enum AudioRecordState {
    Recording,
    ShouldStop,
    Err(anyhow::Error),
}

pub enum AudioChannel {
    FrontLeft,
    FrontRight,
    Center,
    SurroundLeft,
    SurroundRight,
    BackLeft,
    BackRight,
    Top,
    HighFrontLeft,
    HighFrontRight,
    HighFrontCenter,
    HighBackLeft,
    HighBackRight,
    LowFrequency,
}

fn downmix_gains(in_channels: u16) -> &'static [[f32; 2]] {
    const GAINS_2: &[[f32; 2]] = &[[1.0, 0.0], [0.0, 1.0]];
    const GAINS_3: &[[f32; 2]] = &[[1.0, 0.0], [0.0, 1.0], [0.0, 0.0]];
    const GAINS_4: &[[f32; 2]] = &[[1.0, 0.0], [0.0, 1.0], [0.707, 0.0], [0.0, 0.707]];
    const GAINS_6: &[[f32; 2]] = &[
        [1.0, 0.0],
        [0.0, 1.0],
        [0.707, 0.707],
        [0.0, 0.0],
        [0.707, 0.0],
        [0.0, 0.707],
    ];
    const GAINS_8: &[[f32; 2]] = &[
        [1.0, 0.0],
        [0.0, 1.0],
        [0.707, 0.707],
        [0.0, 0.0],
        [0.707, 0.0],
        [0.0, 0.707],
        [0.707, 0.0],
        [0.0, 0.707],
    ];
    match in_channels {
        2 => GAINS_2,
        3 => GAINS_3,
        4 => GAINS_4,
        6 => GAINS_6,
        8 => GAINS_8,
        _ => unreachable!("Invalid input channel count"),
    }
}

fn downmix_f32_into(samples: &[f32], in_channels: u16, out_channels: u16, out: &mut Vec<u8>) {
    out.clear();
    if in_channels == out_channels {
        out.reserve(samples.len() * 2);
        for &s in samples {
            out.extend_from_slice(&s.to_sample::<i16>().to_ne_bytes());
        }
    } else if in_channels == 1 && out_channels == 2 {
        out.reserve(samples.len() * 4);
        for &s in samples {
            let b = s.to_sample::<i16>().to_ne_bytes();
            out.extend_from_slice(&[b[0], b[1], b[0], b[1]]);
        }
    } else {
        let gains = downmix_gains(in_channels);
        let in_ch = in_channels as usize;
        out.reserve(samples.len() / in_ch * out_channels as usize * 2);
        if out_channels == 1 {
            for frame in samples.chunks_exact(in_ch) {
                let mut left = 0.0f32;
                let mut right = 0.0f32;
                for (&val, &[l, r]) in frame.iter().zip(gains) {
                    left += val * l;
                    right += val * r;
                }
                out.extend_from_slice(&((left + right) * 0.5).to_sample::<i16>().to_ne_bytes());
            }
        } else {
            for frame in samples.chunks_exact(in_ch) {
                let mut left = 0.0f32;
                let mut right = 0.0f32;
                for (&val, &[l, r]) in frame.iter().zip(gains) {
                    left += val * l;
                    right += val * r;
                }
                out.extend_from_slice(&left.to_sample::<i16>().to_ne_bytes());
                out.extend_from_slice(&right.to_sample::<i16>().to_ne_bytes());
            }
        }
    }
}

fn downmix_audio_into(data: &[u8], in_channels: u16, out_channels: u16, out: &mut Vec<u8>) {
    out.clear();
    if in_channels == out_channels {
        out.extend_from_slice(data);
    } else if in_channels == 1 && out_channels == 2 {
        out.reserve(data.len() * 2);
        for c in data.chunks_exact(2) {
            out.extend_from_slice(&[c[0], c[1], c[0], c[1]]);
        }
    } else {
        let gains = downmix_gains(in_channels);
        let frame_bytes = in_channels as usize * 2;
        out.reserve(data.len() / frame_bytes * out_channels as usize * 2);
        if out_channels == 1 {
            for frame in data.chunks_exact(frame_bytes) {
                let mut left = 0.0f32;
                let mut right = 0.0f32;
                for (i, &[l, r]) in gains.iter().enumerate() {
                    let val =
                        i16::from_ne_bytes([frame[i * 2], frame[i * 2 + 1]]).to_sample::<f32>();
                    left += val * l;
                    right += val * r;
                }
                out.extend_from_slice(&((left + right) * 0.5).to_sample::<i16>().to_ne_bytes());
            }
        } else {
            for frame in data.chunks_exact(frame_bytes) {
                let mut left = 0.0f32;
                let mut right = 0.0f32;
                for (i, &[l, r]) in gains.iter().enumerate() {
                    let val =
                        i16::from_ne_bytes([frame[i * 2], frame[i * 2 + 1]]).to_sample::<f32>();
                    left += val * l;
                    right += val * r;
                }
                out.extend_from_slice(&left.to_sample::<i16>().to_ne_bytes());
                out.extend_from_slice(&right.to_sample::<i16>().to_ne_bytes());
            }
        }
    }
}

/// Captured batches waiting for the send thread: about a third of a second at 10 ms each. Past
/// that the send thread is stuck and new batches are dropped.
const AUDIO_SEND_QUEUE: usize = 32;

#[allow(unused_variables)]
pub fn record_audio_blocking(
    is_running: Arc<dyn Fn() -> bool + Send + Sync>,
    mut sender: StreamSender<()>,
    device: &Device,
    channels_count: u16,
    mute: bool,
) -> Result<()> {
    let config = device
        .default_input_config()
        // On Windows, loopback devices are not recognized as input devices. Use output config.
        .or_else(|_| device.default_output_config())?;

    if config.channels() > 8 {
        bail!(
            "Audio devices with more than 8 channels are not supported. {}",
            "Please turn off surround audio."
        );
    } else if config.channels() == 5 || config.channels() == 7 {
        bail!(
            "Audio devices with {} channels are not supported.",
            config.channels()
        );
    }

    let stream_config = StreamConfig {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        buffer_size: BufferSize::Default,
    };

    let sample_format = config.sample_format();
    if !matches!(
        sample_format,
        SampleFormat::I16 | SampleFormat::I32 | SampleFormat::U16 | SampleFormat::F32
    ) {
        bail!("Audio sample format {sample_format:?} is not supported.");
    }
    let in_channels = config.channels();

    let state = Arc::new(Mutex::new(AudioRecordState::Recording));

    // The capture callback only queues each batch. A dedicated thread sends it, so a socket busy
    // with video never stalls capture and loses samples at the source. A matching recycle channel
    // keeps the real-time capture callback allocation-free in steady state.
    let (batches, batch_receiver) = mpsc::sync_channel::<Vec<u8>>(AUDIO_SEND_QUEUE);
    let (recycle_sender, recycle_receiver) = mpsc::sync_channel::<Vec<u8>>(AUDIO_SEND_QUEUE + 2);
    for _ in 0..AUDIO_SEND_QUEUE {
        let _ = recycle_sender.try_send(Vec::with_capacity(4096));
    }

    thread::scope(|scope| {
        scope.spawn({
            let recycle_sender = recycle_sender.clone();
            move || {
                #[cfg(windows)]
                let _priority = crate::windows::raise_audio_thread_priority();
                // Ends when the capture stream, which holds the other end, is dropped.
                while let Ok(data) = batch_receiver.recv() {
                    if let Err(e) = sender.send_header_with_payload(&(), &data) {
                        balvr_common::debug!("Failed to send audio batch: {e}");
                    }
                    let _ = recycle_sender.try_send(data);
                }
            }
        });

        let stream = device.build_input_stream_raw(
            &stream_config,
            sample_format,
            {
                let state = Arc::clone(&state);
                let is_running = Arc::clone(&is_running);
                // Reused across callbacks to avoid allocating on the real-time audio thread.
                let mut pcm = Vec::<u8>::with_capacity(8192);
                move |data, _| {
                    if !is_running() {
                        let mut guard = state.lock();
                        if matches!(*guard, AudioRecordState::Recording) {
                            *guard = AudioRecordState::ShouldStop;
                        }
                        return;
                    }
                    let mut out = match recycle_receiver.try_recv() {
                        Ok(buf) => buf,
                        Err(_) => return,
                    };

                    if sample_format == SampleFormat::F32 {
                        downmix_f32_into(
                            data.as_slice::<f32>().unwrap_or_default(),
                            in_channels,
                            channels_count,
                            &mut out,
                        );
                    } else if in_channels == channels_count {
                        out.clear();
                        match sample_format {
                            SampleFormat::I16 => {
                                let samples = data.as_slice::<i16>().unwrap_or_default();
                                out.reserve(samples.len() * 2);
                                for s in samples {
                                    out.extend_from_slice(&s.to_ne_bytes());
                                }
                            }
                            SampleFormat::I32 => {
                                let samples = data.as_slice::<i32>().unwrap_or_default();
                                out.reserve(samples.len() * 2);
                                for s in samples {
                                    out.extend_from_slice(&s.to_sample::<i16>().to_ne_bytes());
                                }
                            }
                            SampleFormat::U16 => {
                                let samples = data.as_slice::<u16>().unwrap_or_default();
                                out.reserve(samples.len() * 2);
                                for s in samples {
                                    out.extend_from_slice(&s.to_sample::<i16>().to_ne_bytes());
                                }
                            }
                            _ => (),
                        }
                    } else {
                        pcm.clear();
                        match sample_format {
                            SampleFormat::I16 => {
                                for s in data.as_slice::<i16>().unwrap_or_default() {
                                    pcm.extend_from_slice(&s.to_ne_bytes());
                                }
                            }
                            SampleFormat::I32 => {
                                for s in data.as_slice::<i32>().unwrap_or_default() {
                                    pcm.extend_from_slice(&s.to_sample::<i16>().to_ne_bytes());
                                }
                            }
                            SampleFormat::U16 => {
                                for s in data.as_slice::<u16>().unwrap_or_default() {
                                    pcm.extend_from_slice(&s.to_sample::<i16>().to_ne_bytes());
                                }
                            }
                            _ => (),
                        }
                        downmix_audio_into(&pcm, in_channels, channels_count, &mut out);
                    }

                    if let Err(
                        mpsc::TrySendError::Full(buf) | mpsc::TrySendError::Disconnected(buf),
                    ) = batches.try_send(out)
                    {
                        let _ = recycle_sender.try_send(buf);
                    }
                }
            },
            {
                let state = Arc::clone(&state);
                move |e| *state.lock() = AudioRecordState::Err(e.into())
            },
            None,
        )?;

        // Only mute (and later unmute) a device the user had not already muted.
        #[cfg(windows)]
        let muted_by_us = mute
            && device.supports_output()
            && !crate::windows::is_windows_device_muted(device).unwrap_or(true)
            && crate::windows::set_mute_windows_device(device, true)
                .inspect_err(|e| balvr_common::warn!("Failed to mute audio device: {e}"))
                .is_ok();

        let mut res = stream.play().to_any();

        if res.is_ok() {
            while matches!(*state.lock(), AudioRecordState::Recording) && is_running() {
                thread::sleep(Duration::from_millis(500))
            }

            if let AudioRecordState::Err(e) =
                std::mem::replace(&mut *state.lock(), AudioRecordState::ShouldStop)
            {
                res = Err(e);
            }
        }

        #[cfg(windows)]
        if muted_by_us && let Err(e) = set_mute_windows_device(device, false) {
            balvr_common::warn!("Failed to unmute audio device: {e}");
        }

        res
    })
}

// Audio callback. Writes directly into `out` with zero heap allocations so real-time callbacks
// stay glitch-free even at tight low-latency buffer sizes. When this batch drains the buffer
// below one remaining batch, renders a smooth fade-out inside `out`.
#[inline]
pub fn fill_next_frame_batch(
    sample_buffer: &mut VecDeque<f32>,
    channels_count: usize,
    out: &mut [f32],
) {
    if channels_count == 0 {
        out.fill(0.0);
        return;
    }
    let batch_frames_count = out.len() / channels_count;
    let needed_samples = batch_frames_count * channels_count;
    if needed_samples == 0 {
        out.fill(0.0);
        return;
    }

    if sample_buffer.len() >= needed_samples {
        let (first, second) = sample_buffer.as_slices();
        let take_first = first.len().min(needed_samples);
        out[..take_first].copy_from_slice(&first[..take_first]);
        let rem = needed_samples - take_first;
        if rem > 0 {
            out[take_first..needed_samples].copy_from_slice(&second[..rem]);
        }
        drop(sample_buffer.drain(..needed_samples));
        out[needed_samples..].fill(0.0);

        if sample_buffer.len() < needed_samples {
            // Render fade-out. It is completely contained in the current batch.
            for f in 0..batch_frames_count {
                let volume = 1. - f as f32 / batch_frames_count as f32;
                for c in 0..channels_count {
                    out[f * channels_count + c] *= volume;
                }
            }
        }
        // fade-ins and cross-fades are rendered in the receive loop directly inside sample_buffer.
    } else {
        out.fill(0.0);
    }
}

#[inline]
pub fn get_next_frame_batch(
    sample_buffer: &mut VecDeque<f32>,
    channels_count: usize,
    batch_frames_count: usize,
) -> Vec<f32> {
    let mut batch = vec![0.0; batch_frames_count * channels_count];
    fill_next_frame_batch(sample_buffer, channels_count, &mut batch);
    batch
}

// The receive loop is resposible for ensuring smooth transitions in case of disruptions (buffer
// underflow, overflow, packet loss). In case the computation takes too much time, the audio
// callback will gracefully handle an interruption, and the callback timing and sound wave
// continuity will not be affected.
pub fn receive_samples_loop(
    is_running: impl Fn() -> bool,
    receiver: &mut StreamReceiver<()>,
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    channels_count: usize,
    batch_frames_count: usize,
    average_buffer_frames_count: usize,
) -> Result<()> {
    #[derive(Clone, Copy)]
    enum PlaybackBufferState {
        Streaming,
        Recovering { has_crossfade_tail: bool },
    }

    // The overflow cross-fade below needs at least one batch left in the buffer after draining.
    let average_buffer_frames_count = average_buffer_frames_count.max(batch_frames_count);
    let batch_samples = batch_frames_count * channels_count;
    let mut new_samples = Vec::with_capacity(batch_samples * 2);
    let mut recovery_sample_buffer =
        Vec::with_capacity((average_buffer_frames_count + batch_frames_count * 2) * channels_count);
    let mut overflow_fade_scratch = Vec::with_capacity(batch_samples);
    let mut playback_state = PlaybackBufferState::Recovering {
        has_crossfade_tail: false,
    };

    while is_running() {
        let data = match receiver.recv(Duration::from_millis(500)) {
            Ok(data) => data,
            Err(ConnectionError::TryAgain(_)) => continue,
            // StreamReceiver::recv only returns Other when StreamSocket drops its channel at
            // stream teardown, which can race ahead of the caller's is_running() state update.
            Err(ConnectionError::Other(_)) => return Ok(()),
        };
        let (_, packet) = data.get()?;

        new_samples.clear();
        new_samples.extend(
            packet
                .chunks_exact(2)
                .map(|c| i16::from_ne_bytes([c[0], c[1]]).to_sample::<f32>()),
        );

        let had_packet_loss = data.had_packet_loss();
        let mut logged_recovered = false;
        let mut overflow_size = None;

        {
            let mut sample_buffer_ref = sample_buffer.lock();

            if had_packet_loss {
                let has_crossfade_tail =
                    if sample_buffer_ref.len() / channels_count < batch_frames_count {
                        sample_buffer_ref.clear();
                        false
                    } else {
                        // Keep one batch as a cross-fade tail, clear remaining samples.
                        sample_buffer_ref.drain(batch_samples..);
                        true
                    };
                recovery_sample_buffer.clear();
                playback_state = PlaybackBufferState::Recovering { has_crossfade_tail };
            } else if sample_buffer_ref.len() / channels_count < batch_frames_count {
                if matches!(playback_state, PlaybackBufferState::Streaming) {
                    recovery_sample_buffer.clear();
                }
                recovery_sample_buffer.extend(sample_buffer_ref.drain(..));
                playback_state = PlaybackBufferState::Recovering {
                    has_crossfade_tail: false,
                };
            }

            match playback_state {
                PlaybackBufferState::Recovering { has_crossfade_tail } => {
                    recovery_sample_buffer.extend_from_slice(&new_samples);

                    if recovery_sample_buffer.len() / channels_count
                        > average_buffer_frames_count + batch_frames_count
                    {
                        // Fade-in
                        for f in 0..batch_frames_count {
                            let volume = f as f32 / batch_frames_count as f32;
                            for c in 0..channels_count {
                                recovery_sample_buffer[f * channels_count + c] *= volume;
                            }
                        }

                        if has_crossfade_tail
                            && sample_buffer_ref.len() / channels_count == batch_frames_count
                        {
                            // Add a fade-out to make a cross-fade.
                            for f in 0..batch_frames_count {
                                let volume = 1. - f as f32 / batch_frames_count as f32;
                                for c in 0..channels_count {
                                    recovery_sample_buffer[f * channels_count + c] +=
                                        sample_buffer_ref[f * channels_count + c] * volume;
                                }
                            }

                            sample_buffer_ref.clear();
                        }

                        sample_buffer_ref.extend(recovery_sample_buffer.drain(..));
                        playback_state = PlaybackBufferState::Streaming;
                        logged_recovered = true;
                    }
                }
                PlaybackBufferState::Streaming => {
                    sample_buffer_ref.extend(new_samples.iter().copied());
                }
            }

            // todo: use smarter policy with EventTiming
            let buffer_frames_size = sample_buffer_ref.len() / channels_count;
            if buffer_frames_size > 2 * average_buffer_frames_count + batch_frames_count {
                overflow_size = Some(buffer_frames_size);

                // Only the first batch of drained samples is needed for the cross-fade.
                let drain_samples =
                    (buffer_frames_size - average_buffer_frames_count) * channels_count;
                overflow_fade_scratch.clear();
                let copy_count = batch_samples.min(drain_samples);
                let (first, second) = sample_buffer_ref.as_slices();
                let take_first = first.len().min(copy_count);
                overflow_fade_scratch.extend_from_slice(&first[..take_first]);
                if take_first < copy_count {
                    overflow_fade_scratch.extend_from_slice(&second[..copy_count - take_first]);
                }
                drop(sample_buffer_ref.drain(0..drain_samples));

                // Render a cross-fade.
                for f in 0..batch_frames_count {
                    let volume = f as f32 / batch_frames_count as f32;
                    for c in 0..channels_count {
                        let index = f * channels_count + c;
                        sample_buffer_ref[index] = sample_buffer_ref[index]
                            .mul_add(volume, overflow_fade_scratch[index] * (1. - volume));
                    }
                }
            }
        }

        // Log outside the real-time audio mutex to prevent priority inversion / logcat stalls.
        if had_packet_loss {
            info!("Audio packet loss!");
        }
        if logged_recovered {
            info!("Audio recovered");
        }
        if let Some(buffer_frames_size) = overflow_size {
            info!("Audio buffer overflow! size: {buffer_frames_size}");
        }
    }

    Ok(())
}

struct StreamingSource {
    sample_buffer: Arc<Mutex<VecDeque<f32>>>,
    current_batch: Vec<f32>,
    current_batch_cursor: usize,
    channels_count: usize,
    sample_rate: u32,
}

impl Source for StreamingSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels_count as _
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<std::time::Duration> {
        None
    }
}

impl Iterator for StreamingSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if self.current_batch_cursor == 0 {
            fill_next_frame_batch(
                &mut self.sample_buffer.lock(),
                self.channels_count,
                &mut self.current_batch,
            );
        }

        let sample = self.current_batch[self.current_batch_cursor];

        self.current_batch_cursor += 1;
        if self.current_batch_cursor >= self.current_batch.len() {
            self.current_batch_cursor = 0;
        }

        Some(sample)
    }
}

pub fn play_audio_loop(
    is_running: impl Fn() -> bool,
    device: &Device,
    channels_count: u16,
    sample_rate: u32,
    config: AudioBufferingConfig,
    receiver: &mut StreamReceiver<()>,
) -> Result<()> {
    // Size of a chunk of frames. It corresponds to the duration if a fade-in/out in frames.
    let batch_frames_count = (sample_rate as usize * config.batch_ms as usize / 1000).max(1);

    // Average buffer size in frames
    let average_buffer_frames_count = (sample_rate as usize * config.average_buffering_ms as usize
        / 1000)
        .max(batch_frames_count);

    let initial_cap =
        (2 * average_buffer_frames_count + batch_frames_count * 4) * channels_count as usize;
    let sample_buffer = Arc::new(Mutex::new(VecDeque::with_capacity(initial_cap)));

    let stream = OutputStreamBuilder::from_device(device.clone())?.open_stream()?;

    stream.mixer().add(StreamingSource {
        sample_buffer: Arc::clone(&sample_buffer),
        current_batch: vec![0.0; batch_frames_count * channels_count as usize],
        current_batch_cursor: 0,
        channels_count: channels_count as _,
        sample_rate,
    });

    receive_samples_loop(
        is_running,
        receiver,
        sample_buffer,
        channels_count as _,
        batch_frames_count,
        average_buffer_frames_count,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_next_frame_batch_handles_steady_fadeout_and_underrun() {
        let mut buf: VecDeque<f32> = vec![1.0; 16].into(); // 8 stereo frames
        let mut out = [99.0f32; 8]; // 4 stereo frames

        // First batch leaves 4 frames remaining -> steady playback (no fade-out).
        fill_next_frame_batch(&mut buf, 2, &mut out);
        assert_eq!(out, [1.0; 8]);
        assert_eq!(buf.len(), 8);

        // Second batch drains to 0 remaining -> fades out linearly across the 4 frames.
        fill_next_frame_batch(&mut buf, 2, &mut out);
        assert_eq!(out, [1.0, 1.0, 0.75, 0.75, 0.5, 0.5, 0.25, 0.25]);
        assert!(buf.is_empty());

        // Third batch underflows -> zero-filled cleanly.
        fill_next_frame_batch(&mut buf, 2, &mut out);
        assert_eq!(out, [0.0; 8]);
    }

    #[test]
    fn fill_next_frame_batch_handles_wrapped_ring_buffer() {
        let mut buf: VecDeque<f32> = VecDeque::with_capacity(16);
        buf.extend((0..12).map(|i| i as f32));
        // Drain from front then push to back so `as_slices()` spans two non-empty slices.
        drop(buf.drain(..6));
        for i in 12..22 {
            buf.push_back(i as f32);
        }
        assert!(!buf.as_slices().1.is_empty());

        let mut out = [0.0f32; 8];
        fill_next_frame_batch(&mut buf, 2, &mut out);
        assert_eq!(out, [6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0]);
        assert_eq!(buf.len(), 8);
    }
}
