//! Khronos hello_xr-style D3D11 client. Loads `balvr_xr_runtime.dll`, drives one stereo frame, and
//! checks that the compositor accepted the shared textures without SteamVR.

use std::{
    ffi::{CString, c_char, c_void},
    mem::{ManuallyDrop, size_of, zeroed},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use balvr_xr_runtime::{NegotiateLoaderInfo, NegotiateRuntimeRequest, xr_api as xr};
use windows::core::Interface;

fn main() {
    if let Err(error) = smoke() {
        eprintln!("BALVR OpenXR smoke test failed: {error}");
        std::process::exit(1);
    }
}

fn smoke() -> Result<(), String> {
    let exe_dir = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .parent()
        .ok_or("missing exe directory")?
        .to_owned();
    let mut compositor = Compositor::start(&exe_dir)?;
    let outcome = run_frame(&exe_dir);
    if outcome.is_ok() {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(3)
            && !compositor.log().contains("accepted frame")
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let log = compositor.log();
    compositor.stop();
    match outcome {
        Ok(()) => {
            if !log.contains("accepted frame") {
                return Err(format!(
                    "xrEndFrame returned, but the compositor did not accept a frame.\n{log}"
                ));
            }
            println!("BALVR OpenXR smoke test: D3D11 frame accepted without SteamVR");
            Ok(())
        }
        Err(error) => Err(format!("{error}\n{log}")),
    }
}

fn capture_pipe(pipe: &mut impl std::io::Read, log: &Mutex<String>) {
    let mut buffer = [0u8; 1024];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let text = String::from_utf8_lossy(&buffer[..n]);
                eprint!("{text}");
                log.lock().unwrap().push_str(&text);
            }
        }
    }
}

struct Compositor {
    child: Child,
    log: Arc<Mutex<String>>,
}

impl Compositor {
    fn start(exe_dir: &std::path::Path) -> Result<Self, String> {
        let exe = exe_dir.join("balvr_xr_compositor.exe");
        let mut child = Command::new(&exe)
            .current_dir(exe_dir)
            .env("PATH", encoder_dll_path())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to start {}: {error}", exe.display()))?;
        let log = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let log = Arc::clone(&log);
            std::thread::spawn(move || capture_pipe(&mut pipe, &log));
        }
        if let Some(mut pipe) = child.stdout.take() {
            let log = Arc::clone(&log);
            std::thread::spawn(move || capture_pipe(&mut pipe, &log));
        }
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(30) {
            if log.lock().unwrap().contains("compositor ready") {
                return Ok(Self { child, log });
            }
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                return Err(format!(
                    "compositor exited ({status}) before it was ready\n{}",
                    log.lock().unwrap()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        Err(format!(
            "compositor did not become ready\n{}",
            log.lock().unwrap()
        ))
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn encoder_dll_path() -> String {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let deps = manifest.join("../../deps");
    let extra = [
        deps.join("windows/libvpl/balvr_build/bin"),
        deps.join("pyrowave/install/bin"),
    ];
    let mut path = std::env::var("PATH").unwrap_or_default();
    for dir in extra {
        path = format!("{};{path}", dir.display());
    }
    path
}

fn run_frame(exe_dir: &std::path::Path) -> Result<(), String> {
    let dll = exe_dir.join("balvr_xr_runtime.dll");
    let wide: Vec<u16> = dll
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let module = unsafe {
        windows::Win32::System::LibraryLoader::LoadLibraryW(windows::core::PCWSTR(wide.as_ptr()))
    }
    .map_err(|error| format!("LoadLibrary {}: {error}", dll.display()))?;
    let negotiate = unsafe {
        windows::Win32::System::LibraryLoader::GetProcAddress(
            module,
            windows::core::PCSTR(b"xrNegotiateLoaderRuntimeInterface\0".as_ptr()),
        )
    }
    .ok_or("xrNegotiateLoaderRuntimeInterface missing")?;
    type NegotiateFn =
        unsafe extern "system" fn(*const NegotiateLoaderInfo, *mut NegotiateRuntimeRequest) -> i32;
    let negotiate: NegotiateFn = unsafe { std::mem::transmute(negotiate) };

    let loader = NegotiateLoaderInfo {
        struct_type: 1,
        struct_version: 1,
        struct_size: size_of::<NegotiateLoaderInfo>(),
        min_interface_version: 1,
        max_interface_version: 1,
        min_api_version: xr::CURRENT_API_VERSION,
        max_api_version: xr::CURRENT_API_VERSION,
    };
    let mut request = NegotiateRuntimeRequest {
        struct_type: 3,
        struct_version: 1,
        struct_size: size_of::<NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: 0,
        get_instance_proc_addr: None,
    };
    let code = unsafe { negotiate(&loader, &mut request) };
    if code != 0 {
        return Err(format!("loader negotiation returned {code}"));
    }
    let get = request
        .get_instance_proc_addr
        .ok_or("runtime did not return xrGetInstanceProcAddr")?;
    println!("loader negotiation succeeded");

    let create_instance = proc::<CreateInstance>(get, xr::Instance::NULL, "xrCreateInstance")?;
    let extensions = [
        c"XR_KHR_D3D11_enable".as_ptr(),
        c"XR_KHR_composition_layer_depth".as_ptr(),
    ];
    let mut app_name = [0i8; 128];
    write_name(&mut app_name, "BALVR OpenXR smoke");
    let info = xr::InstanceCreateInfo {
        ty: xr::StructureType::INSTANCE_CREATE_INFO,
        next: std::ptr::null(),
        create_flags: 0,
        application_info: xr::ApplicationInfo {
            application_name: app_name,
            application_version: 1,
            engine_name: [0; 128],
            engine_version: 0,
            api_version: xr::Version::from_raw(xr::CURRENT_API_VERSION),
        },
        enabled_api_layer_count: 0,
        enabled_api_layer_names: std::ptr::null(),
        enabled_extension_count: extensions.len() as u32,
        enabled_extension_names: extensions.as_ptr(),
    };
    let mut instance = xr::Instance::NULL;
    check("xrCreateInstance", unsafe {
        create_instance(&info, &mut instance)
    })?;

    let mut get_info: xr::SystemGetInfo = unsafe { zeroed() };
    get_info.ty = xr::StructureType::SYSTEM_GET_INFO;
    get_info.form_factor = xr::FormFactor::HEAD_MOUNTED_DISPLAY;
    let mut system = xr::SystemId::NULL;
    check("xrGetSystem", unsafe {
        proc::<GetSystem>(get, instance, "xrGetSystem")?(instance, &get_info, &mut system)
    })?;

    let mut requirements: xr::GraphicsRequirementsD3D11KHR = unsafe { zeroed() };
    requirements.ty = xr::StructureType::GRAPHICS_REQUIREMENTS_D3D11_KHR;
    check("xrGetD3D11GraphicsRequirementsKHR", unsafe {
        proc::<GetD3D11Requirements>(get, instance, "xrGetD3D11GraphicsRequirementsKHR")?(
            instance,
            system,
            &mut requirements,
        )
    })?;
    let (device, context) = create_device(&requirements.adapter_luid)?;
    let mut binding = xr::GraphicsBindingD3D11KHR {
        ty: xr::StructureType::GRAPHICS_BINDING_D3D11_KHR,
        next: std::ptr::null(),
        device: device.as_raw() as *mut c_void,
    };
    let mut session_info: xr::SessionCreateInfo = unsafe { zeroed() };
    session_info.ty = xr::StructureType::SESSION_CREATE_INFO;
    session_info.next = &mut binding as *mut _ as *const c_void;
    session_info.system_id = system;
    let mut session = xr::Session::NULL;
    check("xrCreateSession", unsafe {
        proc::<CreateSession>(get, instance, "xrCreateSession")?(
            instance,
            &session_info,
            &mut session,
        )
    })?;
    poll_until_ready(get, instance)?;

    let mut begin: xr::SessionBeginInfo = unsafe { zeroed() };
    begin.ty = xr::StructureType::SESSION_BEGIN_INFO;
    begin.primary_view_configuration_type = xr::ViewConfigurationType::PRIMARY_STEREO;
    check("xrBeginSession", unsafe {
        proc::<BeginSession>(get, instance, "xrBeginSession")?(session, &begin)
    })?;

    let mut view_count = 0u32;
    check("xrEnumerateViewConfigurationViews", unsafe {
        proc::<EnumerateViews>(get, instance, "xrEnumerateViewConfigurationViews")?(
            instance,
            system,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            0,
            &mut view_count,
            std::ptr::null_mut(),
        )
    })?;
    let mut views = vec![unsafe { zeroed::<xr::ViewConfigurationView>() }; view_count as usize];
    check("xrEnumerateViewConfigurationViews", unsafe {
        proc::<EnumerateViews>(get, instance, "xrEnumerateViewConfigurationViews")?(
            instance,
            system,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            view_count,
            &mut view_count,
            views.as_mut_ptr(),
        )
    })?;
    let width = views
        .first()
        .map(|view| view.recommended_image_rect_width)
        .unwrap_or(64);
    let height = views
        .first()
        .map(|view| view.recommended_image_rect_height)
        .unwrap_or(64);

    let mut space_info: xr::ReferenceSpaceCreateInfo = unsafe { zeroed() };
    space_info.ty = xr::StructureType::REFERENCE_SPACE_CREATE_INFO;
    space_info.reference_space_type = xr::ReferenceSpaceType::LOCAL;
    space_info.pose_in_reference_space.orientation.w = 1.0;
    let mut space = xr::Space::NULL;
    check("xrCreateReferenceSpace", unsafe {
        proc::<CreateReferenceSpace>(get, instance, "xrCreateReferenceSpace")?(
            session,
            &space_info,
            &mut space,
        )
    })?;

    check_depth_swapchain(get, instance, session)?;

    let mut swapchains = [xr::Swapchain::NULL, xr::Swapchain::NULL];
    let mut images = [Vec::new(), Vec::new()];
    for eye in 0..2 {
        let mut create: xr::SwapchainCreateInfo = unsafe { zeroed() };
        create.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
        create.usage_flags = xr::SwapchainUsageFlags::COLOR_ATTACHMENT;
        create.format = 29;
        create.sample_count = 1;
        create.width = width.max(1);
        create.height = height.max(1);
        create.face_count = 1;
        create.array_size = 1;
        create.mip_count = 1;
        check("xrCreateSwapchain", unsafe {
            proc::<CreateSwapchain>(get, instance, "xrCreateSwapchain")?(
                session,
                &create,
                &mut swapchains[eye],
            )
        })?;
        let mut count = 0u32;
        check("xrEnumerateSwapchainImages", unsafe {
            proc::<EnumerateImages>(get, instance, "xrEnumerateSwapchainImages")?(
                swapchains[eye],
                0,
                &mut count,
                std::ptr::null_mut(),
            )
        })?;
        images[eye] = vec![unsafe { zeroed::<xr::SwapchainImageD3D11KHR>() }; count as usize];
        for image in &mut images[eye] {
            image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D11_KHR;
        }
        check("xrEnumerateSwapchainImages", unsafe {
            proc::<EnumerateImages>(get, instance, "xrEnumerateSwapchainImages")?(
                swapchains[eye],
                count,
                &mut count,
                images[eye].as_mut_ptr() as *mut xr::SwapchainImageBaseHeader,
            )
        })?;
    }

    let mut wait_info: xr::FrameWaitInfo = unsafe { zeroed() };
    wait_info.ty = xr::StructureType::FRAME_WAIT_INFO;
    let mut frame_state: xr::FrameState = unsafe { zeroed() };
    check("xrWaitFrame", unsafe {
        proc::<WaitFrame>(get, instance, "xrWaitFrame")?(session, &wait_info, &mut frame_state)
    })?;
    let mut begin_info: xr::FrameBeginInfo = unsafe { zeroed() };
    begin_info.ty = xr::StructureType::FRAME_BEGIN_INFO;
    check("xrBeginFrame", unsafe {
        proc::<BeginFrame>(get, instance, "xrBeginFrame")?(session, &begin_info)
    })?;

    let mut locate: xr::ViewLocateInfo = unsafe { zeroed() };
    locate.ty = xr::StructureType::VIEW_LOCATE_INFO;
    locate.view_configuration_type = xr::ViewConfigurationType::PRIMARY_STEREO;
    locate.display_time = frame_state.predicted_display_time;
    locate.space = space;
    let mut view_state: xr::ViewState = unsafe { zeroed() };
    let mut located = [unsafe { zeroed::<xr::View>() }, unsafe { zeroed() }];
    let mut located_count = 0u32;
    check("xrLocateViews", unsafe {
        proc::<LocateViews>(get, instance, "xrLocateViews")?(
            session,
            &locate,
            &mut view_state,
            2,
            &mut located_count,
            located.as_mut_ptr(),
        )
    })?;

    let mut projection_views = [unsafe { zeroed::<xr::CompositionLayerProjectionView>() }; 2];
    for eye in 0..2 {
        let mut index = 0u32;
        check("xrAcquireSwapchainImage", unsafe {
            proc::<AcquireImage>(get, instance, "xrAcquireSwapchainImage")?(
                swapchains[eye],
                std::ptr::null(),
                &mut index,
            )
        })?;
        let mut image_wait: xr::SwapchainImageWaitInfo = unsafe { zeroed() };
        image_wait.ty = xr::StructureType::SWAPCHAIN_IMAGE_WAIT_INFO;
        image_wait.timeout = xr::Duration::from_nanos(1_000_000_000);
        check("xrWaitSwapchainImage", unsafe {
            proc::<WaitImage>(get, instance, "xrWaitSwapchainImage")?(swapchains[eye], &image_wait)
        })?;
        clear_magenta(&device, &context, images[eye][index as usize].texture)?;
        check("xrReleaseSwapchainImage", unsafe {
            proc::<ReleaseImage>(get, instance, "xrReleaseSwapchainImage")?(
                swapchains[eye],
                std::ptr::null(),
            )
        })?;
        projection_views[eye].ty = xr::StructureType::COMPOSITION_LAYER_PROJECTION_VIEW;
        projection_views[eye].pose = located[eye].pose;
        projection_views[eye].fov = located[eye].fov;
        projection_views[eye].sub_image.swapchain = swapchains[eye];
        projection_views[eye].sub_image.image_rect.extent.width = width as i32;
        projection_views[eye].sub_image.image_rect.extent.height = height as i32;
    }

    let layer = xr::CompositionLayerProjection {
        ty: xr::StructureType::COMPOSITION_LAYER_PROJECTION,
        next: std::ptr::null(),
        layer_flags: 0,
        space,
        view_count: 2,
        views: projection_views.as_ptr(),
    };
    let header =
        &layer as *const xr::CompositionLayerProjection as *const xr::CompositionLayerBaseHeader;
    let layers = [header];
    let end = xr::FrameEndInfo {
        ty: xr::StructureType::FRAME_END_INFO,
        next: std::ptr::null(),
        display_time: frame_state.predicted_display_time,
        environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
        layer_count: 1,
        layers: layers.as_ptr(),
    };
    check("xrEndFrame", unsafe {
        proc::<EndFrame>(get, instance, "xrEndFrame")?(session, &end)
    })?;
    let destroy = proc::<DestroySwapchain>(get, instance, "xrDestroySwapchain")?;
    for swapchain in swapchains {
        check("xrDestroySwapchain", unsafe { destroy(swapchain) })?;
    }
    Ok(())
}

fn check_depth_swapchain(
    get: unsafe extern "system" fn(
        xr::Instance,
        *const c_char,
        *mut Option<xr::pfn::VoidFunction>,
    ) -> xr::Result,
    instance: xr::Instance,
    session: xr::Session,
) -> Result<(), String> {
    let mut info: xr::SwapchainCreateInfo = unsafe { zeroed() };
    info.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
    info.usage_flags = xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT;
    info.format = 40; // DXGI_FORMAT_D32_FLOAT
    info.width = 64;
    info.height = 64;
    info.sample_count = 1;
    info.face_count = 1;
    info.array_size = 1;
    info.mip_count = 1;
    let mut chain = xr::Swapchain::NULL;
    check("create depth swapchain", unsafe {
        proc::<CreateSwapchain>(get, instance, "xrCreateSwapchain")?(session, &info, &mut chain)
    })?;
    let acquire = proc::<AcquireImage>(get, instance, "xrAcquireSwapchainImage")?;
    let wait = proc::<WaitImage>(get, instance, "xrWaitSwapchainImage")?;
    let release = proc::<ReleaseImage>(get, instance, "xrReleaseSwapchainImage")?;
    let wait_info = xr::SwapchainImageWaitInfo {
        ty: xr::StructureType::SWAPCHAIN_IMAGE_WAIT_INFO,
        next: std::ptr::null(),
        timeout: xr::Duration::from_nanos(100_000_000),
    };
    // There are three images. Releasing depth to the color compositor's mutex key makes the
    // fourth wait time out because the compositor never consumes those depth images.
    for _ in 0..4 {
        let mut index = 0;
        check("acquire depth image", unsafe {
            acquire(chain, std::ptr::null(), &mut index)
        })?;
        check("wait for depth image", unsafe { wait(chain, &wait_info) })?;
        check("release depth image", unsafe {
            release(chain, std::ptr::null())
        })?;
    }
    check("destroy depth swapchain", unsafe {
        proc::<DestroySwapchain>(get, instance, "xrDestroySwapchain")?(chain)
    })
}

fn poll_until_ready(
    get: unsafe extern "system" fn(
        xr::Instance,
        *const c_char,
        *mut Option<xr::pfn::VoidFunction>,
    ) -> xr::Result,
    instance: xr::Instance,
) -> Result<(), String> {
    // Reborrow the proc address through the same loader function. The runtime queues IDLE then
    // READY as soon as the session exists.
    let poll = proc::<PollEvent>(get, instance, "xrPollEvent")?;
    let mut saw_ready = false;
    for _ in 0..8 {
        let mut event: xr::EventDataBuffer = unsafe { zeroed() };
        let code = unsafe { poll(instance, &mut event) };
        if code == xr::Result::EVENT_UNAVAILABLE {
            break;
        }
        check("xrPollEvent", code)?;
        if event.ty == xr::StructureType::EVENT_DATA_SESSION_STATE_CHANGED {
            let state = unsafe {
                &*(&event as *const xr::EventDataBuffer as *const xr::EventDataSessionStateChanged)
            };
            if state.state == xr::SessionState::READY {
                saw_ready = true;
            }
        }
    }
    if saw_ready {
        Ok(())
    } else {
        Err("session did not reach READY".to_owned())
    }
}

fn clear_magenta(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    texture: *mut c_void,
) -> Result<(), String> {
    use windows::{Win32::Graphics::Direct3D11::ID3D11Texture2D, core::Interface};
    if texture.is_null() {
        return Err("swapchain image is null".to_owned());
    }
    let borrowed = unsafe { ID3D11Texture2D::from_raw(texture as *mut _) };
    let texture = borrowed.clone();
    let _keep_runtime_ref = ManuallyDrop::new(borrowed);
    let mut view = None;
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut view)) }
        .map_err(|error| format!("CreateRenderTargetView: {error}"))?;
    let view = view.ok_or("null render target")?;
    let color = [1.0f32, 0.0, 1.0, 1.0];
    unsafe { context.ClearRenderTargetView(&view, &color) };
    unsafe { context.Flush() };
    Ok(())
}

fn create_device(
    luid: &xr::Luid,
) -> Result<
    (
        windows::Win32::Graphics::Direct3D11::ID3D11Device,
        windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    ),
    String,
> {
    use windows::Win32::Graphics::{
        Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
        Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice},
        Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
    };
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
        .map_err(|error| format!("CreateDXGIFactory1: {error}"))?;
    let mut chosen = None;
    let mut index = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        let desc = unsafe { adapter.GetDesc1() }.map_err(|error| error.to_string())?;
        if desc.AdapterLuid.LowPart == luid.low_part && desc.AdapterLuid.HighPart == luid.high_part
        {
            chosen = Some(adapter);
            break;
        }
        index += 1;
    }
    let adapter = chosen.ok_or_else(|| {
        format!(
            "no DXGI adapter matches compositor LUID {:08x}:{:08x}",
            luid.high_part, luid.low_part
        )
    })?;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|error| format!("D3D11CreateDevice: {error}"))?;
    Ok((
        device.ok_or("D3D11CreateDevice returned a null device")?,
        context.ok_or("D3D11CreateDevice returned a null context")?,
    ))
}

fn write_name(dst: &mut [i8], text: &str) {
    for (slot, byte) in dst.iter_mut().zip(text.bytes()) {
        *slot = byte as i8;
    }
}

fn check(name: &str, result: xr::Result) -> Result<(), String> {
    if result == xr::Result::SUCCESS {
        Ok(())
    } else {
        Err(format!("{name} returned {}", result.into_raw()))
    }
}

fn proc<T: Copy>(
    get: unsafe extern "system" fn(
        xr::Instance,
        *const c_char,
        *mut Option<xr::pfn::VoidFunction>,
    ) -> xr::Result,
    instance: xr::Instance,
    name: &str,
) -> Result<T, String> {
    let c_name = CString::new(name).unwrap();
    let mut slot = None;
    let code = unsafe { get(instance, c_name.as_ptr(), &mut slot) };
    let Some(function) = slot else {
        return Err(format!("{name} unavailable ({})", code.into_raw()));
    };
    if size_of::<T>() != size_of::<xr::pfn::VoidFunction>() {
        return Err(format!("{name} pointer size mismatch"));
    }
    Ok(unsafe { std::mem::transmute_copy(&function) })
}

type CreateInstance =
    unsafe extern "system" fn(*const xr::InstanceCreateInfo, *mut xr::Instance) -> xr::Result;
type GetSystem = unsafe extern "system" fn(
    xr::Instance,
    *const xr::SystemGetInfo,
    *mut xr::SystemId,
) -> xr::Result;
type GetD3D11Requirements = unsafe extern "system" fn(
    xr::Instance,
    xr::SystemId,
    *mut xr::GraphicsRequirementsD3D11KHR,
) -> xr::Result;
type CreateSession = unsafe extern "system" fn(
    xr::Instance,
    *const xr::SessionCreateInfo,
    *mut xr::Session,
) -> xr::Result;
type BeginSession =
    unsafe extern "system" fn(xr::Session, *const xr::SessionBeginInfo) -> xr::Result;
type EnumerateViews = unsafe extern "system" fn(
    xr::Instance,
    xr::SystemId,
    xr::ViewConfigurationType,
    u32,
    *mut u32,
    *mut xr::ViewConfigurationView,
) -> xr::Result;
type CreateReferenceSpace = unsafe extern "system" fn(
    xr::Session,
    *const xr::ReferenceSpaceCreateInfo,
    *mut xr::Space,
) -> xr::Result;
type CreateSwapchain = unsafe extern "system" fn(
    xr::Session,
    *const xr::SwapchainCreateInfo,
    *mut xr::Swapchain,
) -> xr::Result;
type DestroySwapchain = unsafe extern "system" fn(xr::Swapchain) -> xr::Result;
type EnumerateImages = unsafe extern "system" fn(
    xr::Swapchain,
    u32,
    *mut u32,
    *mut xr::SwapchainImageBaseHeader,
) -> xr::Result;
type WaitFrame = unsafe extern "system" fn(
    xr::Session,
    *const xr::FrameWaitInfo,
    *mut xr::FrameState,
) -> xr::Result;
type BeginFrame = unsafe extern "system" fn(xr::Session, *const xr::FrameBeginInfo) -> xr::Result;
type LocateViews = unsafe extern "system" fn(
    xr::Session,
    *const xr::ViewLocateInfo,
    *mut xr::ViewState,
    u32,
    *mut u32,
    *mut xr::View,
) -> xr::Result;
type AcquireImage = unsafe extern "system" fn(xr::Swapchain, *const c_void, *mut u32) -> xr::Result;
type WaitImage =
    unsafe extern "system" fn(xr::Swapchain, *const xr::SwapchainImageWaitInfo) -> xr::Result;
type ReleaseImage = unsafe extern "system" fn(xr::Swapchain, *const c_void) -> xr::Result;
type EndFrame = unsafe extern "system" fn(xr::Session, *const xr::FrameEndInfo) -> xr::Result;
type PollEvent = unsafe extern "system" fn(xr::Instance, *mut xr::EventDataBuffer) -> xr::Result;

trait EncodeWide {
    fn encode_wide(&self) -> std::os::windows::ffi::EncodeWide<'_>;
}
impl EncodeWide for std::ffi::OsStr {
    fn encode_wide(&self) -> std::os::windows::ffi::EncodeWide<'_> {
        std::os::windows::ffi::OsStrExt::encode_wide(self)
    }
}
