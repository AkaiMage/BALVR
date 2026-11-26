//! Khronos hello_xr-style D3D11 client. Loads `balvr_xr_runtime.dll`, drives one stereo frame, and
//! checks that the compositor accepted the shared textures without SteamVR. A stand-in for the
//! driver's headset session serves a fixed eye gaze, which the game must locate through
//! XR_EXT_eye_gaze_interaction.
//!
//! `--live-gaze` skips the stand-in and talks to the running driver instead: with SteamVR up and
//! the headset streaming, it shows a magenta view for 20 s and prints where the eyes look.

use std::{
    ffi::{CString, c_char, c_void},
    fs::File,
    mem::{ManuallyDrop, size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use balvr_common::{
    Pose, ViewParams,
    glam::{Quat, Vec3},
    openxr_session::{self, SessionSnapshot},
};
use balvr_xr_runtime::{NegotiateLoaderInfo, NegotiateRuntimeRequest, xr_api as xr};
use windows::core::Interface;

fn main() {
    if let Err(error) = smoke() {
        eprintln!("BALVR OpenXR smoke test failed: {error}");
        std::process::exit(1);
    }
}

/// How long `--live-gaze` prints the headset's gaze, and how often.
const LIVE_GAZE_DURATION: Duration = Duration::from_secs(20);
const LIVE_GAZE_PRINT_INTERVAL: Duration = Duration::from_millis(100);

fn smoke() -> Result<(), String> {
    let exe_dir = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .parent()
        .ok_or("missing exe directory")?
        .to_owned();
    // With --live-gaze the compositor talks to the running driver, so the headset's real gaze
    // comes through, and the tool renders for a while and prints it.
    let live_gaze = std::env::args().any(|arg| arg == "--live-gaze");
    let d3d12_only = std::env::args().any(|arg| arg == "--d3d12");
    if !live_gaze {
        start_fake_driver()?;
    }
    let mut compositor = Compositor::start(&exe_dir)?;
    let outcome = if d3d12_only {
        run_d3d12_frame(&exe_dir)
    } else if live_gaze {
        run_frame(&exe_dir, true)
    } else {
        run_frame(&exe_dir, false).and_then(|()| run_d3d12_frame(&exe_dir))
    };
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
            println!(
                "BALVR OpenXR smoke test: {} frames accepted and eye gaze located{}",
                if d3d12_only {
                    "D3D12"
                } else if live_gaze {
                    "D3D11"
                } else {
                    "D3D11 + D3D12"
                },
                if live_gaze {
                    " from the headset"
                } else {
                    " without SteamVR"
                }
            );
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

fn gaze_pose() -> Pose {
    Pose {
        orientation: Quat::from_rotation_y(0.3),
        position: Vec3::new(0.01, 1.6, -0.02),
    }
}

fn fake_hand_skeleton() -> [Pose; 26] {
    let mut joints = [Pose::IDENTITY; 26];
    for (i, joint) in joints.iter_mut().enumerate() {
        joint.position = Vec3::new(-0.2 + i as f32 * 0.005, 1.1, -0.35);
    }
    joints
}

fn fake_snapshot() -> SessionSnapshot {
    SessionSnapshot {
        stamp_ns: 1,
        head: Pose::IDENTITY,
        head_linear_velocity: [0.0; 3],
        head_angular_velocity: [0.0; 3],
        views: [ViewParams::DUMMY; 2],
        left_hand: None,
        right_hand: None,
        left_hand_aim: None,
        right_hand_aim: None,
        left_hand_skeleton: Some(fake_hand_skeleton()),
        right_hand_skeleton: None,
        buttons: Vec::new(),
        photon_ns: 0,
        // No stream size, so the compositor keeps the encoder it started with.
        eye_w: 0,
        eye_h: 0,
        refresh_hz: 0.0,
        offered_refresh_rates: vec![72.0, 90.0],
        codec: 0,
        bitrate_bps: 0,
        framerate: 0.0,
        params_updated: false,
        request_idr: false,
        streaming: true,
        emulated_w: 0,
        emulated_h: 0,
        h264_profile: 0,
        use_10bit: false,
        encoding_gamma: 1.0,
        enable_hdr: false,
        decoder_max_level: 0,
        decoder_high_tier: false,
        decoder_max_bitrate: 0,
        foveated: None,
        foveation_centers: None,
        eye_gaze: Some(gaze_pose()),
        foveal_inset_size: 0,
        foveal_inset_bitrate_bps: 0,
        next_vsync_ns: 0,
        color_correction: None,
        game_eye_gaze: true,
        settings_hash: 0,
        vr_occlusion_quads: Vec::new(),
        vr_pc_overlay_quads: Vec::new(),
    }
}

/// One instance of the driver's session pipe. The first one fails when a real driver owns it.
fn create_session_pipe(first: bool) -> Result<File, String> {
    use windows::{
        Win32::{
            Foundation::INVALID_HANDLE_VALUE,
            Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
            System::Pipes::{CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT},
        },
        core::PCWSTR,
    };
    let name: Vec<u16> = openxr_session::PIPE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut mode = PIPE_ACCESS_DUPLEX;
    if first {
        mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            4,
            64 * 1024,
            64 * 1024,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "cannot own the driver session pipe (is SteamVR running?): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { File::from_raw_handle(handle.0 as *mut c_void) })
}

/// Answers the compositor the way the driver does: a snapshot with the gaze, and an
/// acknowledgement for everything else.
fn start_fake_driver() -> Result<(), String> {
    let mut pipe = create_session_pipe(true)?;
    std::thread::spawn(move || {
        use windows::Win32::{
            Foundation::{ERROR_PIPE_CONNECTED, HANDLE},
            System::Pipes::ConnectNamedPipe,
        };
        loop {
            if let Err(error) = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) }
                && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
            {
                return;
            }
            let connected = pipe;
            std::thread::spawn(move || serve_fake_driver(connected));
            match create_session_pipe(false) {
                Ok(next) => pipe = next,
                Err(_) => return,
            }
        }
    });
    Ok(())
}

fn serve_fake_driver(mut pipe: File) {
    let mut payload = Vec::new();
    while let Ok(tag) =
        openxr_session::read_framed(&mut pipe, &mut payload, openxr_session::MAX_PAYLOAD)
    {
        let response = if tag == openxr_session::SNAPSHOT {
            openxr_session::encode_snapshot(&fake_snapshot())
        } else {
            vec![1]
        };
        if openxr_session::write_packet(&mut pipe, tag, &response).is_err() {
            return;
        }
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

fn run_frame(exe_dir: &std::path::Path, live_gaze: bool) -> Result<(), String> {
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
        c"XR_EXT_local_floor".as_ptr(),
        c"XR_EXT_eye_gaze_interaction".as_ptr(),
        c"XR_EXT_hand_tracking".as_ptr(),
        c"XR_KHR_visibility_mask".as_ptr(),
        c"XR_FB_display_refresh_rate".as_ptr(),
        c"XR_BD_controller_interaction".as_ptr(),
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
    check_eye_gaze_support(get, instance, system)?;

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
    let quad_chain = if !live_gaze {
        check_section3_extensions(get, instance, session)?;
        Some(create_static_quad_swapchain(
            get, instance, session, &device, &context,
        )?)
    } else {
        None
    };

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

    let (action_set, gaze_space) = bind_eye_gaze(get, instance, session)?;
    let view_space = if live_gaze {
        let mut view_info: xr::ReferenceSpaceCreateInfo = unsafe { zeroed() };
        view_info.ty = xr::StructureType::REFERENCE_SPACE_CREATE_INFO;
        view_info.reference_space_type = xr::ReferenceSpaceType::VIEW;
        view_info.pose_in_reference_space.orientation.w = 1.0;
        let mut view_space = xr::Space::NULL;
        check("xrCreateReferenceSpace", unsafe {
            proc::<CreateReferenceSpace>(get, instance, "xrCreateReferenceSpace")?(
                session,
                &view_info,
                &mut view_space,
            )
        })?;
        println!(
            "Printing the headset's gaze for {} s. Look around and blink.",
            LIVE_GAZE_DURATION.as_secs()
        );
        view_space
    } else {
        xr::Space::NULL
    };
    let live_until = Instant::now() + LIVE_GAZE_DURATION;
    let mut last_print = None::<Instant>;
    let mut saw_gaze = false;

    let mut wait_info: xr::FrameWaitInfo = unsafe { zeroed() };
    wait_info.ty = xr::StructureType::FRAME_WAIT_INFO;
    let mut begin_info: xr::FrameBeginInfo = unsafe { zeroed() };
    begin_info.ty = xr::StructureType::FRAME_BEGIN_INFO;
    loop {
        let mut frame_state: xr::FrameState = unsafe { zeroed() };
        check("xrWaitFrame", unsafe {
            proc::<WaitFrame>(get, instance, "xrWaitFrame")?(session, &wait_info, &mut frame_state)
        })?;
        check("xrBeginFrame", unsafe {
            proc::<BeginFrame>(get, instance, "xrBeginFrame")?(session, &begin_info)
        })?;
        let time = frame_state.predicted_display_time;
        if !live_gaze {
            check_fake_gaze(get, instance, session, action_set, gaze_space, space, time)?;
            check_hand_tracking(get, instance, session, space, time)?;
        } else if last_print.is_none_or(|last| last.elapsed() >= LIVE_GAZE_PRINT_INTERVAL) {
            saw_gaze |= print_live_gaze(
                get, instance, session, action_set, gaze_space, view_space, time,
            )?;
            last_print = Some(Instant::now());
        }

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
                proc::<WaitImage>(get, instance, "xrWaitSwapchainImage")?(
                    swapchains[eye],
                    &image_wait,
                )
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
        let quad_layer = quad_chain.map(|chain| xr::CompositionLayerQuad {
            ty: xr::StructureType::COMPOSITION_LAYER_QUAD,
            next: std::ptr::null(),
            layer_flags: xr::COMPOSITION_LAYER_BLEND_TEXTURE_SOURCE_ALPHA_BIT,
            space,
            eye_visibility: 0,
            sub_image: xr::SwapchainSubImage {
                swapchain: chain,
                image_rect: xr::Rect2Di {
                    offset: xr::Offset2Di { x: 0, y: 0 },
                    extent: xr::Extent2Di {
                        width: 64,
                        height: 64,
                    },
                },
                image_array_index: 0,
            },
            pose: xr::Posef {
                orientation: xr::Quaternionf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: xr::Vector3f {
                    x: 0.0,
                    y: 0.0,
                    z: -1.5,
                },
            },
            size: xr::Extent2Df {
                width: 0.5,
                height: 0.5,
            },
        });
        let header = &layer as *const xr::CompositionLayerProjection
            as *const xr::CompositionLayerBaseHeader;
        let mut layers = vec![header];
        if let Some(ref quad) = quad_layer {
            layers.push(
                quad as *const xr::CompositionLayerQuad as *const xr::CompositionLayerBaseHeader,
            );
        }
        let end = xr::FrameEndInfo {
            ty: xr::StructureType::FRAME_END_INFO,
            next: std::ptr::null(),
            display_time: frame_state.predicted_display_time,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: layers.len() as u32,
            layers: layers.as_ptr(),
        };
        check("xrEndFrame", unsafe {
            proc::<EndFrame>(get, instance, "xrEndFrame")?(session, &end)
        })?;
        if !live_gaze || Instant::now() >= live_until {
            break;
        }
    }
    let destroy = proc::<DestroySwapchain>(get, instance, "xrDestroySwapchain")?;
    for swapchain in swapchains {
        check("xrDestroySwapchain", unsafe { destroy(swapchain) })?;
    }
    if let Some(chain) = quad_chain {
        check("xrDestroySwapchain(quad)", unsafe { destroy(chain) })?;
    }
    check("xrDestroySession", unsafe {
        proc::<DestroySession>(get, instance, "xrDestroySession")?(session)
    })?;
    check("xrDestroyInstance", unsafe {
        proc::<DestroyInstance>(get, instance, "xrDestroyInstance")?(instance)
    })?;
    if live_gaze && !saw_gaze {
        return Err(format!(
            "no valid gaze in {} s: is the headset streaming with eye tracking and \"Eye gaze for \
             games\" on?",
            LIVE_GAZE_DURATION.as_secs()
        ));
    }
    Ok(())
}

fn create_d3d12_device(
    luid: &xr::Luid,
) -> Result<
    (
        windows::Win32::Graphics::Direct3D12::ID3D12Device,
        windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue,
    ),
    String,
> {
    use windows::Win32::Graphics::{
        Direct3D::D3D_FEATURE_LEVEL_11_0,
        Direct3D12::{
            D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC,
            D3D12_COMMAND_QUEUE_FLAG_NONE, D3D12CreateDevice, ID3D12CommandQueue, ID3D12Device,
        },
        Dxgi::{CreateDXGIFactory1, IDXGIFactory1},
    };
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|error| format!("CreateDXGIFactory1: {error}"))?;
    let mut chosen = None;
    let mut index = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        if let Ok(desc) = unsafe { adapter.GetDesc1() }
            && desc.AdapterLuid.LowPart == luid.low_part
            && desc.AdapterLuid.HighPart == luid.high_part
        {
            chosen = Some(adapter);
            break;
        }
    }
    let mut device: Option<ID3D12Device> = None;
    unsafe {
        D3D12CreateDevice(
            chosen.as_ref().map(|a| a.cast().unwrap()).as_ref(),
            D3D_FEATURE_LEVEL_11_0,
            &mut device,
        )
    }
    .map_err(|error| format!("D3D12CreateDevice: {error}"))?;
    let device = device.ok_or("D3D12CreateDevice returned null")?;
    let queue_desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        Priority: 0,
        Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
        NodeMask: 0,
    };
    let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }
        .map_err(|error| format!("CreateCommandQueue: {error}"))?;
    Ok((device, queue))
}

fn run_d3d12_frame(exe_dir: &std::path::Path) -> Result<(), String> {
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
    .ok_or("missing xrNegotiateLoaderRuntimeInterface")?;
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
        return Err(format!("D3D12 loader negotiation returned {code}"));
    }
    let get = request
        .get_instance_proc_addr
        .ok_or("runtime did not return xrGetInstanceProcAddr")?;

    let create_instance = proc::<CreateInstance>(get, xr::Instance::NULL, "xrCreateInstance")?;
    let extensions = [
        c"XR_KHR_D3D12_enable".as_ptr(),
        c"XR_KHR_composition_layer_depth".as_ptr(),
    ];
    let mut app_name = [0i8; 128];
    write_name(&mut app_name, "BALVR OpenXR D3D12 smoke");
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
    check("D3D12 xrCreateInstance", unsafe {
        create_instance(&info, &mut instance)
    })?;

    let mut get_info: xr::SystemGetInfo = unsafe { zeroed() };
    get_info.ty = xr::StructureType::SYSTEM_GET_INFO;
    get_info.form_factor = xr::FormFactor::HEAD_MOUNTED_DISPLAY;
    let mut system = xr::SystemId::NULL;
    check("D3D12 xrGetSystem", unsafe {
        proc::<GetSystem>(get, instance, "xrGetSystem")?(instance, &get_info, &mut system)
    })?;

    let mut requirements: xr::GraphicsRequirementsD3D12KHR = unsafe { zeroed() };
    requirements.ty = xr::StructureType::GRAPHICS_REQUIREMENTS_D3D12_KHR;
    check("xrGetD3D12GraphicsRequirementsKHR", unsafe {
        proc::<GetD3D12Requirements>(get, instance, "xrGetD3D12GraphicsRequirementsKHR")?(
            instance,
            system,
            &mut requirements,
        )
    })?;

    let (device, queue) = create_d3d12_device(&requirements.adapter_luid)?;
    let mut binding = xr::GraphicsBindingD3D12KHR {
        ty: xr::StructureType::GRAPHICS_BINDING_D3D12_KHR,
        next: std::ptr::null(),
        device: device.as_raw() as *mut c_void,
        queue: queue.as_raw() as *mut c_void,
    };
    let mut session_info: xr::SessionCreateInfo = unsafe { zeroed() };
    session_info.ty = xr::StructureType::SESSION_CREATE_INFO;
    session_info.next = &mut binding as *mut _ as *const c_void;
    session_info.system_id = system;
    let mut session = xr::Session::NULL;
    check("D3D12 xrCreateSession", unsafe {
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
    check("D3D12 xrBeginSession", unsafe {
        proc::<BeginSession>(get, instance, "xrBeginSession")?(session, &begin)
    })?;

    let mut space_info: xr::ReferenceSpaceCreateInfo = unsafe { zeroed() };
    space_info.ty = xr::StructureType::REFERENCE_SPACE_CREATE_INFO;
    space_info.reference_space_type = xr::ReferenceSpaceType::LOCAL;
    space_info.pose_in_reference_space.orientation.w = 1.0;
    let mut space = xr::Space::NULL;
    check("D3D12 xrCreateReferenceSpace", unsafe {
        proc::<CreateReferenceSpace>(get, instance, "xrCreateReferenceSpace")?(
            session,
            &space_info,
            &mut space,
        )
    })?;

    // Verify D3D12 depth swapchain & 4x MSAA swapchain creation + acquire/wait/release.
    check_depth_swapchain(get, instance, session)?;
    let create = proc::<CreateSwapchain>(get, instance, "xrCreateSwapchain")?;
    let destroy = proc::<DestroySwapchain>(get, instance, "xrDestroySwapchain")?;
    let enumerate = proc::<EnumerateImages>(get, instance, "xrEnumerateSwapchainImages")?;
    let acquire = proc::<AcquireImage>(get, instance, "xrAcquireSwapchainImage")?;
    let wait = proc::<WaitImage>(get, instance, "xrWaitSwapchainImage")?;
    let release = proc::<ReleaseImage>(get, instance, "xrReleaseSwapchainImage")?;

    let mut msaa_info: xr::SwapchainCreateInfo = unsafe { zeroed() };
    msaa_info.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
    msaa_info.usage_flags = xr::SwapchainUsageFlags::COLOR_ATTACHMENT;
    msaa_info.format = 29; // R8G8B8A8_UNORM_SRGB
    msaa_info.sample_count = 4;
    msaa_info.width = 64;
    msaa_info.height = 64;
    msaa_info.face_count = 1;
    msaa_info.array_size = 1;
    msaa_info.mip_count = 1;
    let mut msaa_chain = xr::Swapchain::NULL;
    check("D3D12 create 4x MSAA swapchain", unsafe {
        create(session, &msaa_info, &mut msaa_chain)
    })?;
    let mut msaa_idx = 0u32;
    let wait_info = xr::SwapchainImageWaitInfo {
        ty: xr::StructureType::SWAPCHAIN_IMAGE_WAIT_INFO,
        next: std::ptr::null(),
        timeout: xr::Duration::from_nanos(1_000_000_000),
    };
    check("D3D12 MSAA acquire", unsafe {
        acquire(msaa_chain, std::ptr::null(), &mut msaa_idx)
    })?;
    check("D3D12 MSAA wait", unsafe { wait(msaa_chain, &wait_info) })?;
    check("D3D12 MSAA release (resolve)", unsafe {
        release(msaa_chain, std::ptr::null())
    })?;
    check("D3D12 destroy MSAA swapchain", unsafe {
        destroy(msaa_chain)
    })?;

    // Create stereo D3D12 swapchains and submit 4 frames so image 0 wraps around and verifies
    // cross-process D3D12->D3D11 shared fence signaling and COMMON->RENDER_TARGET re-transition.
    let (width, height) = (128u32, 128u32);
    let mut swapchains = [xr::Swapchain::NULL, xr::Swapchain::NULL];
    for eye in 0..2 {
        let mut sc_info: xr::SwapchainCreateInfo = unsafe { zeroed() };
        sc_info.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
        sc_info.usage_flags = xr::SwapchainUsageFlags::COLOR_ATTACHMENT;
        sc_info.format = 29; // R8G8B8A8_UNORM_SRGB
        sc_info.sample_count = 1;
        sc_info.width = width;
        sc_info.height = height;
        sc_info.face_count = 1;
        sc_info.array_size = 1;
        sc_info.mip_count = 1;
        check("D3D12 xrCreateSwapchain", unsafe {
            create(session, &sc_info, &mut swapchains[eye])
        })?;
        let mut count = 0u32;
        check("D3D12 xrEnumerateSwapchainImages(count)", unsafe {
            enumerate(swapchains[eye], 0, &mut count, std::ptr::null_mut())
        })?;
        let mut images = vec![unsafe { zeroed::<xr::SwapchainImageD3D12KHR>() }; count as usize];
        for img in &mut images {
            img.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D12_KHR;
        }
        check("D3D12 xrEnumerateSwapchainImages", unsafe {
            enumerate(
                swapchains[eye],
                count,
                &mut count,
                images.as_mut_ptr() as *mut xr::SwapchainImageBaseHeader,
            )
        })?;
        if images.iter().any(|img| img.texture.is_null()) {
            return Err("D3D12 swapchain returned null ID3D12Resource".to_owned());
        }
    }

    let mut wait_frame_info: xr::FrameWaitInfo = unsafe { zeroed() };
    wait_frame_info.ty = xr::StructureType::FRAME_WAIT_INFO;
    let mut begin_frame_info: xr::FrameBeginInfo = unsafe { zeroed() };
    begin_frame_info.ty = xr::StructureType::FRAME_BEGIN_INFO;
    for frame_idx in 0..4 {
        let mut frame_state: xr::FrameState = unsafe { zeroed() };
        check("D3D12 xrWaitFrame", unsafe {
            proc::<WaitFrame>(get, instance, "xrWaitFrame")?(
                session,
                &wait_frame_info,
                &mut frame_state,
            )
        })?;
        check("D3D12 xrBeginFrame", unsafe {
            proc::<BeginFrame>(get, instance, "xrBeginFrame")?(session, &begin_frame_info)
        })?;
        let mut projection_views = [unsafe { zeroed::<xr::CompositionLayerProjectionView>() }; 2];
        for eye in 0..2 {
            let mut idx = 0u32;
            check("D3D12 xrAcquireSwapchainImage", unsafe {
                acquire(swapchains[eye], std::ptr::null(), &mut idx)
            })?;
            check("D3D12 xrWaitSwapchainImage", unsafe {
                wait(swapchains[eye], &wait_info)
            })?;
            check("D3D12 xrReleaseSwapchainImage", unsafe {
                release(swapchains[eye], std::ptr::null())
            })?;
            projection_views[eye].ty = xr::StructureType::COMPOSITION_LAYER_PROJECTION_VIEW;
            projection_views[eye].pose.orientation.w = 1.0;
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
        let header = &layer as *const xr::CompositionLayerProjection
            as *const xr::CompositionLayerBaseHeader;
        let end = xr::FrameEndInfo {
            ty: xr::StructureType::FRAME_END_INFO,
            next: std::ptr::null(),
            display_time: frame_state.predicted_display_time,
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE,
            layer_count: 1,
            layers: &header,
        };
        check(&format!("D3D12 xrEndFrame #{frame_idx}"), unsafe {
            proc::<EndFrame>(get, instance, "xrEndFrame")?(session, &end)
        })?;
    }

    for swapchain in swapchains {
        check("D3D12 xrDestroySwapchain", unsafe { destroy(swapchain) })?;
    }
    check("D3D12 xrDestroySession", unsafe {
        proc::<DestroySession>(get, instance, "xrDestroySession")?(session)
    })?;
    check("D3D12 xrDestroyInstance", unsafe {
        proc::<DestroyInstance>(get, instance, "xrDestroyInstance")?(instance)
    })?;
    println!("D3D12 session submitted 4 stereo frames + 4x MSAA resolve via shared fence");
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

fn check_section3_extensions(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
) -> Result<(), String> {
    // 1. Visibility mask
    let mut mask: xr::VisibilityMaskKHR = unsafe { zeroed() };
    mask.ty = xr::StructureType::VISIBILITY_MASK_KHR;
    check("xrGetVisibilityMaskKHR", unsafe {
        proc::<GetVisibilityMask>(get, instance, "xrGetVisibilityMaskKHR")?(
            session,
            xr::ViewConfigurationType::PRIMARY_STEREO,
            0,
            1,
            &mut mask,
        )
    })?;
    if mask.vertex_count_output != 0 || mask.index_count_output != 0 {
        return Err("expected empty visibility mask".to_owned());
    }

    // 2. Display refresh rate FB
    let mut rate_count = 0u32;
    check("xrEnumerateDisplayRefreshRatesFB(count)", unsafe {
        proc::<EnumerateRefreshRates>(get, instance, "xrEnumerateDisplayRefreshRatesFB")?(
            session,
            0,
            &mut rate_count,
            std::ptr::null_mut(),
        )
    })?;
    let mut rates = vec![0.0f32; rate_count as usize];
    check("xrEnumerateDisplayRefreshRatesFB", unsafe {
        proc::<EnumerateRefreshRates>(get, instance, "xrEnumerateDisplayRefreshRatesFB")?(
            session,
            rate_count,
            &mut rate_count,
            rates.as_mut_ptr(),
        )
    })?;
    if rates.is_empty() {
        return Err("expected at least one display refresh rate".to_owned());
    }
    let mut current_rate = 0.0f32;
    check("xrGetDisplayRefreshRateFB", unsafe {
        proc::<GetRefreshRate>(get, instance, "xrGetDisplayRefreshRateFB")?(
            session,
            &mut current_rate,
        )
    })?;
    let request_rate = proc::<RequestRefreshRate>(get, instance, "xrRequestDisplayRefreshRateFB")?;
    check("xrRequestDisplayRefreshRateFB(90)", unsafe {
        request_rate(session, 90.0)
    })?;
    let bad = unsafe { request_rate(session, 144.0) };
    if bad != xr::Result::ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB {
        return Err(format!(
            "expected ERROR_DISPLAY_REFRESH_RATE_UNSUPPORTED_FB for 144Hz, got {}",
            bad.into_raw()
        ));
    }

    // 3. SAMPLED depth swapchain + 2D MSAA swapchain creation
    let create = proc::<CreateSwapchain>(get, instance, "xrCreateSwapchain")?;
    let destroy = proc::<DestroySwapchain>(get, instance, "xrDestroySwapchain")?;
    let mut sampled_depth: xr::SwapchainCreateInfo = unsafe { zeroed() };
    sampled_depth.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
    sampled_depth.usage_flags =
        xr::SwapchainUsageFlags::DEPTH_STENCIL_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED;
    sampled_depth.format = 40; // DXGI_FORMAT_D32_FLOAT -> R32_TYPELESS
    sampled_depth.width = 64;
    sampled_depth.height = 64;
    sampled_depth.sample_count = 1;
    sampled_depth.face_count = 1;
    sampled_depth.array_size = 1;
    sampled_depth.mip_count = 1;
    let mut chain = xr::Swapchain::NULL;
    check("create sampled depth swapchain", unsafe {
        create(session, &sampled_depth, &mut chain)
    })?;
    check("destroy sampled depth swapchain", unsafe { destroy(chain) })?;

    let mut msaa: xr::SwapchainCreateInfo = unsafe { zeroed() };
    msaa.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
    msaa.usage_flags = xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED;
    msaa.format = 29; // R8G8B8A8_UNORM_SRGB
    msaa.width = 64;
    msaa.height = 64;
    msaa.sample_count = 4;
    msaa.face_count = 1;
    msaa.array_size = 1;
    msaa.mip_count = 1;
    let mut msaa_chain = xr::Swapchain::NULL;
    check("create 2D MSAA swapchain", unsafe {
        create(session, &msaa, &mut msaa_chain)
    })?;
    check("destroy 2D MSAA swapchain", unsafe { destroy(msaa_chain) })?;

    Ok(())
}

fn create_static_quad_swapchain(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
) -> Result<xr::Swapchain, String> {
    let mut info: xr::SwapchainCreateInfo = unsafe { zeroed() };
    info.ty = xr::StructureType::SWAPCHAIN_CREATE_INFO;
    info.create_flags = xr::SWAPCHAIN_CREATE_STATIC_IMAGE_BIT;
    info.usage_flags = xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED;
    info.format = 29; // DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
    info.width = 64;
    info.height = 64;
    info.sample_count = 1;
    info.face_count = 1;
    info.array_size = 1;
    info.mip_count = 1;
    let mut chain = xr::Swapchain::NULL;
    check("create static quad swapchain", unsafe {
        proc::<CreateSwapchain>(get, instance, "xrCreateSwapchain")?(session, &info, &mut chain)
    })?;
    let mut count = 0u32;
    check("enumerate static swapchain count", unsafe {
        proc::<EnumerateImages>(get, instance, "xrEnumerateSwapchainImages")?(
            chain,
            0,
            &mut count,
            std::ptr::null_mut(),
        )
    })?;
    if count != 1 {
        return Err(format!("expected 1 static swapchain image, got {count}"));
    }
    let mut image: xr::SwapchainImageD3D11KHR = unsafe { zeroed() };
    image.ty = xr::StructureType::SWAPCHAIN_IMAGE_D3D11_KHR;
    check("enumerate static swapchain image", unsafe {
        proc::<EnumerateImages>(get, instance, "xrEnumerateSwapchainImages")?(
            chain,
            1,
            &mut count,
            (&raw mut image).cast(),
        )
    })?;
    let acquire = proc::<AcquireImage>(get, instance, "xrAcquireSwapchainImage")?;
    let wait = proc::<WaitImage>(get, instance, "xrWaitSwapchainImage")?;
    let release = proc::<ReleaseImage>(get, instance, "xrReleaseSwapchainImage")?;
    let mut index = 0u32;
    check("acquire static quad image", unsafe {
        acquire(chain, std::ptr::null(), &mut index)
    })?;
    let wait_info = xr::SwapchainImageWaitInfo {
        ty: xr::StructureType::SWAPCHAIN_IMAGE_WAIT_INFO,
        next: std::ptr::null(),
        timeout: xr::Duration::from_nanos(1_000_000_000),
    };
    check("wait static quad image", unsafe { wait(chain, &wait_info) })?;
    clear_magenta(device, context, image.texture)?;
    check("release static quad image", unsafe {
        release(chain, std::ptr::null())
    })?;
    // Second acquire on a static swapchain must fail with ERROR_CALL_ORDER_INVALID.
    let second = unsafe { acquire(chain, std::ptr::null(), &mut index) };
    if second != xr::Result::ERROR_CALL_ORDER_INVALID {
        return Err(format!(
            "expected ERROR_CALL_ORDER_INVALID on second static acquire, got {}",
            second.into_raw()
        ));
    }
    Ok(chain)
}

fn check_hand_tracking(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
    base: xr::Space,
    time: xr::Time,
) -> Result<(), String> {
    let create_info = xr::HandTrackerCreateInfoEXT {
        ty: xr::StructureType::HAND_TRACKER_CREATE_INFO_EXT,
        next: std::ptr::null(),
        hand: 1, // XR_HAND_LEFT_EXT
        hand_joint_set: 0,
    };
    let mut tracker = xr::HandTrackerEXT::NULL;
    check("xrCreateHandTrackerEXT", unsafe {
        proc::<CreateHandTracker>(get, instance, "xrCreateHandTrackerEXT")?(
            session,
            &create_info,
            &mut tracker,
        )
    })?;
    let locate_info = xr::HandJointsLocateInfoEXT {
        ty: xr::StructureType::HAND_JOINTS_LOCATE_INFO_EXT,
        next: std::ptr::null(),
        base_space: base,
        time,
    };
    let mut joints = [unsafe { zeroed::<xr::HandJointLocationEXT>() }; 26];
    let mut locations = xr::HandJointLocationsEXT {
        ty: xr::StructureType::HAND_JOINT_LOCATIONS_EXT,
        next: std::ptr::null_mut(),
        is_active: xr::FALSE,
        joint_count: 26,
        joint_locations: joints.as_mut_ptr(),
    };
    check("xrLocateHandJointsEXT", unsafe {
        proc::<LocateHandJoints>(get, instance, "xrLocateHandJointsEXT")?(
            tracker,
            &locate_info,
            &mut locations,
        )
    })?;
    check("xrDestroyHandTrackerEXT", unsafe {
        proc::<DestroyHandTracker>(get, instance, "xrDestroyHandTrackerEXT")?(tracker)
    })?;
    if locations.is_active != xr::TRUE {
        return Err("expected active left hand tracker".to_owned());
    }
    let expected = fake_hand_skeleton()[0].position;
    let actual = Vec3::new(
        joints[0].pose.position.x,
        joints[0].pose.position.y,
        joints[0].pose.position.z,
    );
    if !actual.abs_diff_eq(expected, 1e-4) {
        return Err(format!("hand joint 0 at {actual}, expected {expected}"));
    }
    println!("hand tracking located 26 joints, palm at {actual}");
    Ok(())
}

fn check_eye_gaze_support(
    get: GetProc,
    instance: xr::Instance,
    system: xr::SystemId,
) -> Result<(), String> {
    let mut gaze = xr::SystemEyeGazeInteractionPropertiesEXT {
        ty: xr::StructureType::SYSTEM_EYE_GAZE_INTERACTION_PROPERTIES_EXT,
        next: std::ptr::null_mut(),
        supports_eye_gaze_interaction: xr::FALSE,
    };
    let mut properties: xr::SystemProperties = unsafe { zeroed() };
    properties.ty = xr::StructureType::SYSTEM_PROPERTIES;
    properties.next = (&raw mut gaze).cast();
    check("xrGetSystemProperties", unsafe {
        proc::<GetSystemProperties>(get, instance, "xrGetSystemProperties")?(
            instance,
            system,
            &mut properties,
        )
    })?;
    if gaze.supports_eye_gaze_interaction != xr::TRUE {
        return Err("the runtime does not report eye gaze interaction".to_owned());
    }
    Ok(())
}

/// Binds a pose action to the gaze the way an engine's eye tracking plugin does and returns its
/// action space.
fn bind_eye_gaze(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
) -> Result<(xr::ActionSet, xr::Space), String> {
    let path = |text: &str| -> Result<xr::Path, String> {
        let text = CString::new(text).unwrap();
        let mut path = xr::Path::NULL;
        check("xrStringToPath", unsafe {
            proc::<StringToPath>(get, instance, "xrStringToPath")?(
                instance,
                text.as_ptr(),
                &mut path,
            )
        })?;
        Ok(path)
    };
    let profile = path("/interaction_profiles/ext/eye_gaze_interaction")?;
    let eyes = path("/user/eyes_ext")?;
    let gaze_pose_path = path("/user/eyes_ext/input/gaze_ext/pose")?;

    let mut set_info: xr::ActionSetCreateInfo = unsafe { zeroed() };
    set_info.ty = xr::StructureType(40);
    write_name(&mut set_info.action_set_name, "smoke");
    write_name(&mut set_info.localized_action_set_name, "Smoke");
    let mut action_set = xr::ActionSet::NULL;
    check("xrCreateActionSet", unsafe {
        proc::<CreateActionSet>(get, instance, "xrCreateActionSet")?(
            instance,
            &set_info,
            &mut action_set,
        )
    })?;
    let mut action_info: xr::ActionCreateInfo = unsafe { zeroed() };
    action_info.ty = xr::StructureType(39);
    write_name(&mut action_info.action_name, "gaze");
    // XR_ACTION_TYPE_POSE_INPUT
    action_info.action_type = 4;
    let mut action = xr::Action::NULL;
    check("xrCreateAction", unsafe {
        proc::<CreateAction>(get, instance, "xrCreateAction")?(
            action_set,
            &action_info,
            &mut action,
        )
    })?;
    let binding = xr::ActionSuggestedBinding {
        action,
        binding: gaze_pose_path,
    };
    let suggested = xr::InteractionProfileSuggestedBinding {
        ty: xr::StructureType(51),
        next: std::ptr::null(),
        interaction_profile: profile,
        count_suggested_bindings: 1,
        suggested_bindings: &binding,
    };
    check("xrSuggestInteractionProfileBindings", unsafe {
        proc::<SuggestBindings>(get, instance, "xrSuggestInteractionProfileBindings")?(
            instance, &suggested,
        )
    })?;
    let attach = xr::SessionActionSetsAttachInfo {
        ty: xr::StructureType(60),
        next: std::ptr::null(),
        count_action_sets: 1,
        action_sets: &action_set,
    };
    check("xrAttachSessionActionSets", unsafe {
        proc::<AttachActionSets>(get, instance, "xrAttachSessionActionSets")?(session, &attach)
    })?;

    let poll = proc::<PollEvent>(get, instance, "xrPollEvent")?;
    let mut profile_changed = false;
    for _ in 0..8 {
        let mut event: xr::EventDataBuffer = unsafe { zeroed() };
        if unsafe { poll(instance, &mut event) } != xr::Result::SUCCESS {
            break;
        }
        profile_changed |= event.ty == xr::StructureType::EVENT_DATA_INTERACTION_PROFILE_CHANGED;
    }
    if !profile_changed {
        return Err("no interaction profile change after attaching the gaze binding".to_owned());
    }
    let mut current: xr::InteractionProfileState = unsafe { zeroed() };
    current.ty = xr::StructureType::INTERACTION_PROFILE_STATE;
    check("xrGetCurrentInteractionProfile", unsafe {
        proc::<GetCurrentInteractionProfile>(get, instance, "xrGetCurrentInteractionProfile")?(
            session,
            eyes,
            &mut current,
        )
    })?;
    if current.interaction_profile != profile {
        return Err("/user/eyes_ext has no eye gaze interaction profile".to_owned());
    }

    let mut space_info: xr::ActionSpaceCreateInfo = unsafe { zeroed() };
    space_info.ty = xr::StructureType(38);
    space_info.action = action;
    space_info.pose_in_action_space.orientation.w = 1.0;
    let mut gaze_space = xr::Space::NULL;
    check("xrCreateActionSpace", unsafe {
        proc::<CreateActionSpace>(get, instance, "xrCreateActionSpace")?(
            session,
            &space_info,
            &mut gaze_space,
        )
    })?;
    Ok((action_set, gaze_space))
}

/// The gaze pose in `base` and its sample time, or None while it is not valid.
fn locate_gaze(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
    action_set: xr::ActionSet,
    gaze_space: xr::Space,
    base: xr::Space,
    time: xr::Time,
) -> Result<Option<(Pose, i64)>, String> {
    let active = xr::ActiveActionSet {
        action_set,
        subaction_path: xr::Path::from_raw(0),
    };
    let sync = xr::ActionsSyncInfo {
        ty: xr::StructureType(61),
        next: std::ptr::null(),
        count_active_action_sets: 1,
        active_action_sets: &active,
    };
    check("xrSyncActions", unsafe {
        proc::<SyncActions>(get, instance, "xrSyncActions")?(session, &sync)
    })?;

    let mut sample_time = xr::EyeGazeSampleTimeEXT {
        ty: xr::StructureType::EYE_GAZE_SAMPLE_TIME_EXT,
        next: std::ptr::null_mut(),
        time: xr::Time::from_nanos(0),
    };
    let mut location: xr::SpaceLocation = unsafe { zeroed() };
    location.ty = xr::StructureType::SPACE_LOCATION;
    location.next = (&raw mut sample_time).cast();
    check("xrLocateSpace", unsafe {
        proc::<LocateSpace>(get, instance, "xrLocateSpace")?(gaze_space, base, time, &mut location)
    })?;
    let valid =
        (xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID).0;
    if location.location_flags.0 & valid != valid {
        return Ok(None);
    }
    let pose = Pose {
        position: Vec3::new(
            location.pose.position.x,
            location.pose.position.y,
            location.pose.position.z,
        ),
        orientation: Quat::from_xyzw(
            location.pose.orientation.x,
            location.pose.orientation.y,
            location.pose.orientation.z,
            location.pose.orientation.w,
        ),
    };
    Ok(Some((pose, sample_time.time.as_nanos())))
}

/// The stand-in driver's gaze must come out unchanged, with a sample time.
fn check_fake_gaze(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
    action_set: xr::ActionSet,
    gaze_space: xr::Space,
    base: xr::Space,
    time: xr::Time,
) -> Result<(), String> {
    let Some((pose, sampled)) =
        locate_gaze(get, instance, session, action_set, gaze_space, base, time)?
    else {
        return Err("gaze space is not valid".to_owned());
    };
    let expected = gaze_pose();
    if !pose.position.abs_diff_eq(expected.position, 1e-5)
        || !pose.orientation.abs_diff_eq(expected.orientation, 1e-5)
    {
        return Err(format!(
            "gaze located at {} {}, expected {} {}",
            pose.position, pose.orientation, expected.position, expected.orientation
        ));
    }
    if sampled <= 0 {
        return Err("gaze has no sample time".to_owned());
    }
    println!(
        "eye gaze located at {}, sampled {sampled} ns",
        pose.position
    );
    Ok(())
}

/// Prints where the eyes look relative to the head, and returns whether the gaze was valid.
fn print_live_gaze(
    get: GetProc,
    instance: xr::Instance,
    session: xr::Session,
    action_set: xr::ActionSet,
    gaze_space: xr::Space,
    view_space: xr::Space,
    time: xr::Time,
) -> Result<bool, String> {
    let Some((pose, _)) = locate_gaze(
        get, instance, session, action_set, gaze_space, view_space, time,
    )?
    else {
        println!("gaze not valid (eyes closed or not tracked)");
        return Ok(false);
    };
    let direction = pose.orientation * Vec3::NEG_Z;
    let right = direction.x.atan2(-direction.z).to_degrees();
    let up = direction.y.clamp(-1.0, 1.0).asin().to_degrees();
    println!("gaze {right:+6.1}° right {up:+6.1}° up");
    Ok(true)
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
type GetD3D12Requirements = unsafe extern "system" fn(
    xr::Instance,
    xr::SystemId,
    *mut xr::GraphicsRequirementsD3D12KHR,
) -> xr::Result;
type DestroyInstance = unsafe extern "system" fn(xr::Instance) -> xr::Result;
type DestroySession = unsafe extern "system" fn(xr::Session) -> xr::Result;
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
type GetProc = unsafe extern "system" fn(
    xr::Instance,
    *const c_char,
    *mut Option<xr::pfn::VoidFunction>,
) -> xr::Result;
type GetSystemProperties =
    unsafe extern "system" fn(xr::Instance, xr::SystemId, *mut xr::SystemProperties) -> xr::Result;
type StringToPath =
    unsafe extern "system" fn(xr::Instance, *const c_char, *mut xr::Path) -> xr::Result;
type CreateActionSet = unsafe extern "system" fn(
    xr::Instance,
    *const xr::ActionSetCreateInfo,
    *mut xr::ActionSet,
) -> xr::Result;
type CreateAction = unsafe extern "system" fn(
    xr::ActionSet,
    *const xr::ActionCreateInfo,
    *mut xr::Action,
) -> xr::Result;
type SuggestBindings = unsafe extern "system" fn(
    xr::Instance,
    *const xr::InteractionProfileSuggestedBinding,
) -> xr::Result;
type AttachActionSets =
    unsafe extern "system" fn(xr::Session, *const xr::SessionActionSetsAttachInfo) -> xr::Result;
type CreateActionSpace = unsafe extern "system" fn(
    xr::Session,
    *const xr::ActionSpaceCreateInfo,
    *mut xr::Space,
) -> xr::Result;
type SyncActions = unsafe extern "system" fn(xr::Session, *const xr::ActionsSyncInfo) -> xr::Result;
type LocateSpace =
    unsafe extern "system" fn(xr::Space, xr::Space, xr::Time, *mut xr::SpaceLocation) -> xr::Result;
type GetCurrentInteractionProfile = unsafe extern "system" fn(
    xr::Session,
    xr::Path,
    *mut xr::InteractionProfileState,
) -> xr::Result;
type GetVisibilityMask = unsafe extern "system" fn(
    xr::Session,
    xr::ViewConfigurationType,
    u32,
    i32,
    *mut xr::VisibilityMaskKHR,
) -> xr::Result;
type EnumerateRefreshRates =
    unsafe extern "system" fn(xr::Session, u32, *mut u32, *mut f32) -> xr::Result;
type GetRefreshRate = unsafe extern "system" fn(xr::Session, *mut f32) -> xr::Result;
type RequestRefreshRate = unsafe extern "system" fn(xr::Session, f32) -> xr::Result;
type CreateHandTracker = unsafe extern "system" fn(
    xr::Session,
    *const xr::HandTrackerCreateInfoEXT,
    *mut xr::HandTrackerEXT,
) -> xr::Result;
type DestroyHandTracker = unsafe extern "system" fn(xr::HandTrackerEXT) -> xr::Result;
type LocateHandJoints = unsafe extern "system" fn(
    xr::HandTrackerEXT,
    *const xr::HandJointsLocateInfoEXT,
    *mut xr::HandJointLocationsEXT,
) -> xr::Result;

trait EncodeWide {
    fn encode_wide(&self) -> std::os::windows::ffi::EncodeWide<'_>;
}
impl EncodeWide for std::ffi::OsStr {
    fn encode_wide(&self) -> std::os::windows::ffi::EncodeWide<'_> {
        std::os::windows::ffi::OsStrExt::encode_wide(self)
    }
}
