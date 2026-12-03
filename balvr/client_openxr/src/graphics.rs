use ash::vk::{self, Handle as _};
use balvr_common::glam::{UVec2, Vec2};
use balvr_graphics::{GraphicsContext, PanelSwapchainImage, VulkanInitHooks};
use balvr_session::ClientsidePostProcessingConfig;
use openxr as xr;
use openxr::sys::Handle as _;
use std::{
    ffi::CString,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

/// Creates the shared native Vulkan graphics context bound to `xr_instance` and `xr_system`,
/// using `XR_KHR_vulkan_enable2` when available and falling back to legacy `XR_KHR_vulkan_enable`.
pub fn create_graphics_context(
    xr_instance: &xr::Instance,
    xr_system: xr::SystemId,
) -> Result<GraphicsContext, String> {
    let reqs = xr_instance
        .graphics_requirements::<xr::Vulkan>(xr_system)
        .map_err(|e| format!("OpenXR Vulkan graphics requirements failed: {e}"))?;

    // Target Vulkan 1.1+ clamped within the runtime's supported range.
    let min_ver = vk::make_api_version(
        0,
        reqs.min_api_version_supported.major() as u32,
        reqs.min_api_version_supported.minor() as u32,
        0,
    );
    let max_ver = vk::make_api_version(
        0,
        reqs.max_api_version_supported.major() as u32,
        reqs.max_api_version_supported.minor() as u32,
        0,
    );
    let api_version = vk::API_VERSION_1_3.min(max_ver).max(min_ver);

    let use_enable2 = xr_instance.exts().khr_vulkan_enable2.is_some();
    let (extra_instance_extensions, extra_device_extensions) = if use_enable2 {
        (Vec::new(), Vec::new())
    } else {
        let inst_str = xr_instance
            .vulkan_legacy_instance_extensions(xr_system)
            .map_err(|e| format!("vulkan_legacy_instance_extensions failed: {e}"))?;
        let dev_str = xr_instance
            .vulkan_legacy_device_extensions(xr_system)
            .map_err(|e| format!("vulkan_legacy_device_extensions failed: {e}"))?;
        let parse = |s: &str| {
            s.split_whitespace()
                .filter_map(|name| CString::new(name).ok())
                .collect::<Vec<_>>()
        };
        (parse(&inst_str), parse(&dev_str))
    };

    let mut create_instance = |entry: &ash::Entry,
                               info: &vk::InstanceCreateInfo<'_>|
     -> Result<vk::Instance, String> {
        if use_enable2 {
            let get_proc = unsafe { std::mem::transmute(entry.static_fn().get_instance_proc_addr) };
            let raw = unsafe {
                xr_instance.create_vulkan_instance(xr_system, get_proc, ptr::from_ref(info).cast())
            }
            .map_err(|e| format!("xrCreateVulkanInstanceKHR failed: {e}"))?
            .map_err(|vk_res| format!("xrCreateVulkanInstanceKHR returned VkResult {vk_res}"))?;
            Ok(vk::Instance::from_raw(raw as u64))
        } else {
            let instance = unsafe { entry.create_instance(info, None) }
                .map_err(|e| format!("vkCreateInstance failed: {e:?}"))?;
            Ok(instance.handle())
        }
    };

    let mut get_physical_device =
        |vk_instance: vk::Instance| -> Result<vk::PhysicalDevice, String> {
            let raw = unsafe {
                xr_instance.vulkan_graphics_device(xr_system, vk_instance.as_raw() as *const _)
            }
            .map_err(|e| format!("xrGetVulkanGraphicsDevice failed: {e}"))?;
            Ok(vk::PhysicalDevice::from_raw(raw as u64))
        };

    let mut create_device = |entry: &ash::Entry,
                             vk_instance: &ash::Instance,
                             phys: vk::PhysicalDevice,
                             info: &vk::DeviceCreateInfo<'_>|
     -> Result<vk::Device, String> {
        if use_enable2 {
            let get_proc = unsafe { std::mem::transmute(entry.static_fn().get_instance_proc_addr) };
            let raw = unsafe {
                xr_instance.create_vulkan_device(
                    xr_system,
                    get_proc,
                    phys.as_raw() as *const _,
                    ptr::from_ref(info).cast(),
                )
            }
            .map_err(|e| format!("xrCreateVulkanDeviceKHR failed: {e}"))?
            .map_err(|vk_res| format!("xrCreateVulkanDeviceKHR returned VkResult {vk_res}"))?;
            Ok(vk::Device::from_raw(raw as u64))
        } else {
            let device = unsafe { vk_instance.create_device(phys, info, None) }
                .map_err(|e| format!("vkCreateDevice failed: {e:?}"))?;
            Ok(device.handle())
        }
    };

    GraphicsContext::new_vulkan(VulkanInitHooks {
        api_version,
        extra_instance_extensions,
        extra_device_extensions,
        create_instance: &mut create_instance,
        get_physical_device: &mut get_physical_device,
        create_device: &mut create_device,
    })
}

pub fn session_create_info(ctx: &GraphicsContext) -> xr::vulkan::SessionCreateInfo {
    xr::vulkan::SessionCreateInfo {
        instance: ctx.vk_instance().as_raw() as *const _,
        physical_device: ctx.vk_physical_device().as_raw() as *const _,
        device: ctx.vk_device().as_raw() as *const _,
        queue_family_index: ctx.vk_queue_family_index(),
        queue_index: ctx.vk_queue_index(),
    }
}

pub fn swapchain_format(session: &xr::Session<xr::Vulkan>, enable_hdr: bool) -> xr::Result<i64> {
    let formats: Vec<i64> = session
        .enumerate_swapchain_formats()?
        .into_iter()
        .map(i64::from)
        .collect();
    Ok(balvr_graphics::choose_swapchain_format(
        &formats, enable_hdr,
    ))
}

/// Creates a foveation profile whose full-resolution region follows the runtime's eye tracker.
/// Returns `None` without `XR_META_foveation_eye_tracked` or on a system whose eye tracker cannot
/// drive swapchain foveation, so callers never fall back to fixed center-locked blur by accident.
pub fn create_eye_tracked_foveation_profile(
    session: &xr::Session<xr::Vulkan>,
    level: xr::FoveationLevelFB,
    dynamic: bool,
) -> Option<xr::FoveationProfileFB> {
    let instance = session.instance();
    let exts = instance.exts();
    let Some(fp) = exts.fb_foveation.as_ref() else {
        balvr_common::warn!("Eye-tracked foveation unavailable: XR_FB_foveation not enabled");
        return None;
    };
    if exts.fb_foveation_configuration.is_none()
        || exts.fb_swapchain_update_state.is_none()
        || exts.meta_foveation_eye_tracked.is_none()
        || exts.fb_foveation_vulkan.is_none()
    {
        balvr_common::warn!(
            "Eye-tracked foveation unavailable: missing OpenXR extension \
             (config={}, update_state={}, meta_eye_tracked={}, fb_vulkan={})",
            exts.fb_foveation_configuration.is_some(),
            exts.fb_swapchain_update_state.is_some(),
            exts.meta_foveation_eye_tracked.is_some(),
            exts.fb_foveation_vulkan.is_some(),
        );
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
        balvr_common::warn!(
            "Eye-tracked foveation unavailable: xrGetSystemProperties returned {code:?}, \
             supports_foveation_eye_tracked={}",
            eye_tracked_props.supports_foveation_eye_tracked != xr::sys::FALSE,
        );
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
    let mut last_err = None;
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
            balvr_common::info!(
                "Created eye-tracked Vulkan foveation profile (level={level:?}, dynamic={dynamic:?})"
            );
            return Some(unsafe { xr::FoveationProfileFB::from_raw(instance.clone(), handle) });
        }
        last_err = Some((dynamic, code));
    }
    balvr_common::warn!(
        "Eye-tracked foveation unavailable: xrCreateFoveationProfileFB failed (last={last_err:?})"
    );
    None
}

/// Queries the runtime's per-eye gaze centers (`[-1, 1]` OpenXR NDC) for eye-tracked app-driven
/// Vulkan fragment density maps when FFE center shifts are not driving the map.
pub fn get_eye_tracked_foveation_centers(session: &xr::Session<xr::Vulkan>) -> Option<[Vec2; 2]> {
    static LOGGED_FIRST_QUERY: AtomicBool = AtomicBool::new(false);
    static LOGGED_FIRST_NONZERO: AtomicBool = AtomicBool::new(false);

    let ext = session
        .instance()
        .exts()
        .meta_foveation_eye_tracked
        .as_ref()?;
    let mut state = xr::sys::FoveationEyeTrackedStateMETA {
        ty: xr::sys::FoveationEyeTrackedStateMETA::TYPE,
        next: ptr::null_mut(),
        foveation_center: [xr::Vector2f { x: 0.0, y: 0.0 }; 2],
        flags: xr::sys::FoveationEyeTrackedStateFlagsMETA::EMPTY,
    };
    let code = unsafe { (ext.get_foveation_eye_tracked_state)(session.as_raw(), &mut state) };
    let valid = xr_ok(code).is_ok()
        && state
            .flags
            .contains(xr::sys::FoveationEyeTrackedStateFlagsMETA::VALID);
    let centers = [
        Vec2::new(state.foveation_center[0].x, state.foveation_center[0].y),
        Vec2::new(state.foveation_center[1].x, state.foveation_center[1].y),
    ];

    if !LOGGED_FIRST_QUERY.load(Ordering::Relaxed)
        && !LOGGED_FIRST_QUERY.swap(true, Ordering::Relaxed)
    {
        balvr_common::info!(
            "First xrGetFoveationEyeTrackedStateMETA: code={code:?}, valid={valid}, \
             L=({:.3}, {:.3}), R=({:.3}, {:.3})",
            centers[0].x,
            centers[0].y,
            centers[1].x,
            centers[1].y,
        );
    }
    if valid
        && (centers[0].length_squared() > 1e-4 || centers[1].length_squared() > 1e-4)
        && !LOGGED_FIRST_NONZERO.load(Ordering::Relaxed)
        && !LOGGED_FIRST_NONZERO.swap(true, Ordering::Relaxed)
    {
        balvr_common::info!(
            "First non-zero eye-tracked FDM center: L=({:.3}, {:.3}), R=({:.3}, {:.3})",
            centers[0].x,
            centers[0].y,
            centers[1].x,
            centers[1].y,
        );
    }

    valid.then_some(centers)
}

pub fn create_swapchain(
    session: &xr::Session<xr::Vulkan>,
    gfx_ctx: &GraphicsContext,
    resolution: UVec2,
    format: i64,
    foveation: Option<&xr::FoveationProfileFB>,
) -> xr::Result<xr::Swapchain<xr::Vulkan>> {
    create_swapchain_foveated(session, gfx_ctx, resolution, format, foveation)
        .map(|(swapchain, _)| swapchain)
}

/// Creates a 2D swapchain suitable for `CompositionLayerQuad` fast-path copies (`TRANSFER_DST`
/// + `COLOR_ATTACHMENT` + `SAMPLED`).
pub fn create_quad_swapchain(
    session: &xr::Session<xr::Vulkan>,
    resolution: UVec2,
    format: i64,
) -> xr::Result<xr::Swapchain<xr::Vulkan>> {
    let swapchain_info = xr::SwapchainCreateInfo {
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
            | xr::SwapchainUsageFlags::SAMPLED
            | xr::SwapchainUsageFlags::TRANSFER_DST,
        format: format as u32,
        sample_count: 1,
        width: resolution.x,
        height: resolution.y,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    session.create_swapchain(&swapchain_info)
}

pub fn create_swapchain_foveated(
    session: &xr::Session<xr::Vulkan>,
    gfx_ctx: &GraphicsContext,
    resolution: UVec2,
    format: i64,
    foveation: Option<&xr::FoveationProfileFB>,
) -> xr::Result<(xr::Swapchain<xr::Vulkan>, bool)> {
    // Vulkan foveated swapchains require XR_FB_foveation_vulkan + VK_EXT_fragment_density_map.
    if let Some(profile) = foveation
        && gfx_ctx.supports_fragment_density_map()
        && session.instance().exts().fb_foveation_vulkan.is_some()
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
        balvr_common::error!("Failed to apply the Vulkan foveation profile ({code:?})");
        drop(swapchain);
    }

    let swapchain_info = xr::SwapchainCreateInfo {
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
        format: format as u32,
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

/// Enumerates Vulkan swapchain images together with their optional `XR_FB_foveation_vulkan`
/// fragment density map images.
pub fn enumerate_panel_swapchain_images(
    swapchain: &xr::Swapchain<xr::Vulkan>,
    foveated: bool,
) -> xr::Result<Vec<PanelSwapchainImage>> {
    if !foveated {
        return Ok(swapchain
            .enumerate_images()?
            .into_iter()
            .map(|color_image| PanelSwapchainImage {
                color_image,
                foveation_image: 0,
                foveation_size: UVec2::ZERO,
            })
            .collect());
    }

    let fp = swapchain.instance().fp().enumerate_swapchain_images;
    let mut count = 0u32;
    let code = unsafe { fp(swapchain.as_raw(), 0, &mut count, ptr::null_mut()) };
    xr_ok(code)?;

    let mut fdm_images = vec![
        xr::sys::SwapchainImageFoveationVulkanFB {
            ty: xr::sys::SwapchainImageFoveationVulkanFB::TYPE,
            next: ptr::null_mut(),
            image: 0,
            width: 0,
            height: 0,
        };
        count as usize
    ];
    let mut vk_images: Vec<xr::sys::SwapchainImageVulkanKHR> = fdm_images
        .iter_mut()
        .map(|fdm| xr::sys::SwapchainImageVulkanKHR {
            ty: xr::sys::SwapchainImageVulkanKHR::TYPE,
            next: (fdm as *mut xr::sys::SwapchainImageFoveationVulkanFB).cast(),
            image: 0,
        })
        .collect();

    let code = unsafe {
        fp(
            swapchain.as_raw(),
            count,
            &mut count,
            vk_images.as_mut_ptr().cast(),
        )
    };
    xr_ok(code)?;

    Ok(vk_images
        .into_iter()
        .zip(fdm_images)
        .map(|(color, fdm)| PanelSwapchainImage {
            color_image: color.image,
            foveation_image: fdm.image,
            foveation_size: UVec2::new(fdm.width, fdm.height),
        })
        .collect())
}

fn xr_ok(result: xr::sys::Result) -> xr::Result<()> {
    if result.into_raw() >= 0 {
        Ok(())
    } else {
        Err(result)
    }
}

fn create_swapchain_with_foveation(
    session: &xr::Session<xr::Vulkan>,
    resolution: UVec2,
    format: i64,
) -> xr::Result<xr::Swapchain<xr::Vulkan>> {
    let mut foveation_info = xr::sys::SwapchainCreateInfoFoveationFB {
        ty: xr::sys::SwapchainCreateInfoFoveationFB::TYPE,
        next: ptr::null_mut(),
        flags: xr::sys::SwapchainCreateFoveationFlagsFB::FRAGMENT_DENSITY_MAP,
    };
    let info = xr::sys::SwapchainCreateInfo {
        ty: xr::sys::SwapchainCreateInfo::TYPE,
        next: &mut foveation_info as *mut _ as *mut _,
        create_flags: xr::sys::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
        format,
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

/// Acquires a swapchain image and waits until the compositor finishes reading it.
///
/// Uses `xr::Duration::INFINITE` so `openxr::Swapchain::wait_image` (whose `cvt()` treats
/// positive `XR_TIMEOUT_EXPIRED` as `Ok(())`) can never return while the compositor still owns
/// the image. On error, `release_image` is not called because OpenXR forbids releasing an
/// unwaited image and `openxr::Swapchain::release_image` asserts that `wait_image` succeeded.
pub fn acquire_swapchain_image(swapchain: &mut xr::Swapchain<xr::Vulkan>) -> xr::Result<u32> {
    let index = swapchain.acquire_image()?;
    swapchain.wait_image(xr::Duration::INFINITE)?;
    Ok(index)
}

pub struct ProjectionLayerAlphaConfig {
    pub premultiplied: bool,
}

pub struct ProjectionLayerBuilder<'a> {
    reference_space: &'a xr::Space,
    layers: [xr::CompositionLayerProjectionView<'a, xr::Vulkan>; 2],
    alpha: Option<ProjectionLayerAlphaConfig>,
    composition_layer_settings: Option<xr::sys::CompositionLayerSettingsFB>,
}

impl<'a> ProjectionLayerBuilder<'a> {
    pub fn new(
        reference_space: &'a xr::Space,
        layers: [xr::CompositionLayerProjectionView<'a, xr::Vulkan>; 2],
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

    pub fn build(&self) -> xr::CompositionLayerProjection<'_, xr::Vulkan> {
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
