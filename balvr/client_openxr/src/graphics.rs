use balvr_common::glam::UVec2;
use balvr_graphics::GraphicsContext;
use balvr_session::ClientsidePostProcessingConfig;
use openxr as xr;
use openxr::sys::Handle as _;
use std::ptr;

#[allow(unused)]
pub fn session_create_info(ctx: &GraphicsContext) -> xr::opengles::SessionCreateInfo {
    #[cfg(target_os = "android")]
    {
        xr::opengles::SessionCreateInfo::Android {
            display: ctx.egl_display.as_ptr(),
            config: ctx.egl_config.as_ptr(),
            context: ctx.egl_context.as_ptr(),
        }
    }
    #[cfg(not(target_os = "android"))]
    unimplemented!()
}

pub fn swapchain_format(
    gfx_ctx: &GraphicsContext,
    session: &xr::Session<xr::OpenGlEs>,
    enable_hdr: bool,
) -> xr::Result<u32> {
    gfx_ctx.make_current();

    let formats = session.enumerate_swapchain_formats()?;
    Ok(balvr_graphics::choose_swapchain_format(
        &formats, enable_hdr,
    ))
}

/// Creates a foveation profile whose full-resolution region follows the runtime's eye tracker.
/// Returns `None` without `XR_META_foveation_eye_tracked` or on a system whose eye tracker cannot
/// drive swapchain foveation, so callers never fall back to fixed center-locked blur by accident.
/// `dynamic` is tried first, then the other mode, since runtimes accept only some.
pub fn create_eye_tracked_foveation_profile(
    session: &xr::Session<xr::OpenGlEs>,
    level: xr::FoveationLevelFB,
    dynamic: bool,
) -> Option<xr::FoveationProfileFB> {
    let instance = session.instance();
    let exts = instance.exts();
    let fp = exts.fb_foveation.as_ref()?;
    if exts.fb_foveation_configuration.is_none()
        || exts.fb_swapchain_update_state.is_none()
        || exts.meta_foveation_eye_tracked.is_none()
    {
        return None;
    }

    let system = instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY).ok()?;
    let mut eye_tracked_props = xr::sys::SystemFoveationEyeTrackedPropertiesMETA {
        ty: xr::sys::SystemFoveationEyeTrackedPropertiesMETA::TYPE,
        next: ptr::null_mut(),
        supports_foveation_eye_tracked: xr::sys::FALSE,
    };
    let mut system_props = xr::sys::SystemProperties::out((&raw mut eye_tracked_props).cast());
    let code = unsafe {
        (instance.fp().get_system_properties)(instance.as_raw(), system, system_props.as_mut_ptr())
    };
    if xr_ok(code).is_err() || eye_tracked_props.supports_foveation_eye_tracked == xr::sys::FALSE {
        return None;
    }

    let eye_tracked = xr::sys::FoveationEyeTrackedProfileCreateInfoMETA {
        ty: xr::sys::FoveationEyeTrackedProfileCreateInfoMETA::TYPE,
        next: ptr::null(),
        flags: xr::sys::FoveationEyeTrackedProfileCreateFlagsMETA::EMPTY,
    };
    let modes = [
        xr::FoveationDynamicFB::DISABLED,
        xr::FoveationDynamicFB::LEVEL_ENABLED,
    ];
    for dynamic in if dynamic { [modes[1], modes[0]] } else { modes } {
        let mut level_profile = xr::sys::FoveationLevelProfileCreateInfoFB {
            ty: xr::sys::FoveationLevelProfileCreateInfoFB::TYPE,
            next: (&raw const eye_tracked).cast_mut().cast(),
            level,
            vertical_offset: 0.0,
            dynamic,
        };
        let mut create_info = xr::sys::FoveationProfileCreateInfoFB {
            ty: xr::sys::FoveationProfileCreateInfoFB::TYPE,
            next: (&raw mut level_profile).cast(),
        };
        let mut handle = xr::sys::FoveationProfileFB::NULL;
        let code = unsafe {
            (fp.create_foveation_profile)(session.as_raw(), &mut create_info, &mut handle)
        };
        if xr_ok(code).is_ok() {
            return Some(unsafe { xr::FoveationProfileFB::from_raw(instance.clone(), handle) });
        }
    }
    None
}

pub fn create_swapchain(
    session: &xr::Session<xr::OpenGlEs>,
    gfx_ctx: &GraphicsContext,
    resolution: UVec2,
    format: u32,
    foveation: Option<&xr::FoveationProfileFB>,
) -> xr::Result<xr::Swapchain<xr::OpenGlEs>> {
    create_swapchain_foveated(session, gfx_ctx, resolution, format, foveation)
        .map(|(swapchain, _)| swapchain)
}

pub fn create_swapchain_foveated(
    session: &xr::Session<xr::OpenGlEs>,
    gfx_ctx: &GraphicsContext,
    resolution: UVec2,
    format: u32,
    foveation: Option<&xr::FoveationProfileFB>,
) -> xr::Result<(xr::Swapchain<xr::OpenGlEs>, bool)> {
    gfx_ctx.make_current();

    // The runtime only shades the sampled region when the swapchain is created with foveation
    // support and then given a profile. Creating the profile and dropping it shades every pixel.
    if let Some(profile) = foveation
        && let Some(update) = session.instance().exts().fb_swapchain_update_state
        && let Ok(swapchain) = create_swapchain_with_foveation(session, resolution, format)
    {
        let state = xr::sys::SwapchainStateFoveationFB {
            ty: xr::sys::SwapchainStateFoveationFB::TYPE,
            next: ptr::null_mut(),
            flags: xr::sys::SwapchainStateFoveationFlagsFB::EMPTY,
            profile: profile.as_raw(),
        };
        let code = unsafe {
            (update.update_swapchain)(
                swapchain.as_raw(),
                &state as *const xr::sys::SwapchainStateFoveationFB
                    as *const xr::sys::SwapchainStateBaseHeaderFB,
            )
        };
        if xr_ok(code).is_ok() {
            return Ok((swapchain, true));
        }
        balvr_common::error!("Failed to apply the foveation profile ({code:?})");
        gfx_ctx.make_current();
        drop(swapchain);
        gfx_ctx.make_current();
    }

    let swapchain_info = xr::SwapchainCreateInfo {
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
        format,
        sample_count: 1,
        width: resolution.x,
        height: resolution.y,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };

    session
        .create_swapchain(&swapchain_info)
        .map(|swapchain| (swapchain, false))
}

fn xr_ok(result: xr::sys::Result) -> xr::Result<()> {
    if result.into_raw() >= 0 {
        Ok(())
    } else {
        Err(result)
    }
}

fn create_swapchain_with_foveation(
    session: &xr::Session<xr::OpenGlEs>,
    resolution: UVec2,
    format: u32,
) -> xr::Result<xr::Swapchain<xr::OpenGlEs>> {
    let mut foveation_info = xr::sys::SwapchainCreateInfoFoveationFB {
        ty: xr::sys::SwapchainCreateInfoFoveationFB::TYPE,
        next: ptr::null_mut(),
        flags: xr::sys::SwapchainCreateFoveationFlagsFB::SCALED_BIN,
    };
    let info = xr::sys::SwapchainCreateInfo {
        ty: xr::sys::SwapchainCreateInfo::TYPE,
        next: &mut foveation_info as *mut _ as *mut _,
        create_flags: xr::sys::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::sys::SwapchainUsageFlags::COLOR_ATTACHMENT
            | xr::sys::SwapchainUsageFlags::SAMPLED,
        format: format as i64,
        sample_count: 1,
        width: resolution.x,
        height: resolution.y,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let mut handle = xr::sys::Swapchain::NULL;
    let code =
        unsafe { (session.instance().fp().create_swapchain)(session.as_raw(), &info, &mut handle) };
    xr_ok(code)?;
    Ok(unsafe { xr::Swapchain::from_raw(session.clone(), handle) })
}

/// Acquires a swapchain image and waits up to 100 ms. On a wait failure the
/// image is released so the render thread can end the frame and keep going.
pub fn acquire_swapchain_image(swapchain: &mut xr::Swapchain<xr::OpenGlEs>) -> xr::Result<u32> {
    let index = swapchain.acquire_image()?;
    if let Err(error) = swapchain.wait_image(xr::Duration::from_nanos(100_000_000)) {
        swapchain.release_image().ok();
        return Err(error);
    }
    Ok(index)
}

pub struct ProjectionLayerAlphaConfig {
    pub premultiplied: bool,
}

// This is needed to work around lifetime limitations. Deref cannot be implemented because there are
// nested references, and in a way or the other I would get `cannot return reference to temporary
// value`
pub struct ProjectionLayerBuilder<'a> {
    reference_space: &'a xr::Space,
    layers: [xr::CompositionLayerProjectionView<'a, xr::OpenGlEs>; 2],
    alpha: Option<ProjectionLayerAlphaConfig>,
    composition_layer_settings: Option<xr::sys::CompositionLayerSettingsFB>,
}

impl<'a> ProjectionLayerBuilder<'a> {
    pub fn new(
        reference_space: &'a xr::Space,
        layers: [xr::CompositionLayerProjectionView<'a, xr::OpenGlEs>; 2],
        alpha: Option<ProjectionLayerAlphaConfig>,
        clientside_post_processing_config: Option<ClientsidePostProcessingConfig>,
    ) -> Self {
        let composition_layer_settings = clientside_post_processing_config
            .map(|post_processing| {
                xr::CompositionLayerSettingsFlagsFB::from_raw(
                    (post_processing.sharpening as u64) | (post_processing.super_sampling as u64),
                )
            })
            .filter(|&flags| flags != xr::CompositionLayerSettingsFlagsFB::EMPTY)
            .map(|flags| xr::sys::CompositionLayerSettingsFB {
                ty: xr::StructureType::COMPOSITION_LAYER_SETTINGS_FB,
                next: std::ptr::null(),
                layer_flags: flags,
            });
        Self {
            reference_space,
            layers,
            alpha,
            composition_layer_settings,
        }
    }

    pub fn build(&self) -> xr::CompositionLayerProjection<'_, xr::OpenGlEs> {
        let mut flags = xr::CompositionLayerFlags::EMPTY;

        if let Some(alpha) = &self.alpha {
            flags |= xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA;

            if !alpha.premultiplied {
                flags |= xr::CompositionLayerFlags::UNPREMULTIPLIED_ALPHA;
            }
        }

        let layer = xr::CompositionLayerProjection::new()
            .layer_flags(flags)
            .space(self.reference_space)
            .views(&self.layers);

        if let Some(composition_layer_settings) = self.composition_layer_settings.as_ref() {
            unsafe {
                xr::CompositionLayerProjection::from_raw(xr::sys::CompositionLayerProjection {
                    next: ptr::from_ref(composition_layer_settings).cast(),
                    ..layer.into_raw()
                })
            }
        } else {
            layer
        }
    }
}
