use balvr_audio::Device;
use balvr_common::{
    anyhow::{Result, bail},
    info,
    parking_lot::Mutex,
};
use balvr_session::AudioBufferingConfig;
use balvr_sockets::{StreamReceiver, StreamSender};
use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioError, AudioFormat, AudioInputPreset,
    AudioPerformanceMode, AudioSharingMode, AudioStreamBuilder,
};
use std::{
    collections::VecDeque,
    mem, slice,
    sync::{Arc, mpsc},
    time::Duration,
};

const INPUT_SAMPLES_MAX_BUFFER_COUNT: usize = 20;
const INPUT_RECV_TIMEOUT: Duration = Duration::from_millis(20);

#[allow(unused_variables)]
pub fn record_audio_blocking(
    is_running: Arc<dyn Fn() -> bool + Send + Sync>,
    mut sender: StreamSender<()>,
    device: &Device,
    channels_count: u16,
    mute: bool,
) -> Result<()> {
    assert_eq!(
        channels_count, 1,
        "This code only supports mono microphone input"
    );

    let sample_rate = balvr_audio::input_sample_rate(device)?;

    let error = Arc::new(Mutex::new(None::<AudioError>));

    let presets = [
        (AudioInputPreset::Unprocessed, "Unprocessed"),
        (AudioInputPreset::VoiceCommunication, "VoiceCommunication"),
    ];
    let mut opened = None;
    let mut last_err = None;
    for (preset, preset_name) in presets {
        let (samples_sender, samples_receiver) =
            mpsc::sync_channel::<Vec<u8>>(INPUT_SAMPLES_MAX_BUFFER_COUNT);
        let (recycle_sender, recycle_receiver) =
            mpsc::sync_channel::<Vec<u8>>(INPUT_SAMPLES_MAX_BUFFER_COUNT);
        for _ in 0..INPUT_SAMPLES_MAX_BUFFER_COUNT {
            let _ = recycle_sender.try_send(Vec::with_capacity(4096));
        }

        let recycle_sender_cb = recycle_sender.clone();
        let res = AudioStreamBuilder::new()?
            .direction(AudioDirection::Input)
            .channel_count(1)
            .sample_rate(sample_rate as _)
            .format(AudioFormat::PCM_I16)
            .input_preset(preset)
            .performance_mode(AudioPerformanceMode::LowLatency)
            .sharing_mode(AudioSharingMode::Shared)
            .data_callback(Box::new(move |_, data_ptr, frames_count| {
                if data_ptr.is_null() || frames_count <= 0 {
                    return AudioCallbackResult::Continue;
                }
                let buffer_size = frames_count as usize * mem::size_of::<i16>();
                let raw = unsafe { slice::from_raw_parts(data_ptr as *const u8, buffer_size) };
                let mut sample_buffer = match recycle_receiver.try_recv() {
                    Ok(mut buf) => {
                        buf.clear();
                        buf
                    }
                    Err(_) => return AudioCallbackResult::Continue,
                };
                sample_buffer.extend_from_slice(raw);

                // Never block the real-time callback: if the sender is full, return the buffer
                // to the recycle pool instead of dropping it (otherwise 20 drops exhaust the pool
                // and permanently silence the microphone).
                if let Err(mpsc::TrySendError::Full(buf) | mpsc::TrySendError::Disconnected(buf)) =
                    samples_sender.try_send(sample_buffer)
                {
                    let _ = recycle_sender_cb.try_send(buf);
                }

                AudioCallbackResult::Continue
            }))
            .error_callback({
                let error = Arc::clone(&error);
                Box::new(move |_, e| *error.lock() = Some(e.into()))
            })
            .open_stream();

        match res {
            Ok(stream) => {
                opened = Some((stream, samples_receiver, recycle_sender, preset_name));
                break;
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }
    let (stream, samples_receiver, recycle_sender, preset_name) = match opened {
        Some(v) => v,
        None => return Err(last_err.unwrap().into()),
    };

    // If configuration changed, the stream must be restarted
    if stream.channel_count() != 1
        || stream.sample_rate() != sample_rate as i32
        || stream.format() != AudioFormat::PCM_I16
    {
        bail!("Invalid audio configuration");
    }

    info!("AAudio input: preset={preset_name}, rate={sample_rate}Hz");
    stream.request_start()?;

    while is_running() && error.lock().is_none() {
        if let Ok(sample_buffer) = samples_receiver.recv_timeout(INPUT_RECV_TIMEOUT) {
            sender.send_header_with_payload(&(), &sample_buffer).ok();
            let _ = recycle_sender.try_send(sample_buffer);
        }
    }

    // Note: request_stop() is asynchronous, and must be called always, even on error
    stream.request_stop()?;

    if let Some(e) = *error.lock() {
        return Err(e.into());
    }

    Ok(())
}

#[allow(unused_variables)]
pub fn play_audio_loop(
    is_running: impl Fn() -> bool,
    device: &Device,
    channels_count: u16,
    sample_rate: u32,
    config: AudioBufferingConfig,
    receiver: &mut StreamReceiver<()>,
) -> Result<()> {
    assert_eq!(channels_count, 2, "This code only supports stereo output");

    // the client sends invalid sample rates sometimes, and we crash if we try and use one
    // (batch_frames_count ends up zero and the audio callback gets confused)
    if sample_rate < 8000 {
        bail!("Invalid audio sample rate");
    }

    let batch_frames_count = (sample_rate as usize * config.batch_ms as usize / 1000).max(1);
    let average_buffer_frames_count = (sample_rate as usize * config.average_buffering_ms as usize
        / 1000)
        .max(batch_frames_count);

    let initial_cap = (2 * average_buffer_frames_count + batch_frames_count * 4) * 2;
    let sample_buffer = Arc::new(Mutex::new(VecDeque::with_capacity(initial_cap)));
    let error = Arc::new(Mutex::new(None));

    let stream = AudioStreamBuilder::new()?
        .direction(AudioDirection::Output)
        .channel_count(2)
        .sample_rate(sample_rate as _)
        .format(AudioFormat::PCM_Float)
        .frames_per_data_callback(batch_frames_count as _)
        .performance_mode(AudioPerformanceMode::LowLatency)
        .sharing_mode(AudioSharingMode::Shared)
        .data_callback({
            let sample_buffer = Arc::clone(&sample_buffer);
            Box::new(move |_, data_ptr, frames_count| {
                // The frame count is checked after opening the stream; never panic across FFI
                // if the runtime still delivers a different size.
                let Ok(frames) = usize::try_from(frames_count) else {
                    return AudioCallbackResult::Continue;
                };
                if frames == 0 || data_ptr.is_null() {
                    return AudioCallbackResult::Continue;
                }

                let out_frames = unsafe {
                    // 2 channels
                    slice::from_raw_parts_mut(data_ptr as *mut f32, frames * 2)
                };
                balvr_audio::fill_next_frame_batch(&mut *sample_buffer.lock(), 2, out_frames);

                AudioCallbackResult::Continue
            })
        })
        .error_callback({
            let error = Arc::clone(&error);
            Box::new(move |_, e| *error.lock() = Some(e))
        })
        .open_stream()?;

    // If configuration changed, the stream must be restarted
    if stream.channel_count() != 2
        || stream.sample_rate() != sample_rate as i32
        || stream.format() != AudioFormat::PCM_Float
        || stream.frames_per_data_callback() != Some(batch_frames_count as _)
    {
        bail!("Invalid audio configuration");
    }

    // Tune AAudio's internal ring buffer down to ~2 hardware bursts (at least one callback batch)
    // to eliminate the default 4-8 burst AudioFlinger buffering overhead while staying glitch-free.
    let burst = stream.frames_per_burst().max(1);
    let capacity = stream.buffer_capacity_in_frames().max(burst);
    let target_buffer = (burst * 2).max(batch_frames_count as i32).min(capacity);
    let actual_buffer = stream
        .set_buffer_size_in_frames(target_buffer)
        .unwrap_or_else(|_| stream.buffer_size_in_frames());
    info!(
        "AAudio output: rate={sample_rate}Hz, batch={batch_frames_count}, burst={burst}, buffer={actual_buffer}/{capacity}"
    );

    stream.request_start()?;

    balvr_audio::receive_samples_loop(
        || is_running() && error.lock().is_none(),
        receiver,
        sample_buffer,
        2,
        batch_frames_count,
        average_buffer_frames_count,
    )
    .ok();

    // Note: request_stop() is asynchronous, and must be called always, even on error
    stream.request_stop()?;

    if let Some(e) = *error.lock() {
        return Err(e.into());
    }

    Ok(())
}
