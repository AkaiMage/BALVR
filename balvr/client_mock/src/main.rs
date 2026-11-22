use balvr_client_core::{ClientCapabilities, ClientCoreContext, ClientCoreEvent};
use balvr_common::{
    DeviceMotion, HEAD_ID, Pose, RelaxedAtomic, ViewParams,
    glam::{Quat, UVec2, Vec3},
    parking_lot::{Mutex, RwLock},
};
use balvr_packets::{ClientStreamConfig, FaceData, TrackingData};
use balvr_session::CodecType;
use gpui_kit::{
    AppContext, Context, Entity, FontWeight, IntoElement, ParentElement, Render, Styled,
    Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions,
    component::{
        ActiveTheme, Theme, ThemeMode, h_flex,
        scroll::ScrollableElement,
        slider::{Slider, SliderEvent, SliderState},
        switch::Switch,
        v_flex,
    },
    div, px, size,
};
use std::{
    f32::consts::{FRAC_PI_2, PI},
    sync::{
        Arc,
        mpsc::{self, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq)]
struct WindowInput {
    height: f32,
    yaw: f32,
    pitch: f32,
    use_random_orientation: bool,
    emulated_decode_ms: u64,
    emulated_compositor_ms: u64,
    emulated_vsync_ms: u64,
}

impl Default for WindowInput {
    fn default() -> Self {
        Self {
            height: 1.5,
            yaw: 0.0,
            pitch: 0.0,
            use_random_orientation: true,
            emulated_decode_ms: 5,
            emulated_compositor_ms: 1,
            emulated_vsync_ms: 25,
        }
    }
}

#[derive(Clone)]
struct WindowOutput {
    hud_message: String,
    connected: bool,
    fps: f32,
    resolution: UVec2,
    decoder_codec: Option<CodecType>,
    current_frame_timestamp: Duration,
}

impl Default for WindowOutput {
    fn default() -> Self {
        Self {
            hud_message: "".into(),
            connected: false,
            fps: 1.0,
            resolution: UVec2::ZERO,
            decoder_codec: None,
            current_frame_timestamp: Duration::ZERO,
        }
    }
}

struct MockWindow {
    input: WindowInput,
    input_sender: mpsc::Sender<WindowInput>,
    output: WindowOutput,
    output_receiver: mpsc::Receiver<WindowOutput>,
    height: Entity<SliderState>,
    yaw: Entity<SliderState>,
    pitch: Entity<SliderState>,
    _subscriptions: Vec<Subscription>,
}

impl MockWindow {
    fn new(
        input_sender: mpsc::Sender<WindowInput>,
        output_receiver: mpsc::Receiver<WindowOutput>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = WindowInput::default();
        let height = slider(input.height, 0.0, 2.0, cx);
        let yaw = slider(input.yaw, -PI, PI, cx);
        let pitch = slider(input.pitch, -FRAC_PI_2, FRAC_PI_2, cx);
        let subscriptions = vec![
            bind_slider(&height, window, cx, |input, value| input.height = value),
            bind_slider(&yaw, window, cx, |input, value| input.yaw = value),
            bind_slider(&pitch, window, cx, |input, value| input.pitch = value),
        ];

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                if this.update(cx, |this, cx| this.poll(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            input,
            input_sender,
            output: WindowOutput::default(),
            output_receiver,
            height,
            yaw,
            pitch,
            _subscriptions: subscriptions,
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        while let Ok(output) = self.output_receiver.try_recv() {
            self.output = output;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn push_input(&self) {
        self.input_sender.send(self.input.clone()).ok();
    }
}

fn slider(value: f32, min: f32, max: f32, cx: &mut Context<MockWindow>) -> Entity<SliderState> {
    cx.new(|_| {
        SliderState::new()
            .min(min)
            .max(max)
            .step(0.01)
            .default_value(value)
    })
}

fn bind_slider(
    state: &Entity<SliderState>,
    window: &mut Window,
    cx: &mut Context<MockWindow>,
    apply: fn(&mut WindowInput, f32),
) -> Subscription {
    cx.subscribe_in(state, window, move |this, _, event: &SliderEvent, _, _| {
        let value = match event {
            SliderEvent::Change(value) | SliderEvent::Release(value) => value.end(),
        };
        apply(&mut this.input, value);
        this.push_input();
    })
}

impl Render for MockWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let codec = self
            .output
            .decoder_codec
            .map(|codec| format!("{codec:?}"))
            .unwrap_or_else(|| "None".into());

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .px_5()
            .py_4()
            .gap_3()
            .overflow_y_scrollbar()
            .id("mock-client")
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(
                if self.output.hud_message.is_empty() {
                    "Mock client".to_string()
                } else {
                    self.output.hud_message.clone()
                },
            ))
            .child(status_line(
                format!("Connected: {}", self.output.connected),
                cx,
            ))
            .child(status_line(format!("FPS: {}", self.output.fps), cx))
            .child(status_line(
                format!("View resolution: {}", self.output.resolution),
                cx,
            ))
            .child(status_line(format!("Codec: {codec}"), cx))
            .child(status_line(
                format!("Current frame: {:?}", self.output.current_frame_timestamp),
                cx,
            ))
            .child(slider_row("Height", &self.height, cx))
            .child(slider_row("Yaw", &self.yaw, cx))
            .child(slider_row("Pitch", &self.pitch, cx))
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Switch::new("random-orientation")
                            .checked(self.input.use_random_orientation)
                            .accessibility_label("Use randomized orientation offset")
                            .on_click(cx.listener(|this, on: &bool, _, _| {
                                this.input.use_random_orientation = *on;
                                this.push_input();
                            })),
                    )
                    .child(div().text_sm().child("Use randomized orientation offset")),
            )
    }
}

fn status_line(text: String, cx: &mut Context<MockWindow>) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn slider_row(
    label: &'static str,
    state: &Entity<SliderState>,
    _cx: &mut Context<MockWindow>,
) -> impl IntoElement {
    h_flex()
        .items_center()
        .gap_3()
        .child(div().w(px(56.)).text_sm().child(label))
        .child(Slider::new(state).w(px(240.)))
}

fn tracking_thread(
    context: Arc<ClientCoreContext>,
    streaming: Arc<RelaxedAtomic>,
    fps: f32,
    input: Arc<RwLock<WindowInput>>,
) {
    let timestamp_origin = Instant::now();
    context.send_view_params([ViewParams::DUMMY; 2]);

    let mut loop_deadline = Instant::now();
    while streaming.value() {
        let input_lock = input.read();

        let mut orientation =
            Quat::from_rotation_y(input_lock.yaw) * Quat::from_rotation_x(input_lock.pitch);

        if input_lock.use_random_orientation {
            orientation *= Quat::from_rotation_z(rand::random::<f32>() * 0.001);
        }

        let position = Vec3::new(0.0, input_lock.height, 0.0);

        context.send_tracking(&TrackingData {
            poll_timestamp: timestamp_origin.elapsed(),
            device_motions: vec![(
                *HEAD_ID,
                DeviceMotion {
                    pose: Pose {
                        orientation,
                        position,
                    },
                    linear_velocity: Vec3::ZERO,
                    angular_velocity: Vec3::ZERO,
                },
            )],
            hand_skeletons: [None, None],
            face: FaceData::default(),
            body: None,
        });

        drop(input_lock);

        loop_deadline += Duration::from_secs_f32(1.0 / fps / 3.0);
        thread::sleep(loop_deadline.saturating_duration_since(Instant::now()))
    }
}

fn client_thread(
    output_sender: mpsc::Sender<WindowOutput>,
    input_receiver: mpsc::Receiver<WindowInput>,
) {
    let capabilities = ClientCapabilities {
        platform: balvr_system_info::platform(None, None),
        default_view_resolution: UVec2::new(1920, 1832),
        max_view_resolution: UVec2::new(1920, 1832),
        refresh_rates: vec![60.0, 72.0, 80.0, 90.0, 120.0],
        foveated_encoding: false,
        encoder_high_profile: false,
        encoder_10_bits: false,
        encoder_av1: false,
        prefer_10bit: false,
        preferred_encoding_gamma: 1.0,
        prefer_hdr: false,
    };
    let client_core_context = Arc::new(ClientCoreContext::new(capabilities, vec![]));

    client_core_context.resume();

    // Timestamp of the latest frame handed to the (emulated) decoder.
    let received_frame_timestamp = Arc::new(Mutex::new(None::<Duration>));
    client_core_context.set_decoder_input_callback(Box::new({
        let received_frame_timestamp = Arc::clone(&received_frame_timestamp);
        move |timestamp, eye_index, _| {
            if eye_index != balvr_packets::FOVEAL_INSET_INDEX {
                *received_frame_timestamp.lock() = Some(timestamp);
            }
            true
        }
    }));

    let streaming = Arc::new(RelaxedAtomic::new(false));
    let got_decoder_config = Arc::new(RelaxedAtomic::new(false));
    let mut maybe_tracking_thread = None;

    let mut window_output = WindowOutput::default();
    let window_input = Arc::new(RwLock::new(WindowInput::default()));

    let mut deadline = Instant::now();
    'main_loop: loop {
        let input_lock = window_input.read();

        while let Some(event) = client_core_context.poll_event() {
            match event {
                ClientCoreEvent::UpdateHudMessage(message) => {
                    window_output.hud_message = message;
                }
                ClientCoreEvent::StreamingStarted(config) => {
                    let ClientStreamConfig::Vr(config) = *config else {
                        continue;
                    };
                    window_output.fps = config.negotiated_config.refresh_rate_hint;
                    window_output.connected = true;
                    window_output.resolution = config.negotiated_config.view_resolution;

                    streaming.set(true);

                    let context = Arc::clone(&client_core_context);
                    let streaming = Arc::clone(&streaming);
                    let input = Arc::clone(&window_input);
                    maybe_tracking_thread = Some(thread::spawn(move || {
                        tracking_thread(
                            context,
                            streaming,
                            config.negotiated_config.refresh_rate_hint,
                            input,
                        )
                    }));
                }
                ClientCoreEvent::StreamingStopped => {
                    streaming.set(false);
                    got_decoder_config.set(false);

                    if let Some(thread) = maybe_tracking_thread.take() {
                        thread.join().ok();
                    }

                    window_output.fps = 1.0;
                    window_output.connected = false;
                    window_output.resolution = UVec2::ZERO;
                    window_output.decoder_codec = None;
                }
                ClientCoreEvent::DecoderConfig { codec, .. } => {
                    got_decoder_config.set(true);

                    window_output.decoder_codec = Some(codec);
                }
                ClientCoreEvent::RefreshRateChanged(refresh_rate) => {
                    window_output.fps = refresh_rate;
                }
                ClientCoreEvent::Haptics { .. }
                | ClientCoreEvent::RealTimeConfig(_)
                | ClientCoreEvent::DesktopStreams(_)
                | ClientCoreEvent::DesktopDecoderConfig { .. }
                | ClientCoreEvent::DesktopShowSource(_)
                | ClientCoreEvent::DesktopPlayerStates(_) => (),
            }

            output_sender.send(window_output.clone()).ok();
        }

        thread::sleep(Duration::from_millis(3));

        let new_frame_timestamp = received_frame_timestamp.lock().take();
        if let Some(timestamp) = new_frame_timestamp {
            thread::sleep(Duration::from_millis(input_lock.emulated_decode_ms));
            client_core_context.report_frame_decoded(timestamp);
            window_output.current_frame_timestamp = timestamp;
            output_sender.send(window_output.clone()).ok();
        }

        client_core_context.report_compositor_start(window_output.current_frame_timestamp);

        thread::sleep(Duration::from_millis(input_lock.emulated_compositor_ms));

        client_core_context.report_submit(
            window_output.current_frame_timestamp,
            Duration::from_millis(input_lock.emulated_vsync_ms),
        );

        drop(input_lock);

        match input_receiver.try_recv() {
            Ok(input) => *window_input.write() = input,
            Err(TryRecvError::Disconnected) => break 'main_loop,
            Err(TryRecvError::Empty) => (),
        }

        deadline += Duration::from_secs_f32(1.0 / window_output.fps);
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }

    streaming.set(false);
    if let Some(thread) = maybe_tracking_thread {
        thread.join().unwrap();
    }

    client_core_context.pause()

    // client_core_context destroy is called here on drop
}

fn main() {
    env_logger::init();

    let (input_sender, input_receiver) = mpsc::channel::<WindowInput>();
    let (output_sender, output_receiver) = mpsc::channel::<WindowOutput>();

    let client_thread = thread::spawn(|| {
        client_thread(output_sender, input_receiver);
    });

    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);

        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(440.), px(460.)), cx)),
            window_min_size: Some(size(px(360.), px(320.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Mock client".into()),
                ..Default::default()
            }),
            app_id: Some("balvr.client_mock".into()),
            ..Default::default()
        };
        gpui_kit::open_window(window_options, cx, move |window, cx| {
            cx.new(|cx| MockWindow::new(input_sender, output_receiver, window, cx))
        })
        .expect("failed to open the mock client window");

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });

    client_thread.join().unwrap();
}
