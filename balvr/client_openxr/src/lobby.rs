use crate::{
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext},
};
use ash::vk;
use balvr_common::{
    Pose, ViewParams, error,
    glam::{Mat4, Quat, UVec2, Vec2, Vec3},
    info,
    parking_lot::{Mutex, RwLock},
};
use balvr_graphics::{
    GraphicsContext, LOBBY_BUTTON_RECTS, LOBBY_CARD_SIZE, LOBBY_LAUNCH_BUTTON_RECTS, LobbyButton,
    LobbyCardState, LobbyPointer, LobbyRenderer, LobbyViewParams, SDR_FORMAT_VK,
};
use balvr_packets::{
    LAUNCHER_PORT, LauncherMode, LauncherRequest, LauncherResponse, LauncherStatus,
};
use balvr_system_info::Platform;
use openxr as xr;
use std::{
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CARD_DISTANCE: f32 = 1.85;
const CARD_Y_OFFSET: f32 = -0.06;
// Hysteresis + critically damped spring for silky-smooth lazy follow (starts when looking >28°
// away or stepping >0.8 m, then glides smoothly all the way back to center).
const FOLLOW_START_YAW_RAD: f32 = 28.0_f32.to_radians();
const FOLLOW_STOP_YAW_RAD: f32 = 0.8_f32.to_radians();
const FOLLOW_START_DIST_M: f32 = 0.80;
const FOLLOW_STOP_DIST_M: f32 = 0.025;
const SPRING_OMEGA: f32 = 5.2;
const HAND_PINCH_DIST_M: f32 = 0.025;

fn yaw_from_quat(q: Quat) -> f32 {
    let fwd = q * -Vec3::Z;
    f32::atan2(-fwd.x, -fwd.z)
}

fn wrap_angle(mut a: f32) -> f32 {
    while a > std::f32::consts::PI {
        a -= std::f32::consts::TAU;
    }
    while a < -std::f32::consts::PI {
        a += std::f32::consts::TAU;
    }
    a
}

fn spring_step_scalar(x: f32, target: f32, vel: &mut f32, omega: f32, dt: f32) -> f32 {
    let diff = x - target;
    let exp = (-omega * dt).exp();
    let new_diff = (diff + (*vel + omega * diff) * dt) * exp;
    *vel = (*vel - (*vel + omega * diff) * omega * dt) * exp;
    target + new_diff
}

fn spring_step_vec3(x: Vec3, target: Vec3, vel: &mut Vec3, omega: f32, dt: f32) -> Vec3 {
    let diff = x - target;
    let exp = (-omega * dt).exp();
    let new_diff = (diff + (*vel + diff * omega) * dt) * exp;
    *vel = (*vel - (*vel + diff * omega) * (omega * dt)) * exp;
    target + new_diff
}

fn ray_hit_card(origin: Vec3, dir: Vec3, card_transform: Mat4) -> Option<(Vec2, f32)> {
    let inv = card_transform.inverse();
    let local_origin = inv.transform_point3(origin);
    let local_dir = inv.transform_vector3(dir);
    if local_dir.z.abs() < 1e-5 {
        return None;
    }
    let t = -local_origin.z / local_dir.z;
    if !(0.05..=6.0).contains(&t) {
        return None;
    }
    let hit = local_origin + local_dir * t;
    let u = hit.x / LOBBY_CARD_SIZE.x + 0.5;
    let v = 0.5 - hit.y / LOBBY_CARD_SIZE.y;
    if (0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v) {
        Some((Vec2::new(u, v), t))
    } else {
        None
    }
}

fn hit_button(uv: Vec2, show_launch_buttons: bool) -> Option<LobbyButton> {
    for &(button, rect) in &LOBBY_BUTTON_RECTS {
        if uv.x >= rect[0] && uv.x <= rect[2] && uv.y >= rect[1] && uv.y <= rect[3] {
            return Some(button);
        }
    }
    if show_launch_buttons {
        for &(button, rect) in &LOBBY_LAUNCH_BUTTON_RECTS {
            if uv.x >= rect[0] && uv.x <= rect[2] && uv.y >= rect[1] && uv.y <= rect[3] {
                return Some(button);
            }
        }
    }
    None
}

#[derive(Clone)]
struct DiscoveredPcAgent {
    ip: IpAddr,
    status: LauncherStatus,
    via_usb: bool,
}

fn send_launcher_tcp(ip: IpAddr, req: &LauncherRequest) -> Option<LauncherResponse> {
    let addr = SocketAddr::new(ip, LAUNCHER_PORT);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    let bytes = req.to_json_bytes().ok()?;
    stream.write_all(&bytes).ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    LauncherResponse::from_json_str(&line).ok()
}

fn probe_lan_agent(client_hostname: &str) -> Option<DiscoveredPcAgent> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
    let req = LauncherRequest::Status {
        client_hostname: client_hostname.to_owned(),
    };
    let bytes = req.to_json_bytes().ok()?;
    let _ = socket.send_to(
        &bytes,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), LAUNCHER_PORT),
    );
    let mut buf = [0u8; 1024];
    let (len, peer) = socket.recv_from(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..len]).ok()?;
    if let Ok(LauncherResponse::Status(status)) = LauncherResponse::from_json_str(text) {
        Some(DiscoveredPcAgent {
            ip: peer.ip(),
            status,
            via_usb: false,
        })
    } else {
        None
    }
}

fn probe_pc_agent(client_hostname: &str) -> Option<DiscoveredPcAgent> {
    let req = LauncherRequest::Status {
        client_hostname: client_hostname.to_owned(),
    };
    // Prefer USB (`adb reverse tcp:9945 tcp:9945`) over LAN broadcast.
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    if let Some(LauncherResponse::Status(status)) = send_launcher_tcp(loopback, &req) {
        return Some(DiscoveredPcAgent {
            ip: loopback,
            status,
            via_usb: true,
        });
    }
    probe_lan_agent(client_hostname)
}

fn hand_pinched(skeleton: Option<[Pose; 26]>) -> bool {
    let Some(joints) = skeleton else {
        return false;
    };
    // OpenXR hand joint indices: 5 = thumb tip, 10 = index tip.
    joints[5].position.distance(joints[10].position) < HAND_PINCH_DIST_M
}

pub struct Lobby {
    xr_session: xr::Session<xr::Vulkan>,
    interaction_ctx: Arc<RwLock<InteractionContext>>,
    platform: Platform,
    reference_space: xr::Space,
    /// Declared before `swapchains` so Vulkan image views/framebuffers and GPU work finish before
    /// `xrDestroySwapchain` destroys the underlying `VkImage`s.
    renderer: LobbyRenderer,
    swapchains: [xr::Swapchain<xr::Vulkan>; 2],
    view_resolution: UVec2,
    reference_space_type: xr::ReferenceSpaceType,
    card_state: LobbyCardState,
    last_uploaded_state: LobbyCardState,
    card_anchor: Vec3,
    card_anchor_vel: Vec3,
    card_yaw: f32,
    card_yaw_vel: f32,
    card_following: bool,
    card_initialized: bool,
    last_frame_time: Instant,
    prev_pressed: [bool; 2],
    discovered_agent: Arc<Mutex<Option<DiscoveredPcAgent>>>,
    /// `(battery, usb_connected)` polled on the background thread so JNI calls never stall rendering.
    device_status: Arc<Mutex<(Option<(u8, bool)>, bool)>>,
    agent_hostname: Arc<Mutex<String>>,
    agent_poll_stop: Arc<AtomicBool>,
    agent_poll_thread: Option<JoinHandle<()>>,
    launch_requested_at: Option<Instant>,
}

impl Drop for Lobby {
    fn drop(&mut self) {
        self.agent_poll_stop.store(true, Ordering::Release);
        if let Some(handle) = self.agent_poll_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Lobby {
    pub fn new(
        xr_session: xr::Session<xr::Vulkan>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        platform: Platform,
        view_resolution: UVec2,
        initial_hud_message: &str,
    ) -> Self {
        let reference_space_type = if xr_session.instance().exts().ext_local_floor.is_some() {
            xr::ReferenceSpaceType::LOCAL_FLOOR_EXT
        } else {
            // The Quest 1 doesn't support LOCAL_FLOOR_EXT, recentering is required for AppLab, but
            // the Quest 1 is excluded from AppLab anyway.
            xr::ReferenceSpaceType::STAGE
        };

        let reference_space =
            interaction::get_reference_space(&xr_session, reference_space_type).unwrap();

        // Match Desktop mode's sRGB swapchain format so Pico composites passthrough behind the
        // lobby projection layer without gamma washout.
        let raw_format = graphics::swapchain_format(&xr_session, false)
            .unwrap_or_else(|_| SDR_FORMAT_VK.as_raw() as i64);
        let vk_format = vk::Format::from_raw(raw_format as i32);

        let swapchains = [
            graphics::create_swapchain(&xr_session, &gfx_ctx, view_resolution, raw_format, None)
                .unwrap(),
            graphics::create_swapchain(&xr_session, &gfx_ctx, view_resolution, raw_format, None)
                .unwrap(),
        ];

        let mut card_state = LobbyCardState::default();
        card_state.apply_hud_message(initial_hud_message);
        #[cfg(target_os = "android")]
        {
            let (gauge, plugged) = balvr_system_info::get_battery_status();
            card_state.battery = Some(((gauge * 100.0).round().clamp(0.0, 100.0) as u8, plugged));
            card_state.usb_connected = balvr_system_info::is_usb_data_connected();
        }

        let renderer = LobbyRenderer::new(
            gfx_ctx,
            view_resolution,
            vk_format,
            [
                swapchains[0].enumerate_images().unwrap(),
                swapchains[1].enumerate_images().unwrap(),
            ],
            &card_state,
        );

        let discovered_agent = Arc::new(Mutex::new(None));
        let device_status = Arc::new(Mutex::new((card_state.battery, card_state.usb_connected)));
        let agent_hostname = Arc::new(Mutex::new(card_state.hostname.clone()));
        let agent_poll_stop = Arc::new(AtomicBool::new(false));
        let agent_poll_thread = Some(thread::spawn({
            let discovered_agent = Arc::clone(&discovered_agent);
            let device_status = Arc::clone(&device_status);
            let agent_hostname = Arc::clone(&agent_hostname);
            let agent_poll_stop = Arc::clone(&agent_poll_stop);
            move || {
                let mut next_probe = Instant::now();
                while !agent_poll_stop.load(Ordering::Acquire) {
                    if Instant::now() >= next_probe {
                        let hostname = agent_hostname.lock().clone();
                        let found = probe_pc_agent(&hostname);
                        *discovered_agent.lock() = found;
                        #[cfg(target_os = "android")]
                        {
                            let (gauge, plugged) = balvr_system_info::get_battery_status();
                            let battery =
                                Some(((gauge * 100.0).round().clamp(0.0, 100.0) as u8, plugged));
                            let usb = balvr_system_info::is_usb_data_connected();
                            *device_status.lock() = (battery, usb);
                        }
                        #[cfg(not(target_os = "android"))]
                        let _ = &device_status;
                        next_probe = Instant::now() + Duration::from_millis(1500);
                    }
                    thread::sleep(Duration::from_millis(150));
                }
            }
        }));

        let now = Instant::now();
        Self {
            xr_session,
            interaction_ctx,
            platform,
            reference_space,
            renderer,
            swapchains,
            view_resolution,
            reference_space_type,
            last_uploaded_state: card_state.clone(),
            card_state,
            card_anchor: Vec3::new(0.0, 1.5, 0.0),
            card_anchor_vel: Vec3::ZERO,
            card_yaw: 0.0,
            card_yaw_vel: 0.0,
            card_following: false,
            card_initialized: false,
            last_frame_time: now,
            prev_pressed: [false; 2],
            discovered_agent,
            device_status,
            agent_hostname,
            agent_poll_stop,
            agent_poll_thread,
            launch_requested_at: None,
        }
    }

    pub fn wants_passthrough(&self) -> bool {
        self.card_state.passthrough_on
    }

    pub fn update_reference_space(&mut self) {
        match interaction::get_reference_space(&self.xr_session, self.reference_space_type) {
            Ok(space) => {
                self.reference_space = space;
                self.card_initialized = false;
                self.card_following = false;
                self.card_anchor_vel = Vec3::ZERO;
                self.card_yaw_vel = 0.0;
            }
            Err(error) => error!("Failed to update the lobby reference space: {error:?}"),
        }
    }

    pub fn update_hud_message(&mut self, message: &str) {
        self.card_state.apply_hud_message(message);
        if !self.card_state.hostname.is_empty() {
            *self.agent_hostname.lock() = self.card_state.hostname.clone();
        }
    }

    fn card_transform(&self) -> Mat4 {
        let rot = Quat::from_rotation_y(self.card_yaw);
        let forward = rot * -Vec3::Z;
        let pos = self.card_anchor + forward * CARD_DISTANCE + Vec3::new(0.0, CARD_Y_OFFSET, 0.0);
        Mat4::from_rotation_translation(rot, pos)
    }

    pub fn render(&mut self, vsync_time: Duration) -> xr::Result<ProjectionLayerBuilder<'_>> {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame_time)
            .as_secs_f32()
            .clamp(1.0 / 240.0, 0.05);
        self.last_frame_time = now;

        {
            let (battery, usb_connected) = *self.device_status.lock();
            self.card_state.battery = battery;
            self.card_state.usb_connected = usb_connected;
        }

        let xr_vsync_time = crate::to_xr_time(vsync_time);

        let (flags, maybe_views) = self.xr_session.locate_views(
            xr::ViewConfigurationType::PRIMARY_STEREO,
            xr_vsync_time,
            &self.reference_space,
        )?;

        let views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
            maybe_views
        } else {
            vec![crate::default_view(), crate::default_view()]
        };

        // Critically damped spring lazy-follow with hysteresis: starts gliding once the user looks
        // >28° away or steps >0.8 m, then smoothly settles all the way back to center.
        if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
            let head_pos = (crate::from_xr_pose(views[0].pose).position
                + crate::from_xr_pose(views[1].pose).position)
                * 0.5;
            let head_yaw = yaw_from_quat(crate::from_xr_pose(views[0].pose).orientation);
            if !self.card_initialized {
                self.card_anchor = head_pos;
                self.card_anchor_vel = Vec3::ZERO;
                self.card_yaw = head_yaw;
                self.card_yaw_vel = 0.0;
                self.card_following = false;
                self.card_initialized = true;
            } else {
                let dyaw = wrap_angle(head_yaw - self.card_yaw);
                let dist = head_pos.distance(self.card_anchor);
                if !self.card_following
                    && (dyaw.abs() > FOLLOW_START_YAW_RAD || dist > FOLLOW_START_DIST_M)
                {
                    self.card_following = true;
                }
                if self.card_following {
                    // Unwrap target relative to current yaw so the spring takes the shortest arc.
                    let target_yaw = self.card_yaw + dyaw;
                    self.card_yaw = wrap_angle(spring_step_scalar(
                        self.card_yaw,
                        target_yaw,
                        &mut self.card_yaw_vel,
                        SPRING_OMEGA,
                        dt,
                    ));
                    self.card_anchor = spring_step_vec3(
                        self.card_anchor,
                        head_pos,
                        &mut self.card_anchor_vel,
                        SPRING_OMEGA,
                        dt,
                    );
                    let rem_yaw = wrap_angle(head_yaw - self.card_yaw).abs();
                    let rem_dist = head_pos.distance(self.card_anchor);
                    if rem_yaw < FOLLOW_STOP_YAW_RAD
                        && rem_dist < FOLLOW_STOP_DIST_M
                        && self.card_yaw_vel.abs() < 0.05
                        && self.card_anchor_vel.length() < 0.02
                    {
                        self.card_following = false;
                        self.card_yaw_vel = 0.0;
                        self.card_anchor_vel = Vec3::ZERO;
                    }
                }
            }
        }

        let interaction = self.interaction_ctx.read();
        self.xr_session
            .sync_actions(&[(&interaction.action_set).into()])
            .ok();

        let left_hand_data = interaction::get_hand_data(
            &self.xr_session,
            self.platform,
            &self.reference_space,
            vsync_time,
            &interaction.hands_interaction[0],
            &mut Pose::default(),
            &mut Pose::default(),
            false,
        );
        let right_hand_data = interaction::get_hand_data(
            &self.xr_session,
            self.platform,
            &self.reference_space,
            vsync_time,
            &interaction.hands_interaction[1],
            &mut Pose::default(),
            &mut Pose::default(),
            false,
        );

        let mut additional_motions = vec![];
        if let Some(source) = &interaction.body_source {
            let mut trackers = Vec::new();
            interaction::append_bd_motion_trackers(source, vsync_time, &mut trackers);
            additional_motions.extend(trackers.into_iter().map(|(_, motion)| motion));
        }

        let body_skeleton = interaction.body_source.as_ref().and_then(|source| {
            interaction::get_body_skeleton(source, &self.reference_space, vsync_time)
        });

        let card_xform = self.card_transform();

        // Build lobby pointers (controller aim or hand aim) and test against the card buttons.
        let mut pointers = Vec::with_capacity(2);
        let mut hovered: Option<LobbyButton> = None;
        let mut clicked: Option<LobbyButton> = None;
        let controller_inputs = [
            interaction::lobby_controller_input(
                &self.xr_session,
                &interaction.button_actions,
                false,
            ),
            interaction::lobby_controller_input(
                &self.xr_session,
                &interaction.button_actions,
                true,
            ),
        ];
        let hand_data_arr = [left_hand_data, right_hand_data];

        for side in 0..2 {
            let aim = interaction::aim_pose(
                &self.xr_session,
                &interaction.hands_interaction[side],
                &self.reference_space,
                vsync_time,
            );
            let trig = interaction::trigger_pulled(
                &self.xr_session,
                &interaction.button_actions,
                side == 1,
            );
            let pinch = hand_pinched(hand_data_arr[side].skeleton_joints);
            let pressed = trig || pinch;
            let just_pressed = pressed && !self.prev_pressed[side];
            self.prev_pressed[side] = pressed;

            if let Some(pose) = aim {
                let dir = pose.orientation * -Vec3::Z;
                if let Some((uv, t)) = ray_hit_card(pose.position, dir, card_xform) {
                    let btn = hit_button(uv, self.card_state.pc_agent.is_some());
                    if btn.is_some() {
                        hovered = btn;
                        if just_pressed {
                            clicked = btn;
                        }
                    }
                    pointers.push(LobbyPointer {
                        origin: pose.position,
                        end: pose.position + dir * t,
                        hit_uv: Some(uv),
                        pressed,
                    });
                }
            }
        }
        drop(interaction);

        if let Some(button) = clicked {
            match button {
                LobbyButton::Passthrough => {
                    self.card_state.passthrough_on = !self.card_state.passthrough_on;
                }
                LobbyButton::Recenter => {
                    self.update_reference_space();
                }
                LobbyButton::Tracking => {
                    self.card_state.tracking_preview_on = !self.card_state.tracking_preview_on;
                }
                LobbyButton::LaunchVr | LobbyButton::LaunchDesktop => {
                    if let Some(agent) = self.discovered_agent.lock().clone() {
                        let is_vr = button == LobbyButton::LaunchVr;
                        self.card_state.launching = Some(
                            if is_vr {
                                "Starting VR..."
                            } else {
                                "Starting Desktop..."
                            }
                            .to_owned(),
                        );
                        self.launch_requested_at = Some(Instant::now());
                        let hostname = self.card_state.hostname.clone();
                        let req = if is_vr {
                            LauncherRequest::LaunchVr {
                                client_hostname: hostname,
                            }
                        } else {
                            LauncherRequest::LaunchDesktop {
                                client_hostname: hostname,
                            }
                        };
                        info!(
                            "Lobby: requesting remote {} on {} ({})",
                            if is_vr { "VR" } else { "Desktop" },
                            agent.status.pc_name,
                            agent.ip
                        );
                        thread::spawn(move || {
                            let _ = send_launcher_tcp(agent.ip, &req);
                        });
                    }
                }
            }
        }

        // Sync discovered PC launcher agent into card state.
        let agent_snapshot = self.discovered_agent.lock().clone();
        self.card_state.pc_agent = agent_snapshot.as_ref().map(|a| {
            (
                a.status.pc_name.clone(),
                if a.via_usb { "USB" } else { "Wi-Fi" }.to_owned(),
            )
        });
        if let Some(agent) = &agent_snapshot {
            match agent.status.mode {
                LauncherMode::LaunchingVr => {
                    self.card_state.launching = Some("Starting VR...".to_owned());
                }
                LauncherMode::LaunchingDesktop => {
                    self.card_state.launching = Some("Starting Desktop...".to_owned());
                }
                _ => {
                    if self
                        .launch_requested_at
                        .is_some_and(|at| at.elapsed() > Duration::from_secs(12))
                    {
                        self.card_state.launching = None;
                        self.launch_requested_at = None;
                    }
                }
            }
        } else {
            self.card_state.launching = None;
            self.launch_requested_at = None;
        }

        // Update live tracking badges and only re-upload card texture when static content changes.
        // Button hover highlighting is rendered directly in the quad fragment shader (0 CPU/GPU stall).
        self.card_state.controllers_active = hand_data_arr
            .iter()
            .any(|h| h.grip_motion.is_some() || h.detached_grip_motion.is_some());
        self.card_state.hands_active = hand_data_arr.iter().any(|h| h.skeleton_joints.is_some());
        self.card_state.body_active = body_skeleton.is_some() || !additional_motions.is_empty();
        self.card_state.hovered = None;

        if self.card_state != self.last_uploaded_state {
            self.renderer.update_card(&self.card_state);
            self.last_uploaded_state = self.card_state.clone();
        }

        let left_swapchain_idx = graphics::acquire_swapchain_image(&mut self.swapchains[0])?;
        let right_swapchain_idx = match graphics::acquire_swapchain_image(&mut self.swapchains[1]) {
            Ok(index) => index,
            Err(error) => {
                self.swapchains[0].release_image().ok();
                return Err(error);
            }
        };

        let render_background = !self.card_state.passthrough_on;
        self.renderer.render(
            [
                LobbyViewParams {
                    view_params: ViewParams {
                        pose: crate::from_xr_pose(views[0].pose),
                        fov: crate::from_xr_fov(views[0].fov),
                    },
                    swapchain_index: left_swapchain_idx,
                },
                LobbyViewParams {
                    view_params: ViewParams {
                        pose: crate::from_xr_pose(views[1].pose),
                        fov: crate::from_xr_fov(views[1].fov),
                    },
                    swapchain_index: right_swapchain_idx,
                },
            ],
            card_xform,
            &pointers,
            hovered,
            hand_data_arr,
            controller_inputs,
            body_skeleton,
            additional_motions,
            render_background,
            self.card_state.tracking_preview_on,
            false,
        );

        let left_release = self.swapchains[0].release_image();
        let right_release = self.swapchains[1].release_image();
        left_release?;
        right_release?;

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.view_resolution.x as _,
                height: self.view_resolution.y as _,
            },
        };

        // Use unpremultiplied alpha (matching Desktop mode) so Pico's compositor preserves crisp,
        // unwashed-out passthrough behind transparent areas of the lobby layer.
        Ok(ProjectionLayerBuilder::new(
            &self.reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(views[0].pose)
                    .fov(views[0].fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(views[1].pose)
                    .fov(views[1].fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            Some(ProjectionLayerAlphaConfig {
                premultiplied: false,
            }),
            None,
        ))
    }
}
