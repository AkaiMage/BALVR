//! At-a-glance status of the headset: what it is, whether it streams, its battery, what it
//! tracks, live stream health and the few settings people change most.

use super::{
    OpenPage, Page,
    models::{Models, SessionModel},
    preset_control::{PresetApplied, PresetControl, steamvr_restart_callout},
    widgets::{battery_color, caption, card, page, section_title, stat, status_dot},
};
use crate::presets::PresetId;
use balvr_common::ConnectionState;
use balvr_events::{
    BatteryState, BodyTrackerRole, DeviceStatus, FaceTrackingSource, HandInput, StreamInfo,
};
use balvr_session::{ClientConnectionConfig, CodecType, SessionConfig, StreamLink};
use gpui_kit::{
    AnyElement, App, AppContext, Context, Div, Entity, FontWeight, Hsla, IntoElement,
    ParentElement, PathBuilder, Render, SharedString, Styled, Subscription, Task, Window,
    assets::IconName,
    canvas,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        progress::ProgressCircle,
        tag::Tag,
        v_flex,
    },
    div, point,
    prelude::FluentBuilder,
    px, svg,
};
use std::time::Duration;

/// Narrowest a column gets before the cards stack into one column
const COLUMN_MIN_WIDTH: f32 = 360.;
/// Live statistics arrive every frame; the readouts refresh at most this often
const LIVE_REFRESH_INTERVAL: Duration = Duration::from_millis(66);

const QUICK_PRESETS: [PresetId; 4] = [
    PresetId::Resolution,
    PresetId::Framerate,
    PresetId::Codec,
    PresetId::Foveation,
];

const PICO_ART: &str = "devices/pico-4-enterprise.svg";
const GENERIC_ART: &str = "devices/generic-headset.svg";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Streaming,
    Connecting,
    Offline,
}

impl Link {
    fn of(client: &ClientConnectionConfig) -> Self {
        match client.connection_state {
            ConnectionState::Streaming => Link::Streaming,
            ConnectionState::Connecting | ConnectionState::Connected => Link::Connecting,
            ConnectionState::Disconnected | ConnectionState::Disconnecting => Link::Offline,
        }
    }
}

/// The headset Home is about: the streaming or connecting one, else a trusted one. Ties go to the
/// first hostname, so the choice doesn't flicker between sessions.
fn featured_client(session: &SessionConfig) -> Option<(&String, &ClientConnectionConfig)> {
    let rank = |client: &ClientConnectionConfig| match Link::of(client) {
        Link::Streaming => 0,
        Link::Connecting => 1,
        Link::Offline if client.trusted => 2,
        Link::Offline => 3,
    };

    session
        .client_connections
        .iter()
        .filter(|entry| rank(entry.1) < 3)
        .min_by(|a, b| rank(a.1).cmp(&rank(b.1)).then_with(|| a.0.cmp(b.0)))
}

fn is_pico(display_name: &str) -> bool {
    matches!(display_name, "Pico 4" | "Pico 4 Pro" | "Pico 4 Enterprise")
}

fn codec_name(codec: CodecType) -> &'static str {
    match codec {
        CodecType::H264 => "H.264",
        CodecType::Hevc => "HEVC",
        CodecType::AV1 => "AV1",
        CodecType::Pyrowave => "Pyrowave",
    }
}

fn face_source_name(source: FaceTrackingSource) -> &'static str {
    match source {
        FaceTrackingSource::Fb => "Meta",
        FaceTrackingSource::Bd => "ByteDance",
        FaceTrackingSource::Htc => "VIVE",
        FaceTrackingSource::Pico => "PICO",
    }
}

pub struct HomePage {
    session: Entity<SessionModel>,
    /// Last seen `LiveModel::device_status`, so this view only re-renders when it changes
    device_status: DeviceStatus,
    /// Last seen `StreamInfo::wired`
    wired: Option<bool>,
    /// The link whose values the quick presets edit: the running stream's, USB while not streaming
    link: StreamLink,
    live_card: Entity<LiveCard>,
    quick_presets: Vec<Entity<PresetControl>>,
    /// A setting that applies on SteamVR restart changed while the streamer runs
    restart_pending: bool,
    _subscriptions: Vec<Subscription>,
}

impl HomePage {
    pub fn new(models: &Models, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = vec![
            cx.observe(&models.session, |this, session, cx| {
                if session.read(cx).steamvr_restarting {
                    this.restart_pending = false;
                }
                cx.notify();
            }),
            // Live data arrives every frame; only the device presence and stream link matter here
            cx.observe_in(&models.live, window, |this, live, window, cx| {
                let live = live.read(cx);
                let wired = live.stream_info.as_ref().map(|info| info.wired);
                let link = live.stream_link();
                if live.device_status != this.device_status || wired != this.wired {
                    this.device_status = live.device_status.clone();
                    this.wired = wired;
                    cx.notify();
                }
                if link != this.link {
                    this.link = link;
                    for control in &this.quick_presets {
                        control.update(cx, |control, cx| {
                            control.set_link(link, &this.session, window, cx)
                        });
                    }
                    cx.notify();
                }
            }),
        ];
        let link = models.live.read(cx).stream_link();

        let quick_presets = QUICK_PRESETS
            .iter()
            .map(|&id| {
                let control = cx.new(|cx| PresetControl::new(id, link, models, window, cx));
                subscriptions.push(
                    cx.subscribe(&control, |this, _, event: &PresetApplied, cx| {
                        if event.requires_steamvr_restart && this.session.read(cx).server_connected
                        {
                            this.restart_pending = true;
                            cx.notify();
                        }
                    }),
                );

                control
            })
            .collect();

        let live = models.live.read(cx);
        let device_status = live.device_status.clone();
        let wired = live.stream_info.as_ref().map(|info| info.wired);

        Self {
            session: models.session.clone(),
            device_status,
            wired,
            link,
            live_card: cx.new(|cx| LiveCard::new(models, cx)),
            quick_presets,
            restart_pending: false,
            _subscriptions: subscriptions,
        }
    }

    fn render_hero(
        &self,
        hostname: &str,
        client: &ClientConnectionConfig,
        server_connected: bool,
        desktop_streamer: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let link = Link::of(client);
        let art_color = match link {
            Link::Streaming => theme.foreground,
            Link::Connecting => theme.foreground.opacity(0.7),
            Link::Offline => theme.muted_foreground,
        };
        let art = if is_pico(&client.display_name) {
            PICO_ART
        } else {
            GENERIC_ART
        };

        let (state_tag, state_label, state_color) = match link {
            Link::Streaming => (Tag::success(), "Streaming", theme.success),
            Link::Connecting => (Tag::warning(), "Connecting", theme.warning),
            Link::Offline => (Tag::secondary(), "Not connected", theme.muted_foreground),
        };
        let wired = self.wired.unwrap_or_else(|| {
            client
                .current_ip
                .is_some_and(|address| address.is_loopback())
        });
        let address = match client.current_ip {
            Some(address) => format!("{hostname} · {address}"),
            None => hostname.to_owned(),
        };

        card(cx).child(
            h_flex()
                .gap_6()
                .items_center()
                .child(
                    div()
                        .flex_none()
                        .w(px(200.))
                        .h(px(116.))
                        .child(svg().path(art).size_full().text_color(art_color)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(client.display_name.clone()),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    state_tag.rounded_full().child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(status_dot(state_color))
                                            .child(state_label),
                                    ),
                                )
                                .when(link != Link::Offline, |this| {
                                    this.child(
                                        Tag::secondary().outline().rounded_full().child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    Icon::new(if wired {
                                                        IconName::Cable
                                                    } else {
                                                        IconName::Wifi
                                                    })
                                                    .xsmall(),
                                                )
                                                .child(if wired { "Wired" } else { "Wireless" }),
                                        ),
                                    )
                                }),
                        )
                        .child(caption(address, cx).truncate())
                        .when(!server_connected, |this| {
                            this.child(caption(
                                if cfg!(windows) {
                                    "The streamer is not running. Launch SteamVR or Start Desktop \
                                     from the sidebar to stream."
                                } else {
                                    "The streamer is not running. Launch SteamVR from the sidebar \
                                     to stream."
                                },
                                cx,
                            ))
                        })
                        .when(desktop_streamer, |this| {
                            this.child(caption("Streaming this PC's desktop.", cx))
                        }),
                )
                .when_some(self.device_status.hmd_battery, |this, battery| {
                    this.child(battery_ring(battery, cx))
                }),
        )
    }

    fn render_devices(&self, pico: bool, streaming: bool, cx: &Context<Self>) -> impl IntoElement {
        let status = &self.device_status;

        card(cx)
            .gap_1()
            .child(
                v_flex()
                    .gap_1()
                    .pb_2()
                    .child(section_title("Tracking"))
                    .when(!streaming, |this| {
                        this.child(caption(
                            "Hands, eyes, face and trackers show up here while the headset \
                             streams.",
                            cx,
                        ))
                    }),
            )
            .child(hand_row(
                Hand::Left,
                status.left_hand,
                status.left_battery,
                pico,
                streaming,
                cx,
            ))
            .child(hand_row(
                Hand::Right,
                status.right_hand,
                status.right_battery,
                pico,
                streaming,
                cx,
            ))
            .child(device_row(
                Icon::new(IconName::Footprints),
                "Motion trackers",
                streaming,
                h_flex().gap_3().children(
                    [
                        (BodyTrackerRole::Hips, "Hips"),
                        (BodyTrackerRole::LeftFoot, "Left foot"),
                        (BodyTrackerRole::RightFoot, "Right foot"),
                    ]
                    .into_iter()
                    .map(|(role, label)| {
                        presence(
                            label,
                            streaming && status.motion_trackers.contains(&role),
                            cx,
                        )
                    }),
                ),
                cx,
            ))
            .child(device_row(
                Icon::new(IconName::Eye),
                "Eye tracking",
                streaming,
                tracked_value(streaming, status.eye_tracking, None, cx),
                cx,
            ))
            .child(device_row(
                Icon::new(IconName::ScanFace),
                "Face tracking",
                streaming,
                tracked_value(
                    streaming,
                    status.face_tracking.is_some(),
                    status.face_tracking.map(face_source_name),
                    cx,
                ),
                cx,
            ))
            .child(device_row(
                Icon::new(IconName::PersonStanding),
                "Body tracking",
                streaming,
                tracked_value(streaming, status.body_tracking, None, cx),
                cx,
            ))
    }

    fn render_quick_settings(&self, server_connected: bool, cx: &mut Context<Self>) -> Div {
        card(cx)
            .gap_5()
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(section_title("Quick settings"))
                            .child(caption(
                                match self.link {
                                    StreamLink::Usb => "Saved as soon as you pick them.",
                                    StreamLink::Wifi => {
                                        "Saved as soon as you pick them. Framerate, codec and \
                                         foveation edit the Wi-Fi values, which this stream uses."
                                    }
                                },
                                cx,
                            )),
                    )
                    .child(
                        Button::new("home-more-settings")
                            .label("More settings")
                            .ghost()
                            .small()
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(OpenPage(Page::Settings)), cx)
                            }),
                    ),
            )
            .when(self.restart_pending && server_connected, |this| {
                this.child(steamvr_restart_callout(
                    cx.listener(|this, _, _, cx| {
                        this.restart_pending = false;
                        this.session
                            .update(cx, |session, cx| session.restart_steamvr(cx));
                        cx.notify();
                    }),
                    cx.listener(|this, _, _, cx| {
                        this.restart_pending = false;
                        cx.notify();
                    }),
                    cx,
                ))
            })
            .children(self.quick_presets.iter().cloned())
    }
}

fn column() -> Div {
    v_flex().flex_1().min_w(px(COLUMN_MIN_WIDTH)).gap_5()
}

impl Render for HomePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session_model = self.session.read(cx);
        let server_connected = session_model.server_connected;
        let desktop_streamer = session_model.desktop_streamer;
        let quick_settings = self.render_quick_settings(server_connected, cx);
        let session_model = self.session.read(cx);

        let body = page("home-page", "Home", None, cx);

        let Some(session) = &session_model.session else {
            return body
                .child(
                    card(cx)
                        .items_center()
                        .py_10()
                        .child(
                            Icon::new(IconName::Hourglass)
                                .large()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(section_title("Loading the session"))
                        .child(caption(
                            "The dashboard reads the session from the streamer, or from \
                             session.json while the streamer is stopped.",
                            cx,
                        )),
                )
                .child(quick_settings);
        };

        let Some((hostname, client)) = featured_client(session) else {
            // A headset that announced itself but isn't trusted yet waits on the Devices page
            let waiting = session
                .client_connections
                .values()
                .map(|client| client.display_name.as_str())
                .next();
            return body
                .child(render_onboarding(waiting, cx))
                .child(quick_settings);
        };

        let pico = is_pico(&client.display_name);
        let streaming = Link::of(client) == Link::Streaming;
        let hero = self.render_hero(hostname, client, server_connected, desktop_streamer, cx);

        body.child(hero).child(
            h_flex()
                .w_full()
                .flex_wrap()
                .items_start()
                .gap_5()
                .child(
                    column()
                        .child(self.render_devices(pico, streaming, cx))
                        .child(self.live_card.clone()),
                )
                .child(column().child(quick_settings)),
        )
    }
}

fn render_onboarding(waiting: Option<&str>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (title, text, button) = match waiting {
        Some(name) => (
            SharedString::from(format!("{name} wants to connect")),
            "Trust it on the Devices page to start streaming. Only trust headsets you own.",
            "Review on Devices",
        ),
        None => (
            SharedString::from("Connect your headset"),
            "Open BALVR on the headset. When it's on the same network as this PC, or plugged in \
             with a USB cable, it shows up on the Devices page, where you can trust it and \
             start streaming.",
            "Go to Devices",
        ),
    };

    card(cx).child(
        h_flex()
            .gap_6()
            .items_center()
            .child(
                div().flex_none().w(px(200.)).h(px(108.)).child(
                    svg()
                        .path(GENERIC_ART)
                        .size_full()
                        .text_color(theme.muted_foreground),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(text),
                    )
                    .child(
                        Button::new("home-open-devices")
                            .label(button)
                            .icon(Icon::new(IconName::Headset))
                            .primary()
                            .mt_2()
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(OpenPage(Page::Devices)), cx)
                            }),
                    ),
            ),
    )
}

fn battery_ring(battery: BatteryState, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let gauge = battery.gauge.clamp(0., 1.);

    v_flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .child(
            ProgressCircle::new("home-hmd-battery")
                .value(gauge * 100.)
                .color(battery_color(gauge, cx))
                .accessibility_label("Headset battery")
                .size(px(68.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{:.0}%", gauge * 100.)),
                ),
        )
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .when(battery.plugged, |this| {
                    this.child(
                        Icon::new(IconName::BatteryCharging)
                            .xsmall()
                            .text_color(theme.success),
                    )
                })
                .child(if battery.plugged {
                    "Charging"
                } else {
                    "Battery"
                }),
        )
}

#[derive(Clone, Copy)]
enum Hand {
    Left,
    Right,
}

fn hand_row(
    hand: Hand,
    input: HandInput,
    battery: Option<BatteryState>,
    pico: bool,
    streaming: bool,
    cx: &App,
) -> impl IntoElement {
    let label = match hand {
        Hand::Left => "Left hand",
        Hand::Right => "Right hand",
    };
    let active = streaming && input != HandInput::None;
    let color = if active {
        cx.theme().foreground
    } else {
        cx.theme().muted_foreground
    };

    let icon: AnyElement = match input {
        HandInput::HandTracking => Icon::new(IconName::Hand)
            .text_color(color)
            .into_any_element(),
        HandInput::Controller | HandInput::None if pico => svg()
            .path(match hand {
                Hand::Left => "devices/pico-4-controller-left.svg",
                Hand::Right => "devices/pico-4-controller-right.svg",
            })
            .w(px(20.))
            .h(px(28.))
            .text_color(color)
            .into_any_element(),
        HandInput::Controller | HandInput::None => Icon::new(IconName::Gamepad2)
            .text_color(color)
            .into_any_element(),
    };
    let value = match input {
        HandInput::Controller => "Controller",
        HandInput::HandTracking => "Hand tracking",
        HandInput::None => "Not tracked",
    };
    let value = match battery.filter(|_| streaming) {
        Some(battery) => format!(
            "{value} · {:.0}%{}",
            battery.gauge.clamp(0., 1.) * 100.,
            if battery.plugged { " charging" } else { "" }
        ),
        None => value.to_string(),
    };

    device_row(icon, label, streaming, presence(value, active, cx), cx)
}

/// Row of the devices card: a 32 px icon slot, a label and the state on the right.
fn device_row(
    icon: impl IntoElement,
    label: &'static str,
    streaming: bool,
    value: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();

    h_flex()
        .gap_3()
        .items_center()
        .min_h(px(40.))
        .border_t_1()
        .border_color(theme.border.opacity(0.5))
        .child(
            div()
                .flex_none()
                .size(px(32.))
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child(icon),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(if streaming {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child(label),
        )
        .child(value)
}

/// State with a status light: lit when present.
fn presence(label: impl Into<SharedString>, present: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();

    h_flex()
        .gap_1p5()
        .items_center()
        .text_sm()
        .text_color(if present {
            theme.foreground
        } else {
            theme.muted_foreground
        })
        .child(status_dot(if present {
            theme.success
        } else {
            theme.border
        }))
        .child(label.into())
}

fn tracked_value(
    streaming: bool,
    tracked: bool,
    source: Option<&'static str>,
    cx: &App,
) -> AnyElement {
    if !streaming {
        return presence("Not tracked", false, cx).into_any_element();
    }
    let label: SharedString = match (tracked, source) {
        (true, Some(source)) => format!("Tracked · {source}").into(),
        (true, None) => "Tracked".into(),
        (false, _) => "Not tracked".into(),
    };

    presence(label, tracked, cx).into_any_element()
}

/// Live stream readouts. Its own view so the 90 Hz statistics re-render only this card, and
/// throttled to `LIVE_REFRESH_INTERVAL`.
struct LiveCard {
    session: Entity<SessionModel>,
    live: Entity<super::models::LiveModel>,
    refresh: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl LiveCard {
    fn new(models: &Models, cx: &mut Context<Self>) -> Self {
        Self {
            session: models.session.clone(),
            live: models.live.clone(),
            refresh: None,
            _subscriptions: vec![
                cx.observe(&models.session, |_, _, cx| cx.notify()),
                cx.observe(&models.live, |this, _, cx| this.schedule_refresh(cx)),
            ],
        }
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh.is_some() {
            return;
        }
        self.refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LIVE_REFRESH_INTERVAL).await;
            this.update(cx, |this, cx| {
                this.refresh = None;
                cx.notify();
            })
            .ok();
        }));
    }
}

impl Render for LiveCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let streaming = self
            .session
            .read(cx)
            .active_client()
            .is_some_and(|(_, client)| client.connection_state == ConnectionState::Streaming);
        let live = self.live.read(cx);
        let theme = cx.theme();

        let header = h_flex()
            .gap_2()
            .items_center()
            .child(Icon::new(IconName::Activity).text_color(theme.muted_foreground))
            .child(section_title("Live").flex_1())
            .child(
                Button::new("home-performance")
                    .label("Details")
                    .ghost()
                    .small()
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(OpenPage(Page::Performance)), cx)
                    }),
            );

        let summary = live.summary.as_ref().filter(|_| streaming);
        let Some(summary) = summary else {
            return card(cx).child(header).child(
                v_flex()
                    .items_center()
                    .gap_1()
                    .py_6()
                    .child(div().text_sm().child(if streaming {
                        "Waiting for statistics"
                    } else {
                        "Not streaming"
                    }))
                    .child(caption(
                        "Latency, frame rate and bitrate appear here while the headset streams.",
                        cx,
                    )),
            );
        };

        let latencies = live
            .history
            .iter()
            .map(|graph| graph.total_pipeline_latency_s * 1000.)
            .collect::<Vec<_>>();
        let peak = latencies.iter().copied().fold(0., f32::max);

        card(cx)
            .child(header)
            .child(
                h_flex()
                    .gap_8()
                    .flex_wrap()
                    .child(stat(
                        "Latency",
                        format!("{:.0}", summary.total_latency_ms),
                        "ms",
                        cx,
                    ))
                    .child(stat(
                        "Frame rate",
                        summary.client_fps.to_string(),
                        "fps",
                        cx,
                    ))
                    .child(stat(
                        "Bitrate",
                        format!("{:.1}", summary.video_mbits_per_sec),
                        "Mbps",
                        cx,
                    )),
            )
            .when(latencies.len() > 1, |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .child(caption("Total latency", cx))
                                .child(caption(format!("peak {peak:.0} ms"), cx)),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(56.))
                                .border_b_1()
                                .border_color(theme.border)
                                .child(latency_sparkline(
                                    latencies,
                                    peak,
                                    theme.primary,
                                    theme.primary.opacity(0.15),
                                )),
                        ),
                )
            })
            .when_some(live.stream_info.as_ref(), |this, info| {
                let desktop = self.session.read(cx).desktop_streamer;
                this.child(stream_info_line(info, desktop, cx))
            })
    }
}

fn stream_info_line(info: &StreamInfo, desktop: bool, cx: &App) -> impl IntoElement {
    let size = if desktop {
        format!("{}×{} picture", info.view_width, info.view_height)
    } else {
        format!("{}×{} per eye", info.view_width, info.view_height)
    };
    h_flex()
        .gap_2()
        .items_center()
        .flex_wrap()
        .child(caption(
            format!(
                "{} · {} · {:.0} Hz",
                codec_name(info.codec),
                size,
                info.fps
            ),
            cx,
        ))
        .when(info.ten_bit, |this| {
            this.child(Tag::secondary().small().child("10-bit"))
        })
        .when(info.hdr, |this| {
            this.child(Tag::secondary().small().child("HDR"))
        })
        .when(info.foveated_encoding, |this| {
            this.child(Tag::secondary().small().child("Foveated"))
        })
}

/// Area chart of `samples` scaled so `peak` sits a little under the top edge.
fn latency_sparkline(samples: Vec<f32>, peak: f32, line: Hsla, fill: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let top = peak.max(1.) * 1.15;
            let step = bounds.size.width.as_f32() / (samples.len() - 1) as f32;
            let height = bounds.size.height.as_f32();
            let at = |index: usize, value: f32| {
                point(
                    bounds.origin.x + px(step * index as f32),
                    bounds.origin.y + px(height * (1. - (value / top).clamp(0., 1.))),
                )
            };

            let mut area = PathBuilder::fill();
            area.move_to(bounds.bottom_left());
            for (index, &value) in samples.iter().enumerate() {
                area.line_to(at(index, value));
            }
            area.line_to(bounds.bottom_right());
            area.close();
            if let Ok(path) = area.build() {
                window.paint_path(path, fill);
            }

            let mut stroke = PathBuilder::stroke(px(1.5));
            stroke.move_to(at(0, samples[0]));
            for (index, &value) in samples.iter().enumerate().skip(1) {
                stroke.line_to(at(index, value));
            }
            if let Ok(path) = stroke.build() {
                window.paint_path(path, line);
            }
        },
    )
    .size_full()
}
