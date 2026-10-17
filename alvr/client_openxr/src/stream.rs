use crate::{
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext, InteractionSourcesConfig},
};
use alvr_client_core::{
    ClientCoreContext, VideoFrameMetadata,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
};
use alvr_common::{
    AlvrFoveatedEncodingParams, DETACHED_CONTROLLER_LEFT_ID, DETACHED_CONTROLLER_RIGHT_ID,
    HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, Pose, RelaxedAtomic, ViewParams,
    anyhow::{Result, anyhow},
    error,
    glam::{UVec2, Vec2},
    parking_lot::RwLock,
};
use alvr_graphics::{GraphicsContext, StreamRenderer, StreamViewParams};
use alvr_packets::{ClientStreamConfig, RealTimeConfig, TrackingData};
use alvr_session::{
    ClientsideFoveationConfig, ClientsideFoveationMode, ClientsidePostProcessingConfig, CodecType,
    MediacodecProperty, PassthroughMode, UpscalingConfig,
};
use alvr_system_info::Platform;
use openxr as xr;
use std::{
    ptr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const DECODER_MAX_TIMEOUT_MULTIPLIER: f32 = 0.8;

/// Keep a frame timestamp only when it is close to the current vsync. A
/// timestamp that does not survive the OpenXR time round trip is submitted as
/// the vsync time instead of a negative or out-of-range XrTime.
/// A side-by-side fallback is about twice an eye wide. A real per-eye buffer matches the view.
fn hardware_buffer_width(buffer: *mut std::ffi::c_void) -> Option<u32> {
    #[cfg(target_os = "android")]
    {
        #[repr(C)]
        struct AHardwareBufferDesc {
            width: u32,
            height: u32,
            layers: u32,
            format: u32,
            usage: u64,
            stride: u32,
            rfu0: u32,
            rfu1: u64,
        }
        #[link(name = "android")]
        unsafe extern "C" {
            fn AHardwareBuffer_describe(
                buffer: *const std::ffi::c_void,
                desc: *mut AHardwareBufferDesc,
            );
        }
        if buffer.is_null() {
            return None;
        }
        let mut desc = AHardwareBufferDesc {
            width: 0,
            height: 0,
            layers: 0,
            format: 0,
            usage: 0,
            stride: 0,
            rfu0: 0,
            rfu1: 0,
        };
        unsafe { AHardwareBuffer_describe(buffer, &mut desc) };
        (desc.width > 0).then_some(desc.width)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = buffer;
        None
    }
}

fn presentation_time(frame_timestamp: Duration, vsync_time: Duration) -> Duration {
    let window = Duration::from_millis(500);
    let earliest = vsync_time.saturating_sub(window);
    let latest = vsync_time.saturating_add(window);
    if frame_timestamp < earliest || frame_timestamp > latest {
        vsync_time
    } else {
        frame_timestamp
    }
}

pub struct ParsedStreamConfig {
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub passthrough: Option<PassthroughMode>,
    pub foveated_encoding_config: Option<AlvrFoveatedEncodingParams>,
    pub clientside_foveation_config: Option<ClientsideFoveationConfig>,
    pub clientside_post_processing: Option<ClientsidePostProcessingConfig>,
    pub upscaling: Option<UpscalingConfig>,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub decoder_options: Vec<(String, MediacodecProperty)>,
    pub interaction_sources: InteractionSourcesConfig,
    pub codec: CodecType,
    pub per_eye_streams: bool,
}

impl ParsedStreamConfig {
    pub fn new(config: &ClientStreamConfig) -> Self {
        Self {
            view_resolution: config.negotiated_config.view_resolution,
            refresh_rate_hint: config.negotiated_config.refresh_rate_hint,
            encoding_gamma: config.negotiated_config.encoding_gamma,
            enable_hdr: config.negotiated_config.enable_hdr,
            passthrough: config.settings.video.passthrough.as_option().cloned(),
            foveated_encoding_config: config.negotiated_config.foveated_encoding,
            clientside_foveation_config: config
                .settings
                .video
                .clientside_foveation
                .as_option()
                .cloned(),
            clientside_post_processing: config
                .settings
                .video
                .clientside_post_processing
                .as_option()
                .cloned(),
            upscaling: config.settings.video.upscaling.as_option().cloned(),
            force_software_decoder: config.settings.video.force_software_decoder,
            max_buffering_frames: config.settings.video.max_buffering_frames,
            buffering_history_weight: config.settings.video.buffering_history_weight,
            decoder_options: config.settings.video.mediacodec_extra_options.clone(),
            interaction_sources: InteractionSourcesConfig::new(config),
            codec: config.settings.video.preferred_codec,
            per_eye_streams: config.negotiated_config.per_eye_streams,
        }
    }
}

pub struct StreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    swapchains: [xr::Swapchain<xr::OpenGlEs>; 2],
    last_good_video_frame_metadata: VideoFrameMetadata,
    input_thread: Option<JoinHandle<()>>,
    input_thread_running: Arc<RelaxedAtomic>,
    /// The refresh rate the input thread paces itself by, as `f32` bits. Changes while streaming.
    refresh_rate: Arc<AtomicU32>,
    config: ParsedStreamConfig,
    target_view_resolution: UVec2,
    renderer: StreamRenderer,
    decoders: [Option<(VideoDecoderConfig, VideoDecoderSource)>; 2],
    use_custom_reprojection: bool,
    // Redrawn when a new decode misses the vsync, so a dropped frame does not
    // present an untouched swapchain image. Null until the first decode of that eye.
    last_hardware_buffers: [*mut std::ffi::c_void; 2],
}

impl StreamContext {
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::OpenGlEs>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: ParsedStreamConfig,
    ) -> Result<StreamContext> {
        interaction_ctx
            .write()
            .select_sources(&config.interaction_sources);

        let xr_exts = xr_session.instance().exts();

        if xr_exts.fb_display_refresh_rate.is_some()
            && let Err(error) = xr_session.request_display_refresh_rate(config.refresh_rate_hint)
        {
            // The session can be visible without input focus. Failing this
            // request must not kill the render thread.
            error!("Failed to request display refresh rate: {error:?}");
        }

        let foveation_profile = if let Some(config) = &config.clientside_foveation_config
            && xr_exts.fb_swapchain_update_state.is_some()
            && xr_exts.fb_foveation.is_some()
            && xr_exts.fb_foveation_configuration.is_some()
        {
            let level;
            let dynamic;
            match config.mode {
                ClientsideFoveationMode::Static { level: lvl } => {
                    level = lvl;
                    dynamic = false;
                }
                ClientsideFoveationMode::Dynamic { max_level } => {
                    level = max_level;
                    dynamic = true;
                }
            };

            xr_session
                .create_foveation_profile(Some(xr::FoveationLevelProfile {
                    level: xr::FoveationLevelFB::from_raw(level as i32),
                    vertical_offset: config.vertical_offset_deg,
                    dynamic: xr::FoveationDynamicFB::from_raw(dynamic as i32),
                }))
                .ok()
        } else {
            None
        };

        let target_view_resolution = alvr_graphics::compute_target_view_resolution(
            config.view_resolution,
            &config.upscaling,
        );
        let format = graphics::swapchain_format(&gfx_ctx, &xr_session, config.enable_hdr)
            .map_err(|error| anyhow!("{error:?}"))?;

        let swapchains = [
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            )
            .map_err(|error| anyhow!("{error:?}"))?,
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            )
            .map_err(|error| anyhow!("{error:?}"))?,
        ];

        let renderer = StreamRenderer::new(
            gfx_ctx,
            config.view_resolution,
            target_view_resolution,
            [
                swapchains[0]
                    .enumerate_images()
                    .map_err(|error| anyhow!("{error:?}"))?
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
                swapchains[1]
                    .enumerate_images()
                    .map_err(|error| anyhow!("{error:?}"))?
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
            ],
            format,
            config.foveated_encoding_config,
            !((core_ctx.platform().is_pico()
                || (core_ctx.platform() == Platform::SamsungGalaxyXR))
                && config.enable_hdr),
            // TODO: Find a driver heuristic for the limited range bug instead?
            // PyroWave uploads full-range gamma RGB, so the limited-range expand would crush it.
            core_ctx.platform() != Platform::SamsungGalaxyXR
                && !config.enable_hdr
                && config.codec != CodecType::Pyrowave,
            config.encoding_gamma,
            config.upscaling.clone(),
        );

        {
            let int_ctx = interaction_ctx.read();
            core_ctx.send_active_interaction_profile(
                *HAND_LEFT_ID,
                int_ctx.hands_interaction[0].controllers_profile_id,
                int_ctx.hands_interaction[0].input_ids.clone(),
            );
            core_ctx.send_active_interaction_profile(
                *HAND_RIGHT_ID,
                int_ctx.hands_interaction[1].controllers_profile_id,
                int_ctx.hands_interaction[1].input_ids.clone(),
            );
        }

        let input_thread_running = Arc::new(RelaxedAtomic::new(false));

        let stage_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::STAGE)
                .map_err(|error| anyhow!("{error:?}"))?,
        );
        let view_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::VIEW)
                .map_err(|error| anyhow!("{error:?}"))?,
        );

        let mut this = StreamContext {
            use_custom_reprojection: core_ctx.platform().is_yvr(),
            core_context: core_ctx,
            xr_session,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            swapchains,
            last_good_video_frame_metadata: VideoFrameMetadata {
                view_params: [ViewParams::DUMMY; 2],
                foveation_center_shifts: None,
            },
            input_thread: None,
            input_thread_running,
            refresh_rate: Arc::new(AtomicU32::new(config.refresh_rate_hint.to_bits())),
            config,
            target_view_resolution,
            renderer,
            decoders: [None, None],
            last_hardware_buffers: [ptr::null_mut(); 2],
        };

        this.update_reference_space();

        Ok(this)
    }

    pub fn uses_passthrough(&self) -> bool {
        self.config.passthrough.is_some()
    }

    pub fn update_reference_space(&mut self) {
        let stage_reference_space =
            match interaction::get_reference_space(&self.xr_session, xr::ReferenceSpaceType::STAGE)
            {
                Ok(space) => Arc::new(space),
                Err(error) => {
                    error!("Failed to recreate the stage reference space: {error:?}");
                    return;
                }
            };
        let view_reference_space = match interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::VIEW,
        ) {
            Ok(space) => Arc::new(space),
            Err(error) => {
                error!("Failed to recreate the view reference space: {error:?}");
                return;
            }
        };

        self.input_thread_running.set(false);
        if let Some(thread) = self.input_thread.take() {
            alvr_common::join_or_detach(thread, Duration::from_millis(500), "stream input");
        }
        // A thread that missed the timeout keeps the old flag, which stays false.
        self.input_thread_running = Arc::new(RelaxedAtomic::new(true));
        self.stage_reference_space = stage_reference_space;
        self.view_reference_space = view_reference_space;

        self.core_context.send_playspace(
            self.xr_session
                .reference_space_bounds_rect(xr::ReferenceSpaceType::STAGE)
                .ok()
                .flatten()
                .map(|a| Vec2::new(a.width, a.height)),
        );

        self.input_thread = Some(thread::spawn({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = Arc::clone(&self.refresh_rate);
            let running = Arc::clone(&self.input_thread_running);
            move || {
                stream_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                )
            }
        }));
    }

    pub fn maybe_initialize_decoder(&mut self, codec: CodecType, config_nal: Vec<u8>) {
        let new_config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.config.force_software_decoder,
            max_buffering_frames: self.config.max_buffering_frames,
            buffering_history_weight: self.config.buffering_history_weight,
            options: self.config.decoder_options.clone(),
            config_buffer: config_nal,
        };

        if self
            .decoders[0]
            .as_ref()
            .is_some_and(|(config, _)| *config == new_config)
        {
            return;
        }

        let core = Arc::clone(&self.core_context);
        let (mut sink, source) = video_decoder::create_decoder(new_config.clone(), {
            let ctx = Arc::clone(&core);
            move |maybe_timestamp: Result<Duration>| match maybe_timestamp {
                Ok(timestamp) => ctx.report_frame_decoded(timestamp),
                Err(e) => ctx.report_fatal_decoder_error(&e.to_string()),
            }
        });
        self.decoders[0] = Some((new_config.clone(), source));
        self.last_hardware_buffers = [ptr::null_mut(); 2];

        if self.config.per_eye_streams {
            let (mut sink_right, source_right) =
                video_decoder::create_decoder(new_config.clone(), {
                    let ctx = Arc::clone(&core);
                    move |maybe_timestamp: Result<Duration>| {
                        if let Err(e) = maybe_timestamp {
                            ctx.report_fatal_decoder_error(&e.to_string());
                        }
                    }
                });
            self.decoders[1] = Some((new_config, source_right));
            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, eye_index, buffer| {
                    if eye_index == 0 {
                        sink.push_nal(timestamp, buffer)
                    } else {
                        sink_right.push_nal(timestamp, buffer)
                    }
                },
            ));
        } else {
            self.decoders[1] = None;
            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, _eye_index, buffer| sink.push_nal(timestamp, buffer),
            ));
        }
    }

    pub fn update_real_time_config(&mut self, config: &RealTimeConfig) {
        self.config.passthrough = config.passthrough.clone();
        self.config.clientside_post_processing = config.clientside_post_processing.clone();
    }

    /// Moves the display and the input polling to a new refresh rate without restarting the
    /// stream. The server switches its own pacing and encoder to the same rate.
    pub fn set_refresh_rate(&mut self, refresh_rate: f32) {
        if !refresh_rate.is_finite() || refresh_rate <= 0.0 {
            error!("Ignoring invalid refresh rate {refresh_rate}");
            return;
        }

        self.config.refresh_rate_hint = refresh_rate;
        self.refresh_rate
            .store(refresh_rate.to_bits(), Ordering::Relaxed);

        if self
            .xr_session
            .instance()
            .exts()
            .fb_display_refresh_rate
            .is_some()
            && let Err(error) = self.xr_session.request_display_refresh_rate(refresh_rate)
        {
            error!("Failed to request display refresh rate {refresh_rate}: {error:?}");
        }
    }

    pub fn render(
        &mut self,
        frame_interval: Duration,
        vsync_time: Duration,
    ) -> xr::Result<(ProjectionLayerBuilder<'_>, Duration)> {
        let xr_vsync_time = xr::Time::from_nanos(vsync_time.as_nanos() as _);
        let frame_poll_deadline = Instant::now()
            + Duration::from_secs_f32(
                frame_interval.as_secs_f32() * DECODER_MAX_TIMEOUT_MULTIPLIER,
            );
        let mut decoded_timestamp = None;
        if self.config.per_eye_streams && self.decoders.iter().any(|decoder| decoder.is_some()) {
            let mut fresh = [false; 2];
            while Instant::now() < frame_poll_deadline {
                for eye in 0..2 {
                    // dequeue_frame invalidates the buffer returned by the previous call.
                    if fresh[eye] || self.decoders[eye].is_none() {
                        continue;
                    }
                    let frame = self.decoders[eye]
                        .as_mut()
                        .and_then(|(_, source)| source.get_frame());
                    if let Some((timestamp, buffer_ptr)) = frame {
                        self.last_hardware_buffers[eye] = buffer_ptr;
                        decoded_timestamp = Some(timestamp);
                        fresh[eye] = true;
                    }
                }
                if (0..2).all(|eye| fresh[eye] || self.decoders[eye].is_none()) {
                    break;
                }
                thread::sleep(Duration::from_micros(500));
            }
        } else if let Some((timestamp, buffer_ptr)) = self.decoders[0].as_mut().and_then(
            |(_, source)| {
                source.wait_frame(frame_poll_deadline.saturating_duration_since(Instant::now()))
            },
        ) {
            self.last_hardware_buffers[0] = buffer_ptr;
            decoded_timestamp = Some(timestamp);
        }

        let timestamp = decoded_timestamp.unwrap_or(vsync_time);
        if let Some(decoded_timestamp) = decoded_timestamp
            && let Some(metadata) = self.core_context.report_compositor_start(decoded_timestamp)
        {
            self.last_good_video_frame_metadata = VideoFrameMetadata {
                foveation_center_shifts: metadata
                    .foveation_center_shifts
                    .or(self.last_good_video_frame_metadata.foveation_center_shifts),
                ..metadata
            };
        }
        let frame_metadata = self.last_good_video_frame_metadata;
        let mut per_eye = self.config.per_eye_streams;
        // Per-eye init can fail and fall back to one side-by-side picture on eye 0.
        if per_eye
            && let Some(width) = hardware_buffer_width(self.last_hardware_buffers[0])
            && width >= self.config.view_resolution.x.saturating_mul(3) / 2
        {
            per_eye = false;
        }
        let hardware_buffers = if per_eye {
            self.last_hardware_buffers
        } else {
            [self.last_hardware_buffers[0], ptr::null_mut()]
        };
        let view_params = frame_metadata.view_params;

        let left_swapchain_idx = graphics::acquire_swapchain_image(&mut self.swapchains[0])?;
        let right_swapchain_idx = match graphics::acquire_swapchain_image(&mut self.swapchains[1]) {
            Ok(index) => index,
            Err(error) => {
                self.swapchains[0].release_image().ok();
                return Err(error);
            }
        };

        let (flags, maybe_views) = match self.xr_session.locate_views(
            xr::ViewConfigurationType::PRIMARY_STEREO,
            xr_vsync_time,
            &self.stage_reference_space,
        ) {
            Ok(views) => views,
            Err(error) => {
                self.swapchains[0].release_image().ok();
                self.swapchains[1].release_image().ok();
                return Err(error);
            }
        };

        let current_headset_views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
            maybe_views
        } else {
            vec![crate::default_view(), crate::default_view()]
        };

        // The poses and FoVs we received from the PC runtime, which may differ and/or include
        // altered FoVs based on settings and view conversions done for canting.
        let input_view_params = view_params;
        let mut output_view_params = input_view_params;
        // A frame timestamp far from this vsync becomes a negative or out-of-range
        // XrTime after the Duration round trip. Present at the vsync instead.
        let mut openxr_display_time = presentation_time(timestamp, vsync_time);

        // (shinyquagsire23) I don't entirely trust runtimes to implement CompositionLayerProjectionView
        // correctly, but if we do trust them, avoid doing rotation ourselves. Otherwise, rerender.
        // Ex: YVR/PFDMR has issues with aspect ratio mismatches and passthrough compositing.
        if self.use_custom_reprojection {
            output_view_params = [
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[0].pose),
                    fov: crate::from_xr_fov(current_headset_views[0].fov),
                },
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[1].pose),
                    fov: crate::from_xr_fov(current_headset_views[1].fov),
                },
            ];

            openxr_display_time = vsync_time;
        }

        self.renderer.render(
            hardware_buffers,
            per_eye,
            [
                StreamViewParams {
                    swapchain_index: left_swapchain_idx,
                    input_view_params: input_view_params[0],
                    output_view_params: output_view_params[0],
                },
                StreamViewParams {
                    swapchain_index: right_swapchain_idx,
                    input_view_params: input_view_params[1],
                    output_view_params: output_view_params[1],
                },
            ],
            self.config.passthrough.as_ref(),
            frame_metadata
                .foveation_center_shifts
                .map(|centers| centers.map(Vec2::from_array)),
        );

        let left_release = self.swapchains[0].release_image();
        let right_release = self.swapchains[1].release_image();
        left_release?;
        right_release?;

        if hardware_buffers.iter().any(|buffer| !buffer.is_null())
            && let Some(xr_now) = crate::xr_runtime_now(self.xr_session.instance())
        {
            self.core_context.report_submit(
                timestamp,
                vsync_time.saturating_sub(Duration::from_nanos(xr_now.as_nanos() as u64)),
            );
        }

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.target_view_resolution.x as _,
                height: self.target_view_resolution.y as _,
            },
        };

        let clientside_post_processing = self
            .xr_session
            .instance()
            .exts()
            .fb_composition_layer_settings
            .and(self.config.clientside_post_processing.clone());

        let layer = ProjectionLayerBuilder::new(
            &self.stage_reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[0].pose))
                    .fov(crate::to_xr_fov(output_view_params[0].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[1].pose))
                    .fov(crate::to_xr_fov(output_view_params[1].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            self.config
                .passthrough
                .clone()
                .map(|mode| ProjectionLayerAlphaConfig {
                    premultiplied: matches!(
                        mode,
                        PassthroughMode::Blend {
                            premultiplied_alpha: true,
                            ..
                        } | PassthroughMode::RgbChromaKey(_)
                            | PassthroughMode::HsvChromaKey(_)
                    ),
                }),
            clientside_post_processing,
        );

        Ok((layer, openxr_display_time))
    }
}

impl Drop for StreamContext {
    fn drop(&mut self) {
        self.input_thread_running.set(false);
        if let Some(thread) = self.input_thread.take() {
            alvr_common::join_or_detach(thread, Duration::from_millis(500), "stream input");
        }
    }
}

fn stream_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: Arc<AtomicU32>,
    running: Arc<RelaxedAtomic>,
) {
    let mut last_controller_poses = [Pose::IDENTITY; 2];
    let mut last_palm_poses = [Pose::IDENTITY; 2];
    let mut last_view_params = [ViewParams::DUMMY; 2];

    let mut deadline = Instant::now();
    while running.value() {
        let frame_interval =
            Duration::from_secs_f32(1.0 / f32::from_bits(refresh_rate.load(Ordering::Relaxed)));
        let int_ctx_lock = interaction_ctx.read();
        // Streaming related inputs are updated here. Make sure every input poll is done in this
        // thread
        if let Err(e) = xr_session.sync_actions(&[(&int_ctx_lock.action_set).into()]) {
            // SESSION_NOT_FOCUSED while the session is still running used to
            // exit this thread permanently, so tracking never resumed.
            error!("Cannot sync actions: {e}");
            drop(int_ctx_lock);
            thread::sleep(frame_interval);
            continue;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll tracking: invalid time");
            drop(int_ctx_lock);
            thread::sleep(frame_interval);
            continue;
        };
        let int_ctx = &*int_ctx_lock;

        let target_time = now + core_ctx.get_total_prediction_offset();

        let Some((head_motion, local_views)) = interaction::get_head_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            view_reference_space,
            now,
            target_time,
            &last_view_params,
        ) else {
            continue;
        };

        if let Some(views) = local_views {
            core_ctx.send_view_params(views);
            last_view_params = views;
        }

        let mut device_motions = Vec::with_capacity(3);

        device_motions.push((*HEAD_ID, head_motion));

        let left_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            target_time,
            &int_ctx.hands_interaction[0],
            &mut last_controller_poses[0],
            &mut last_palm_poses[0],
        );
        let right_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            target_time,
            &int_ctx.hands_interaction[1],
            &mut last_controller_poses[1],
            &mut last_palm_poses[1],
        );

        // Note: When multimodal input is enabled, we are sure that when free hands are used
        // (not holding controllers) the controller data is None.
        if (int_ctx.multimodal_hands_enabled || left_hand_data.skeleton_joints.is_none())
            && let Some(motion) = left_hand_data.grip_motion
        {
            device_motions.push((*HAND_LEFT_ID, motion));
        }
        if (int_ctx.multimodal_hands_enabled || right_hand_data.skeleton_joints.is_none())
            && let Some(motion) = right_hand_data.grip_motion
        {
            device_motions.push((*HAND_RIGHT_ID, motion));
        }

        if int_ctx.multimodal_hands_enabled
            && let Some(detached_controller) = left_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_LEFT_ID, detached_controller));
        }
        if int_ctx.multimodal_hands_enabled
            && let Some(detached_controller) = right_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_RIGHT_ID, detached_controller));
        }

        let face = interaction::get_face_data(
            &xr_session,
            core_ctx.platform(),
            &int_ctx.face_sources,
            stage_reference_space,
            view_reference_space,
            head_motion.pose.orientation,
            now,
        );

        let body = int_ctx
            .body_source
            .as_ref()
            .and_then(|source| interaction::get_body_skeleton(source, stage_reference_space, now));

        if let Some(source) = &int_ctx.body_source {
            device_motions.append(&mut interaction::get_bd_motion_trackers(source, now));
        }

        drop(int_ctx_lock);

        // Even though the server is already adding the motion-to-photon latency, here we use
        // target_time as the poll_timestamp to compensate for the fact that video frames are sent
        // with the poll timestamp instead of the vsync time. This is to ensure correctness when
        // submitting frames to OpenXR. This won't cause any desync with the server because no time
        // sync step is performed between client and server.
        core_ctx.send_tracking(TrackingData {
            poll_timestamp: target_time,
            device_motions,
            hand_skeletons: [
                left_hand_data.skeleton_joints,
                right_hand_data.skeleton_joints,
            ],
            face,
            body,
        });

        let button_entries =
            interaction::update_buttons(&xr_session, &interaction_ctx.read().button_actions);
        if !button_entries.is_empty() {
            core_ctx.send_buttons(button_entries);
        }

        deadline += frame_interval / 3;
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}
