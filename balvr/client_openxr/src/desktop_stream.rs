//! A desktop session: one quad layer per panel, each showing its part of a desktop stream, and a
//! transparent projection layer on top with the panel menus and controller rays.
//!
//! Every desktop stream has its own decoder and a swapchain at the stream's picture size. A newly
//! decoded picture is copied into the next image of that swapchain; without one, the quads keep
//! sampling the last released image. With antialiasing on, the swapchain has a full mip chain,
//! rebuilt after each copy, and the quads ask for compositor supersampling through
//! XR_FB_composition_layer_settings when the runtime has it. Runtimes without the extension (it
//! is a Meta extension) filter through the mip chain alone.

use crate::{
    desktop_panel::{DesktopPanel, MenuFrame, PanelPicture},
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext, InteractionSourcesConfig},
};
use balvr_client_core::{
    ClientCoreContext,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSink, VideoDecoderSource},
};
use balvr_common::{
    Pose, RelaxedAtomic, ViewParams,
    anyhow::{Result, anyhow},
    error,
    glam::{UVec2, Vec3},
    info,
    parking_lot::{Mutex, RwLock},
};
use balvr_graphics::{
    DesktopOverlayRenderer, DesktopOverlayView, DesktopPictureBlitter, DesktopPictureTarget,
    GraphicsContext, MenuQuad, view_params_for_panel,
};
use balvr_packets::{DesktopStreamConfig, DesktopStreams};
use balvr_session::{CodecType, MediacodecProperty};
use balvr_system_info::Platform;
use openxr as xr;
use std::{
    collections::HashMap,
    ptr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// One desktop stream's swapchain, at the stream's picture size.
struct StreamPicture {
    size: UVec2,
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    target: DesktopPictureTarget,
    /// An image holding a picture has been released, so quads may sample the swapchain.
    ready: bool,
}


/// One button row is drawn this many pixels tall, so menu text is not a handful of eye-buffer pixels.
const MENU_ROW_PX: f32 = 128.0;
const MENU_MAX_EDGE: u32 = 4096;
const MENU_MIN_EDGE: u32 = 64;
/// Keeps the menu quad in front of the picture it covers.
const MENU_LAYER_OFFSET_M: f32 = 0.02;

struct MenuLayer {
    size: UVec2,
    swapchain: xr::Swapchain<xr::OpenGlEs>,
}

struct MenuPlacement {
    pose: Pose,
    width_m: f32,
    height_m: f32,
}
/// Decoder settings shared by every desktop stream.
struct DecoderSettings {
    force_software_decoder: bool,
    max_buffering_frames: f32,
    buffering_history_weight: f32,
    options: Vec<(String, MediacodecProperty)>,
}

/// The layers of one desktop frame, to submit after the passthrough layer in this order.
pub struct DesktopFrame<'a> {
    /// One per panel whose stream has a picture, far to near.
    pub quads: Vec<xr::CompositionLayerQuad<'a, xr::OpenGlEs>>,
    /// Menus and rays, when there are any.
    pub overlay: Option<ProjectionLayerBuilder<'a>>,
}

pub struct DesktopStreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::OpenGlEs>,
    gfx_context: Rc<GraphicsContext>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    format: u32,
    antialiasing: bool,
    /// Chained to every quad when the runtime can supersample layers.
    quad_settings: Option<xr::sys::CompositionLayerSettingsFB>,
    decoder_settings: DecoderSettings,
    decoders: HashMap<u8, (VideoDecoderConfig, VideoDecoderSource)>,
    /// Shared with the receive callback, which feeds each stream's NALs to its decoder.
    sinks: Arc<Mutex<HashMap<u8, VideoDecoderSink>>>,
    pictures: HashMap<u8, StreamPicture>,
    blitter: DesktopPictureBlitter,
    overlay_swapchains: [xr::Swapchain<xr::OpenGlEs>; 2],
    overlay_resolution: UVec2,
    overlay: DesktopOverlayRenderer,
    panel: Arc<Mutex<DesktopPanel>>,
    /// High-resolution picture of the open menu. Absent until the menu is first opened.
    menu_layer: Option<MenuLayer>,
    input_thread: Option<JoinHandle<()>>,
    input_thread_running: Arc<RelaxedAtomic>,
    /// The refresh rate the input thread paces itself by, as `f32` bits.
    refresh_rate: Arc<AtomicU32>,
}

impl DesktopStreamContext {
    /// `overlay_resolution` is the per-eye size of the ray layer.
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::OpenGlEs>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: &DesktopStreamConfig,
        overlay_resolution: UVec2,
    ) -> Result<Self> {
        // The panels need controllers and eye gaze, which are always on. Nothing else is tracked.
        interaction_ctx
            .write()
            .select_sources(&InteractionSourcesConfig {
                face_tracking: None,
                body_tracking: None,
                prefers_multimodal_input: false,
            });

        let negotiated = &config.negotiated_config;
        let picture = &config.settings.picture;
        let xr_exts = xr_session.instance().exts();

        if xr_exts.fb_display_refresh_rate.is_some()
            && let Err(error) = xr_session.request_display_refresh_rate(negotiated.refresh_rate_hint)
        {
            error!("Failed to request display refresh rate: {error:?}");
        }

        let format = graphics::swapchain_format(&gfx_ctx, &xr_session, negotiated.enable_hdr)
            .map_err(|error| anyhow!("{error:?}"))?;

        let platform = core_ctx.platform();
        let blitter = DesktopPictureBlitter::new(
            Rc::clone(&gfx_ctx),
            // Full-range SDR YCbCr that the driver converts as limited range. PyroWave uploads
            // full-range RGB and needs no fix.
            platform != Platform::SamsungGalaxyXR
                && !negotiated.enable_hdr
                && negotiated.codec != CodecType::Pyrowave,
            !((platform.is_pico() || platform == Platform::SamsungGalaxyXR)
                && negotiated.enable_hdr),
            negotiated.encoding_gamma,
        );

        let create_overlay_swapchain = || {
            graphics::create_swapchain(&xr_session, &gfx_ctx, overlay_resolution, format, None)
                .map_err(|error| anyhow!("{error:?}"))
        };
        let overlay_swapchains = [create_overlay_swapchain()?, create_overlay_swapchain()?];
        let overlay_images = |swapchain: &xr::Swapchain<xr::OpenGlEs>| -> Result<Vec<u32>> {
            Ok(swapchain
                .enumerate_images()
                .map_err(|error| anyhow!("{error:?}"))?
                .iter()
                .map(|image| *image as _)
                .collect())
        };
        let overlay = DesktopOverlayRenderer::new(
            Rc::clone(&gfx_ctx),
            overlay_resolution,
            [
                overlay_images(&overlay_swapchains[0])?,
                overlay_images(&overlay_swapchains[1])?,
            ],
            format,
        );

        let quad_settings = (picture.antialiasing && xr_exts.fb_composition_layer_settings.is_some())
            .then(|| xr::sys::CompositionLayerSettingsFB {
                ty: xr::StructureType::COMPOSITION_LAYER_SETTINGS_FB,
                next: ptr::null(),
                layer_flags: xr::CompositionLayerSettingsFlagsFB::NORMAL_SUPER_SAMPLING,
            });
        if picture.antialiasing {
            info!(
                "Desktop antialiasing: mipmapped panels{}",
                if quad_settings.is_some() {
                    " with compositor supersampling"
                } else {
                    "; the runtime has no layer supersampling"
                }
            );
        }

        let sinks = Arc::new(Mutex::new(HashMap::<u8, VideoDecoderSink>::new()));
        core_ctx.set_desktop_decoder_input_callback(Box::new({
            let sinks = Arc::clone(&sinks);
            move |stream, timestamp, nal| {
                sinks
                    .lock()
                    .get_mut(&stream)
                    .is_some_and(|sink| sink.push_nal(timestamp, nal))
            }
        }));

        let stage_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::STAGE)
                .map_err(|error| anyhow!("{error:?}"))?,
        );
        let view_reference_space = Arc::new(
            interaction::get_reference_space(&xr_session, xr::ReferenceSpaceType::VIEW)
                .map_err(|error| anyhow!("{error:?}"))?,
        );

        let mut this = Self {
            core_context: core_ctx,
            xr_session,
            gfx_context: gfx_ctx,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            format,
            antialiasing: picture.antialiasing,
            quad_settings,
            decoder_settings: DecoderSettings {
                force_software_decoder: picture.force_software_decoder,
                max_buffering_frames: picture.max_buffering_frames,
                buffering_history_weight: picture.buffering_history_weight,
                options: picture.mediacodec_extra_options.clone(),
            },
            decoders: HashMap::new(),
            sinks,
            pictures: HashMap::new(),
            blitter,
            overlay_swapchains,
            overlay_resolution,
            overlay,
            panel: Arc::new(Mutex::new(DesktopPanel::new(16.0 / 9.0))),
            menu_layer: None,
            input_thread: None,
            input_thread_running: Arc::new(RelaxedAtomic::new(false)),
            refresh_rate: Arc::new(AtomicU32::new(negotiated.refresh_rate_hint.to_bits())),
        };

        this.update_reference_space();

        Ok(this)
    }

    /// The capture-button tap opens or closes the menu of the panel being looked at.
    pub fn on_capture_tap(&self) {
        self.panel.lock().toggle_menu();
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

        self.stop_input_thread();
        // A thread that missed the timeout keeps the old flag, which stays false.
        self.input_thread_running = Arc::new(RelaxedAtomic::new(true));
        self.stage_reference_space = stage_reference_space;
        self.view_reference_space = view_reference_space;

        self.input_thread = Some(thread::spawn({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = Arc::clone(&self.refresh_rate);
            let running = Arc::clone(&self.input_thread_running);
            let panel = Arc::clone(&self.panel);
            move || {
                desktop_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                    panel,
                )
            }
        }));
    }

    fn stop_input_thread(&mut self) {
        self.input_thread_running.set(false);
        if let Some(thread) = self.input_thread.take() {
            balvr_common::join_or_detach(thread, Duration::from_millis(500), "desktop input");
        }
    }

    /// Moves the display and the input polling to a new refresh rate.
    pub fn set_refresh_rate(&mut self, refresh_rate: f32) {
        if !refresh_rate.is_finite() || refresh_rate <= 0.0 {
            error!("Ignoring invalid refresh rate {refresh_rate}");
            return;
        }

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

    /// Follows the PC's stream set: a swapchain per stream at its picture size, and no decoders
    /// for streams that are gone.
    pub fn set_streams(&mut self, streams: DesktopStreams) {
        let sizes = streams
            .streams
            .iter()
            .map(|info| (info.stream, UVec2::new(info.width, info.height)))
            .collect::<HashMap<_, _>>();

        self.pictures
            .retain(|stream, picture| sizes.get(stream) == Some(&picture.size));
        self.decoders.retain(|stream, _| sizes.contains_key(stream));
        self.sinks
            .lock()
            .retain(|stream, _| sizes.contains_key(stream));

        for (&stream, &size) in &sizes {
            if self.pictures.contains_key(&stream) || size.x == 0 || size.y == 0 {
                continue;
            }
            match self.create_picture(size) {
                Ok(picture) => {
                    info!("Desktop stream {stream} is {}x{}", size.x, size.y);
                    self.pictures.insert(stream, picture);
                }
                Err(error) => {
                    error!("Failed to create the swapchain of desktop stream {stream}: {error}")
                }
            }
        }

        self.panel.lock().set_streams(streams);
    }

    fn create_picture(&self, size: UVec2) -> Result<StreamPicture> {
        let mip_count = if self.antialiasing {
            size.max_element().ilog2() + 1
        } else {
            1
        };
        let swapchain = graphics::create_quad_swapchain(
            &self.xr_session,
            &self.gfx_context,
            size,
            self.format,
            mip_count,
        )
        .map_err(|error| anyhow!("{error:?}"))?;
        let images = swapchain
            .enumerate_images()
            .map_err(|error| anyhow!("{error:?}"))?;
        let target = DesktopPictureTarget::new(
            Rc::clone(&self.gfx_context),
            &images,
            size,
            mip_count > 1,
        );

        Ok(StreamPicture {
            size,
            swapchain,
            target,
            ready: false,
        })
    }

    /// Starts a decoder for `stream`, unless one with the same parameters is running.
    pub fn maybe_initialize_decoder(&mut self, stream: u8, codec: CodecType, config_nal: Vec<u8>) {
        let config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.decoder_settings.force_software_decoder,
            max_buffering_frames: self.decoder_settings.max_buffering_frames,
            buffering_history_weight: self.decoder_settings.buffering_history_weight,
            options: self.decoder_settings.options.clone(),
            config_buffer: config_nal,
        };
        if self
            .decoders
            .get(&stream)
            .is_some_and(|(current, _)| *current == config)
        {
            return;
        }

        let (sink, source) = video_decoder::create_decoder(config.clone(), {
            let ctx = Arc::clone(&self.core_context);
            move |result: Result<Duration>| {
                if let Err(error) = result {
                    ctx.report_fatal_decoder_error(&error.to_string());
                }
            }
        });
        self.sinks.lock().insert(stream, sink);
        self.decoders.insert(stream, (config, source));
    }

    pub fn render(&mut self, vsync_time: Duration) -> xr::Result<DesktopFrame<'_>> {
        for (stream, (_, source)) in &mut self.decoders {
            let Some(picture) = self.pictures.get_mut(stream) else {
                continue;
            };
            let Some((_, buffer)) = source.get_frame() else {
                continue;
            };
            let index = graphics::acquire_swapchain_image(&mut picture.swapchain)?;
            // Safety: `buffer` is the decoder's AHardwareBuffer, valid until its next frame, and
            // the stream's picture is the swapchain's size.
            unsafe { self.blitter.blit(buffer, &picture.target, index as usize) };
            picture.swapchain.release_image()?;
            picture.ready = true;
        }

        let (flags, views) = self.xr_session.locate_views(
            xr::ViewConfigurationType::PRIMARY_STEREO,
            crate::to_xr_time(vsync_time),
            &self.stage_reference_space,
        )?;
        let views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
            views
        } else {
            vec![crate::default_view(), crate::default_view()]
        };
        let eyes = (crate::from_xr_vec3(views[0].pose.position)
            + crate::from_xr_vec3(views[1].pose.position))
            * 0.5;

        let (mut pictures, menu, pointers, labels, menu_frame) = {
            let panel = self.panel.lock();
            (
                panel.panel_pictures(),
                panel.menu_quads(),
                panel.aim_markers().into_iter().flatten().collect::<Vec<_>>(),
                panel.menu_labels(),
                panel.menu_frame(),
            )
        };

        let overlay = if pointers.is_empty() {
            None
        } else {
            let left = graphics::acquire_swapchain_image(&mut self.overlay_swapchains[0])?;
            let right = match graphics::acquire_swapchain_image(&mut self.overlay_swapchains[1]) {
                Ok(index) => index,
                Err(error) => {
                    self.overlay_swapchains[0].release_image().ok();
                    return Err(error);
                }
            };
            self.overlay.render(
                [(left, &views[0]), (right, &views[1])].map(|(swapchain_index, view)| {
                    DesktopOverlayView {
                        swapchain_index,
                        view_params: ViewParams {
                            pose: crate::from_xr_pose(view.pose),
                            fov: crate::from_xr_fov(view.fov),
                        },
                    }
                }),
                &[],
                &pointers,
            );
            let left_release = self.overlay_swapchains[0].release_image();
            let right_release = self.overlay_swapchains[1].release_image();
            left_release?;
            right_release?;
            Some(())
        };

        self.overlay.set_menu_labels(&labels);
        let menu_placement = if menu.is_empty() {
            None
        } else {
            menu_frame.and_then(|frame| self.paint_menu(&menu, &frame))
        };

        pictures.retain(|picture| {
            self.pictures
                .get(&picture.stream)
                .is_some_and(|stream| stream.ready)
        });
        sort_far_to_near(&mut pictures, eyes);
        let mut quads = pictures
            .iter()
            .map(|picture| self.quad(picture, &self.pictures[&picture.stream]))
            .collect::<Vec<_>>();
        if let Some(placement) = menu_placement {
            let menu_distance = placement.pose.position.distance_squared(eyes);
            let index = pictures
                .iter()
                .position(|picture| picture.pose.position.distance_squared(eyes) < menu_distance)
                .unwrap_or(pictures.len());
            quads.insert(index, self.menu_quad(&placement));
        }

        let overlay = overlay.map(|()| {
            let rect = xr::Rect2Di {
                offset: xr::Offset2Di { x: 0, y: 0 },
                extent: xr::Extent2Di {
                    width: self.overlay_resolution.x as _,
                    height: self.overlay_resolution.y as _,
                },
            };
            ProjectionLayerBuilder::new(
                &self.stage_reference_space,
                [0, 1].map(|eye| {
                    xr::CompositionLayerProjectionView::new()
                        .pose(views[eye].pose)
                        .fov(views[eye].fov)
                        .sub_image(
                            xr::SwapchainSubImage::new()
                                .swapchain(&self.overlay_swapchains[eye])
                                .image_array_index(0)
                                .image_rect(rect),
                        )
                }),
                Some(ProjectionLayerAlphaConfig {
                    premultiplied: false,
                }),
                None,
            )
        });

        Ok(DesktopFrame { quads, overlay })
    }

    /// Draws the open menu into its own swapchain and returns where to submit it.
    fn paint_menu(&mut self, menu: &[MenuQuad], frame: &MenuFrame) -> Option<MenuPlacement> {
        let size = menu_texture_size(frame.width_m, frame.height_m, frame.button_height_m);
        if let Err(error) = self.ensure_menu_layer(size) {
            error!("Desktop menu layer failed: {error}");
            return None;
        }
        let index = {
            let layer = self.menu_layer.as_mut()?;
            match graphics::acquire_swapchain_image(&mut layer.swapchain) {
                Ok(index) => index,
                Err(error) => {
                    error!("Desktop menu swapchain acquire failed: {error:?}");
                    return None;
                }
            }
        };
        self.overlay.render_menu(
            index,
            &view_params_for_panel(frame.pose, frame.width_m, frame.height_m),
            menu,
        );
        let layer = self.menu_layer.as_mut()?;
        if let Err(error) = layer.swapchain.release_image() {
            error!("Desktop menu swapchain release failed: {error:?}");
            return None;
        }
        Some(MenuPlacement {
            pose: Pose {
                orientation: frame.pose.orientation,
                position: frame.pose.position
                    + frame.pose.orientation * Vec3::Z * MENU_LAYER_OFFSET_M,
            },
            width_m: frame.width_m,
            height_m: frame.height_m,
        })
    }

    fn ensure_menu_layer(&mut self, size: UVec2) -> Result<()> {
        if self
            .menu_layer
            .as_ref()
            .is_some_and(|layer| layer.size == size)
        {
            return Ok(());
        }
        let swapchain = graphics::create_swapchain(
            &self.xr_session,
            &self.gfx_context,
            size,
            self.format,
            None,
        )
        .map_err(|error| anyhow!("{error:?}"))?;
        let images = swapchain
            .enumerate_images()
            .map_err(|error| anyhow!("{error:?}"))?;
        let textures = images.iter().map(|image| *image as u32).collect::<Vec<_>>();
        self.overlay.set_menu_swapchain(&textures, size);
        info!("Desktop menu is {}x{}", size.x, size.y);
        self.menu_layer = Some(MenuLayer { size, swapchain });
        Ok(())
    }

    fn menu_quad<'a>(&'a self, placement: &MenuPlacement) -> xr::CompositionLayerQuad<'a, xr::OpenGlEs> {
        let layer = self
            .menu_layer
            .as_ref()
            .expect("menu layer exists after it is painted");
        xr::CompositionLayerQuad::new()
            .layer_flags(
                xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
                    | xr::CompositionLayerFlags::UNPREMULTIPLIED_ALPHA,
            )
            .space(&self.stage_reference_space)
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(
                xr::SwapchainSubImage::new()
                    .swapchain(&layer.swapchain)
                    .image_array_index(0)
                    .image_rect(xr::Rect2Di {
                        offset: xr::Offset2Di { x: 0, y: 0 },
                        extent: xr::Extent2Di {
                            width: layer.size.x as _,
                            height: layer.size.y as _,
                        },
                    }),
            )
            .pose(crate::to_xr_pose(placement.pose))
            .size(xr::Extent2Df {
                width: placement.width_m,
                height: placement.height_m,
            })
    }

    /// The quad layer showing `picture` from `stream`'s swapchain.
    fn quad<'a>(
        &'a self,
        picture: &PanelPicture,
        stream: &'a StreamPicture,
    ) -> xr::CompositionLayerQuad<'a, xr::OpenGlEs> {
        let quad = xr::CompositionLayerQuad::new()
            .space(&self.stage_reference_space)
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(
                xr::SwapchainSubImage::new()
                    .swapchain(&stream.swapchain)
                    .image_array_index(0)
                    .image_rect(image_rect(picture.uv, stream.size)),
            )
            .pose(crate::to_xr_pose(picture.pose))
            .size(xr::Extent2Df {
                width: picture.width_m,
                height: picture.height_m,
            });

        match &self.quad_settings {
            // Safety: the settings live in `self`, as long as the layer.
            Some(settings) => unsafe {
                xr::CompositionLayerQuad::from_raw(xr::sys::CompositionLayerQuad {
                    next: ptr::from_ref(settings).cast(),
                    ..quad.into_raw()
                })
            },
            None => quad,
        }
    }
}

impl Drop for DesktopStreamContext {
    fn drop(&mut self) {
        self.stop_input_thread();
        self.sinks.lock().clear();
    }
}

/// Pixel size of the menu texture. One button row is `MENU_ROW_PX` tall, until the long edge hits
/// the cap.
fn menu_texture_size(width_m: f32, height_m: f32, button_h: f32) -> UVec2 {
    let px_per_m = MENU_ROW_PX / button_h.max(0.001);
    let mut width = (width_m * px_per_m).round() as u32;
    let mut height = (height_m * px_per_m).round() as u32;
    width = width.max(MENU_MIN_EDGE);
    height = height.max(MENU_MIN_EDGE);
    let long = width.max(height);
    if long > MENU_MAX_EDGE {
        let scale = MENU_MAX_EDGE as f32 / long as f32;
        width = ((width as f32) * scale).round() as u32;
        height = ((height as f32) * scale).round() as u32;
    }
    UVec2::new(width.max(2) & !1, height.max(2) & !1)
}

/// The pixels of a `size` swapchain image holding `uv` ([u0, v0, u1, v1] from the top left of
/// the picture). OpenXR measures GL images from the bottom-left corner, and the copy keeps the
/// picture upright, so v runs down from the top of the image.
fn image_rect(uv: [f32; 4], size: UVec2) -> xr::Rect2Di {
    let [u0, v0, u1, v1] = uv.map(|value| value.clamp(0.0, 1.0));
    let size = size.as_vec2();
    let left = (u0 * size.x).round() as i32;
    let right = (u1 * size.x).round() as i32;
    let bottom = ((1.0 - v1) * size.y).round() as i32;
    let top = ((1.0 - v0) * size.y).round() as i32;
    xr::Rect2Di {
        offset: xr::Offset2Di { x: left, y: bottom },
        extent: xr::Extent2Di {
            width: (right - left).max(1),
            height: (top - bottom).max(1),
        },
    }
}

/// Later layers cover earlier ones, so the farthest picture from the eyes goes first.
fn sort_far_to_near(pictures: &mut [PanelPicture], eyes: balvr_common::glam::Vec3) {
    pictures.sort_by(|a, b| {
        b.pose
            .position
            .distance_squared(eyes)
            .total_cmp(&a.pose.position.distance_squared(eyes))
    });
}

#[expect(clippy::too_many_arguments)]
fn desktop_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: Arc<AtomicU32>,
    running: Arc<RelaxedAtomic>,
    panel: Arc<Mutex<DesktopPanel>>,
) {
    let platform = core_ctx.platform();
    let mut last_controller_poses = [Pose::IDENTITY; 2];
    let mut last_palm_poses = [Pose::IDENTITY; 2];
    let mut head = Pose::IDENTITY;

    let mut deadline = Instant::now();
    while running.value() {
        let frame_interval =
            Duration::from_secs_f32(1.0 / f32::from_bits(refresh_rate.load(Ordering::Relaxed)));
        let int_ctx = interaction_ctx.read();
        if let Err(e) = xr_session.sync_actions(&[(&int_ctx.action_set).into()]) {
            // The session can be visible without input focus.
            error!("Cannot sync actions: {e}");
            drop(int_ctx);
            thread::sleep(frame_interval);
            continue;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll input: invalid time");
            drop(int_ctx);
            thread::sleep(frame_interval);
            continue;
        };

        if let Ok(location) = view_reference_space.locate(stage_reference_space, crate::to_xr_time(now))
            && location
                .location_flags
                .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
        {
            head = crate::from_xr_pose(location.pose);
        }

        let mut grips = [None; 2];
        for (hand, grip) in grips.iter_mut().enumerate() {
            let data = interaction::get_hand_data(
                &xr_session,
                platform,
                stage_reference_space,
                now,
                now,
                &int_ctx.hands_interaction[hand],
                &mut last_controller_poses[hand],
                &mut last_palm_poses[hand],
            );
            *grip = data.grip_motion.map(|_| last_controller_poses[hand]);
        }
        let gaze = interaction::eye_gaze_pose(
            &xr_session,
            platform,
            &int_ctx.face_sources,
            stage_reference_space,
            view_reference_space,
            head,
            now,
        );
        let squeeze = [false, true]
            .map(|right| interaction::squeeze_held(&xr_session, &int_ctx.button_actions, right));
        let stick = [false, true]
            .map(|right| interaction::thumbstick(&xr_session, &int_ctx.button_actions, right));
        let aims = [0, 1].map(|hand| {
            interaction::aim_pose(
                &xr_session,
                &int_ctx.hands_interaction[hand],
                stage_reference_space,
                now,
            )
        });
        // The capture button borrows the right trigger for its own gestures.
        let trigger = [
            interaction::trigger_pulled(&xr_session, &int_ctx.button_actions, false),
            interaction::trigger_pulled(&xr_session, &int_ctx.button_actions, true)
                && !crate::capture_button::is_held(),
        ];
        let thumb = [false, true]
            .map(|right| interaction::thumb_on_buttons(&xr_session, &int_ctx.button_actions, right));
        crate::capture_button::set_right_trigger_down(interaction::right_trigger_pulled(
            &xr_session,
            &int_ctx.button_actions,
        ));
        drop(int_ctx);

        {
            let mut panel = panel.lock();
            panel.set_gaze(gaze);
            panel.set_aims(aims);
            panel.update(head, grips, squeeze, stick, frame_interval.as_secs_f32());
            for pointer in panel.poll_pointer(aims, trigger, thumb) {
                core_ctx.send_desktop_pointer(pointer);
            }
            if let Some(cursor) = panel.poll_cursor(aims) {
                core_ctx.send_desktop_cursor(cursor);
            }
            if let Some(scroll) = panel.poll_scroll(aims, stick, frame_interval.as_secs_f32()) {
                core_ctx.send_desktop_scroll(scroll);
            }
            for select in panel.take_selections() {
                core_ctx.send_desktop_select(select);
            }
        }

        deadline += frame_interval / 3;
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::glam::{Quat, Vec3};

    #[test]
    fn a_region_maps_to_the_upright_image_rows_counted_from_the_bottom() {
        let size = UVec2::new(2560, 1440);
        let whole = image_rect([0.0, 0.0, 1.0, 1.0], size);
        assert_eq!((whole.offset.x, whole.offset.y), (0, 0));
        assert_eq!((whole.extent.width, whole.extent.height), (2560, 1440));

        // The top-right quarter of the picture is the top-right quarter of the GL image, whose
        // rows start at the bottom.
        let top_right = image_rect([0.5, 0.0, 1.0, 0.5], size);
        assert_eq!((top_right.offset.x, top_right.offset.y), (1280, 720));
        assert_eq!((top_right.extent.width, top_right.extent.height), (1280, 720));

        let bottom_left = image_rect([0.0, 0.75, 0.25, 1.0], size);
        assert_eq!((bottom_left.offset.x, bottom_left.offset.y), (0, 0));
        assert_eq!((bottom_left.extent.width, bottom_left.extent.height), (640, 360));
    }

    #[test]
    fn the_nearest_picture_is_submitted_last() {
        let picture = |z: f32, stream: u8| PanelPicture {
            pose: Pose {
                orientation: Quat::IDENTITY,
                position: Vec3::new(0.0, 1.5, z),
            },
            width_m: 1.0,
            height_m: 1.0,
            stream,
            uv: [0.0, 0.0, 1.0, 1.0],
        };
        let mut pictures = vec![picture(-1.0, 0), picture(-3.0, 1), picture(-2.0, 2)];
        sort_far_to_near(&mut pictures, Vec3::new(0.0, 1.6, 0.0));
        let order = pictures.iter().map(|picture| picture.stream).collect::<Vec<_>>();
        assert_eq!(order, vec![1, 2, 0]);
    }

    #[test]
    fn the_menu_texture_keeps_a_button_row_at_the_target_height() {
        let size = menu_texture_size(1.28, 0.72, 0.056);
        let row = size.y as f32 * 0.056 / 0.72;
        assert!((row - MENU_ROW_PX).abs() < 1.0, "{row}");
        assert!(size.x <= MENU_MAX_EDGE && size.y <= MENU_MAX_EDGE);

        let capped = menu_texture_size(12.0, 6.75, 0.056);
        assert_eq!(capped.x.max(capped.y), MENU_MAX_EDGE & !1);
    }
}
