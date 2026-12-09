//! Everyday controls. Readiness comes from the session; tracking is only live while streaming.

use super::{
    OpenPage, OpenVideoPicker, Page,
    models::{self, AudioDriverStatus, Models, SessionModel},
    widgets::{battery_color, caption, card, section_title, status_dot, wired_preparation_text},
};
use crate::data_sources::{ServerRequest, WiredPreparationStatus};
use balvr_common::{ConnectionState, MotionTrackerPosition};
use balvr_events::{DeviceStatus, HandInput};
use balvr_packets::PathValuePair;
use balvr_session::{ClientConnectionConfig, SessionConfig};
use gpui_kit::{
    App, Context, Div, Entity, FontWeight, IntoElement, ParentElement, Render, SharedString,
    Styled, Subscription, Task, Window,
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        h_flex,
        switch::Switch,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px, svg,
};
use std::time::Duration;

/// Prefer the live headset, then a paired one. Stable ordering avoids changing the featured device.
fn featured_client(session: &SessionConfig) -> Option<&ClientConnectionConfig> {
    session
        .client_connections
        .iter()
        .min_by_key(|(hostname, client)| {
            let rank = match client.connection_state {
                ConnectionState::Streaming => 0,
                ConnectionState::Connecting | ConnectionState::Connected => 1,
                _ if client.trusted => 2,
                _ => 3,
            };
            (rank, *hostname)
        })
        .map(|(_, client)| client)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamAction {
    Desktop,
    Vr,
    Stop,
}

enum StreamActionState {
    Idle,
    Pending {
        action: StreamAction,
        _timeout: Task<()>,
    },
}

impl StreamActionState {
    fn pending_action(&self) -> Option<StreamAction> {
        match self {
            Self::Idle => None,
            Self::Pending { action, .. } => Some(*action),
        }
    }

    fn is_pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }
}

pub struct HomePage {
    session: Entity<SessionModel>,
    device_status: DeviceStatus,
    action_state: StreamActionState,
    _subscriptions: Vec<Subscription>,
}

impl HomePage {
    pub fn new(models: &Models, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe(&models.session, |this, session, cx| {
                let streamer = session.read(cx).streamer_kind();
                let finished = match this.action_state.pending_action() {
                    Some(StreamAction::Desktop) => {
                        streamer == Some(crate::data_sources::StreamerKind::Desktop)
                    }
                    Some(StreamAction::Vr) => {
                        streamer == Some(crate::data_sources::StreamerKind::SteamVr)
                    }
                    Some(StreamAction::Stop) => streamer.is_none(),
                    None => false,
                };
                if finished {
                    this.action_state = StreamActionState::Idle;
                }
                cx.notify();
            }),
            // Do not rebuild the overview for every performance sample.
            cx.observe(&models.live, |this, live, cx| {
                let status = &live.read(cx).device_status;
                if *status != this.device_status {
                    this.device_status.clone_from(status);
                    cx.notify();
                }
            }),
        ];
        Self {
            session: models.session.clone(),
            device_status: models.live.read(cx).device_status.clone(),
            action_state: StreamActionState::Idle,
            _subscriptions: subscriptions,
        }
    }

    fn stream_action(&mut self, action: StreamAction, cx: &mut Context<Self>) {
        if self.action_state.is_pending() {
            return;
        }
        match action {
            StreamAction::Desktop => cx
                .background_executor()
                .spawn(async {
                    crate::desktop::launch(&crate::get_filesystem_layout());
                })
                .detach(),
            StreamAction::Vr => cx
                .background_executor()
                .spawn(async {
                    crate::steamvr_launcher::LAUNCHER.lock().launch_steamvr();
                })
                .detach(),
            StreamAction::Stop => models::request(cx, ServerRequest::ShutdownSteamvr),
        }
        // A failed launch must not leave the controls disabled indefinitely. The backend owns
        // error reporting; elapsed time never means that a streamer is running.
        let timeout = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(15))
                .await;
            this.update(cx, |this, cx| {
                this.action_state = StreamActionState::Idle;
                cx.notify();
            })
            .ok();
        });
        self.action_state = StreamActionState::Pending {
            action,
            _timeout: timeout,
        };
        cx.notify();
    }

    fn headset_card(
        &self,
        client: Option<&ClientConnectionConfig>,
        connected: bool,
        preparation: &WiredPreparationStatus,
        cx: &mut Context<Self>,
    ) -> Div {
        let streaming =
            connected && client.is_some_and(|c| c.connection_state == ConnectionState::Streaming);
        let paired = client.is_some_and(|c| c.trusted);
        let connecting = connected
            && client.is_some_and(|c| {
                matches!(
                    c.connection_state,
                    ConnectionState::Connecting | ConnectionState::Connected
                )
            });
        let (state, detail) = if streaming {
            ("Connected", "Your headset is receiving the stream.")
        } else if connecting {
            (
                "Connecting",
                "BALVR is connecting your headset. Keep the USB cable plugged in.",
            )
        } else if matches!(preparation, WiredPreparationStatus::Failed(_)) {
            (
                "Setup needs attention",
                "Open Headset setup for the error and next steps.",
            )
        } else if *preparation != WiredPreparationStatus::StreamerOwned {
            wired_preparation_text(preparation)
        } else if paired {
            (
                "Waiting for headset",
                "Keep your headset plugged in and awake. BALVR handles the connection.",
            )
        } else if client.is_some() {
            (
                "Approval needed",
                "Approve your headset in Headset setup > Advanced connection options.",
            )
        } else {
            (
                "Plug in your headset",
                "Use a USB data cable. Allow USB debugging in the headset if asked.",
            )
        };
        let ready = *preparation == WiredPreparationStatus::Ready;
        let tracker_count = self.device_status.motion_trackers.len();
        status_card(
            IconName::Headset,
            "Headset",
            state.to_owned(),
            streaming || ready,
            cx,
        )
        .when(streaming, |this| {
            this.when_some(self.device_status.hmd_battery, |this, battery| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(battery_color(battery.gauge, cx))
                        .child(format!(
                            "{:.0}% battery{}",
                            battery.gauge.clamp(0., 1.) * 100.,
                            if battery.plugged { " · charging" } else { "" }
                        )),
                )
            })
            .when(tracker_count > 0, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(if self.device_status.body_tracking {
                            cx.theme().success
                        } else {
                            cx.theme().muted_foreground
                        })
                        .child(format!(
                            "{tracker_count} motion tracker{} · {}",
                            if tracker_count == 1 { "" } else { "s" },
                            if self.device_status.body_tracking {
                                "tracking"
                            } else {
                                "needs calibration"
                            }
                        )),
                )
            })
        })
        .child(description(detail.to_owned(), cx).flex_1().min_h_0())
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .child(
                    Button::new("overview-headset-setup")
                        .label("Headset setup")
                        .outline()
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(OpenPage(Page::Devices)), cx)
                        }),
                )
                .child(
                    Button::new("overview-tracking-details")
                        .label("Tracking details")
                        .icon(IconName::Footprints)
                        .ghost()
                        .on_click(cx.listener(|_, _, window, cx| {
                            let home = cx.entity();
                            window.open_dialog(cx, move |dialog, _, cx| {
                                dialog
                                    .title("Trackers & hands")
                                    .w(px(460.))
                                    .child(home.read(cx).tracking_details(cx))
                            });
                        })),
                ),
        )
    }

    fn audio_card(&self, streaming: bool, cx: &mut Context<Self>) -> Div {
        let model = self.session.read(cx);
        let desktop_active = model.is_desktop_streamer();
        let audio = model.session().map(|s| {
            if desktop_active {
                &s.desktop_settings.audio
            } else {
                &s.session_settings.audio
            }
        });
        let speakers_on = audio.is_some_and(|a| a.game_audio.enabled);
        let mic_on = audio.is_some_and(|a| a.microphone.enabled);
        let driver = model.audio_driver.clone();
        let restart_required =
            cfg!(windows) && matches!(driver, AudioDriverStatus::RestartRequired);
        let driver_missing = cfg!(windows)
            && !matches!(
                driver,
                AudioDriverStatus::Installed | AudioDriverStatus::RestartRequired
            );
        let driver_installing = matches!(driver, AudioDriverStatus::Installing);
        let loaded = audio.is_some();

        let (state, active): (&str, bool) = if !loaded {
            ("Loading…", false)
        } else if driver_installing {
            ("Installing driver…", false)
        } else if restart_required {
            ("Restart PC to finish", false)
        } else if driver_missing {
            ("Driver not installed", false)
        } else if speakers_on || mic_on {
            ("Ready", true)
        } else {
            ("Off", false)
        };

        let session_install = self.session.clone();
        status_card(IconName::Volume2, "Headset audio", state, active, cx)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_2()
                    .child(audio_toggle_row(
                        "overview-audio-speakers",
                        "Headset speakers",
                        "Play PC audio through the headset",
                        speakers_on,
                        !loaded,
                        |enabled, _, cx| set_audio_toggle(cx, "game_audio", *enabled),
                        cx,
                    ))
                    .child(audio_toggle_row(
                        "overview-audio-mic",
                        "Headset microphone",
                        "Use the headset mic in PC apps",
                        mic_on,
                        !loaded,
                        |enabled, _, cx| set_audio_toggle(cx, "microphone", *enabled),
                        cx,
                    ))
                    .when(restart_required, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().warning)
                                .child("Restart your PC to activate BALVR Headset audio."),
                        )
                    })
                    .when(streaming && !restart_required, |this| {
                        this.child(caption(
                            "Changes apply on the next stream. You can also switch playback \
                             devices in Windows anytime.",
                            cx,
                        ))
                    }),
            )
            .when(driver_missing, |this| {
                this.child(
                    h_flex().gap_2().items_center().child(
                        Button::new("overview-install-audio-driver")
                            .label(if driver_installing {
                                "Installing driver…"
                            } else {
                                "Install audio driver"
                            })
                            .icon(IconName::Download)
                            .outline()
                            .disabled(driver_installing)
                            .on_click(move |_, _, cx| {
                                session_install
                                    .update(cx, |model, cx| model.install_audio_driver(cx));
                            }),
                    ),
                )
            })
    }

    fn tracking_details(&self, cx: &App) -> Div {
        let session = self.session.read(cx);
        let streaming = session.is_connected()
            && session
                .session()
                .and_then(featured_client)
                .is_some_and(|client| client.connection_state == ConnectionState::Streaming);
        let status = &self.device_status;
        v_flex()
            .gap_3()
            .child(tracking_row(
                "Left hand",
                hand_state(status.left_hand, streaming),
                streaming && status.left_hand != HandInput::None,
                cx,
            ))
            .child(tracking_row(
                "Right hand",
                hand_state(status.right_hand, streaming),
                streaming && status.right_hand != HandInput::None,
                cx,
            ))
            .children(motion_tracker_rows(streaming, status, cx))
            .child(tracking_row(
                "Eyes",
                tracking_state(streaming, status.eye_tracking),
                streaming && status.eye_tracking,
                cx,
            ))
            .child(tracking_row(
                "Face",
                tracking_state(streaming, status.face_tracking.is_some()),
                streaming && status.face_tracking.is_some(),
                cx,
            ))
            .child(caption(
                "Available tracking depends on your headset and the features you've enabled.",
                cx,
            ))
    }

    fn streamer_card(
        &self,
        kind: crate::data_sources::StreamerKind,
        active_streamer: Option<crate::data_sources::StreamerKind>,
        cx: &mut Context<Self>,
    ) -> Div {
        let desktop = kind == crate::data_sources::StreamerKind::Desktop;
        let active = active_streamer == Some(kind);
        let other_active = active_streamer.is_some() && !active;
        let action = if desktop {
            StreamAction::Desktop
        } else {
            StreamAction::Vr
        };
        let pending = self.action_state.pending_action();
        let starting = pending == Some(action);
        let stopping = active && pending == Some(StreamAction::Stop);
        let unsupported = desktop && !cfg!(any(windows, target_os = "linux"));
        let state = if stopping {
            "Stopping"
        } else if active {
            "On"
        } else if starting {
            "Starting"
        } else {
            "Off"
        };
        let title = if desktop {
            "Desktop streamer"
        } else {
            "VR streamer"
        };
        let detail = if unsupported {
            "Desktop streaming is available on Windows. You can still use VR streaming here."
        } else if other_active {
            if desktop {
                "Stop the VR streamer first to switch to your desktop."
            } else {
                "Stop the desktop streamer first to switch to VR."
            }
        } else if active {
            if desktop {
                "Your PC is ready to share windows and videos with your headset."
            } else {
                "Your PC is ready for VR. Open a game in SteamVR to play."
            }
        } else if desktop {
            "Use your PC on a big screen in your headset. Work, browse or watch a video."
        } else {
            "Play PC VR games in your headset. Starts SteamVR for you."
        };
        status_card(
            if desktop {
                IconName::Monitor
            } else {
                IconName::Gamepad2
            },
            title,
            state,
            active,
            cx,
        )
        .child(description(detail, cx).flex_1().min_h_0())
        .child(
            h_flex()
                .gap_2()
                .flex_none()
                .child(
                    Button::new(if desktop {
                        "overview-desktop"
                    } else {
                        "overview-vr"
                    })
                    .label(if stopping {
                        "Stopping…"
                    } else if starting {
                        "Starting…"
                    } else if active {
                        if desktop { "Stop desktop" } else { "Stop VR" }
                    } else if desktop {
                        "Start desktop"
                    } else {
                        "Start VR"
                    })
                    .when(!active, |button| button.primary())
                    .when(active, |button| button.outline())
                    .disabled(self.action_state.is_pending() || other_active || unsupported)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.stream_action(if active { StreamAction::Stop } else { action }, cx)
                    })),
                )
                .when(desktop && active, |this| {
                    this.child(
                        Button::new("overview-open-video")
                            .label("Open video")
                            .icon(IconName::Film)
                            .ghost()
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(OpenVideoPicker), cx)
                            }),
                    )
                })
                .when(!desktop && active, |this| {
                    let session = self.session.clone();
                    let restarting = session.read(cx).steamvr_restarting;
                    this.child(
                        Button::new("overview-restart-vr")
                            .label("Restart VR")
                            .icon(IconName::RotateCw)
                            .ghost()
                            .disabled(self.action_state.is_pending() || restarting)
                            .on_click(move |_, _, cx| {
                                session.update(cx, |model, cx| model.restart_steamvr(cx));
                            }),
                    )
                }),
        )
    }
}

impl Render for HomePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (active_streamer, streaming, client, preparation, title, guidance, art) = {
            let session = self.session.read(cx);
            let active_streamer = session.streamer_kind();
            let connected = active_streamer.is_some();
            let client = session.session().and_then(featured_client).cloned();
            let streaming = connected
                && client
                    .as_ref()
                    .is_some_and(|c| c.connection_state == ConnectionState::Streaming);
            let preparation = session.wired_preparation.clone();
            let loading = session.session().is_none();
            let (title, guidance) = if loading {
                (
                    "Getting things ready",
                    "Checking your saved headset and streamer status…",
                )
            } else if streaming {
                (
                    "You're connected",
                    "Put on your headset. Your PC is ready when you are.",
                )
            } else if preparation == WiredPreparationStatus::Ready && !connected {
                (
                    "What would you like to do?",
                    "Your headset is ready. Choose desktop for a big screen, or VR for games.",
                )
            } else if connected {
                (
                    "Your PC is ready",
                    "Keep your headset plugged in and awake. BALVR handles the connection.",
                )
            } else {
                (
                    "Plug in. Pick your experience.",
                    "Plug in your headset. BALVR installs and opens the app for you.",
                )
            };
            let art = if client.as_ref().is_some_and(|c| {
                matches!(
                    c.display_name.as_str(),
                    "Pico 4" | "Pico 4 Pro" | "Pico 4 Enterprise"
                )
            }) {
                "devices/pico-4-enterprise.svg"
            } else {
                "devices/generic-headset.svg"
            };
            (
                active_streamer,
                streaming,
                client,
                preparation,
                title,
                guidance,
                art,
            )
        };
        let headset =
            self.headset_card(client.as_ref(), active_streamer.is_some(), &preparation, cx);
        let audio = self.audio_card(streaming, cx);
        let compact = window.viewport_size().height < px(680.);
        let hero = h_flex()
            .flex_none()
            .p_3()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .bg(cx.theme().primary.opacity(0.08))
            .border_color(cx.theme().primary.opacity(0.25))
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(description(guidance, cx)),
                    )
                    .child(
                        svg()
                            .path(art)
                            .w(px(if compact { 72. } else { 110. }))
                            .h(px(if compact { 44. } else { 64. }))
                            .flex_none()
                            .text_color(cx.theme().primary),
                    ),
            );
        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .child(hero)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .items_stretch()
                    .child(headset)
                    .child(audio),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .items_stretch()
                    .child(self.streamer_card(
                        crate::data_sources::StreamerKind::Desktop,
                        active_streamer,
                        cx,
                    ))
                    .child(self.streamer_card(
                        crate::data_sources::StreamerKind::SteamVr,
                        active_streamer,
                        cx,
                    )),
            )
    }
}

fn status_card(
    icon: IconName,
    title: &'static str,
    state: impl Into<SharedString>,
    active: bool,
    cx: &App,
) -> Div {
    card(cx)
        .flex_1()
        .min_w_0()
        .min_h_0()
        .p_3()
        .gap_2()
        .child(
            h_flex()
                .gap_3()
                .items_center()
                .child(
                    div()
                        .size(px(24.))
                        .rounded(cx.theme().radius_lg)
                        .bg(cx.theme().primary.opacity(0.1))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(cx.theme().primary)
                        .child(Icon::new(icon).small()),
                )
                .child(section_title(title)),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if active {
                    cx.theme().success
                } else {
                    cx.theme().muted_foreground
                })
                .child(status_dot(if active {
                    cx.theme().success
                } else {
                    cx.theme().muted_foreground
                }))
                .child(state.into()),
        )
}

fn description(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn hand_state(input: HandInput, streaming: bool) -> &'static str {
    if !streaming {
        return "Waiting for stream";
    }
    match input {
        HandInput::Controller => "Controller connected",
        HandInput::HandTracking => "Hand tracking on",
        HandInput::None => "Not detected",
    }
}

fn tracking_state(streaming: bool, tracked: bool) -> &'static str {
    if !streaming {
        "Waiting for stream"
    } else if tracked {
        "Tracking"
    } else {
        "Not detected"
    }
}

/// One row per connected tracker, or one row saying there are none.
fn motion_tracker_rows(streaming: bool, status: &DeviceStatus, cx: &App) -> Vec<Div> {
    if !streaming || status.motion_trackers.is_empty() {
        return vec![tracking_row(
            "Motion trackers",
            tracking_state(streaming, false),
            false,
            cx,
        )];
    }

    status
        .motion_trackers
        .iter()
        .map(|tracker| {
            let label = match tracker.position {
                MotionTrackerPosition::Waist => "Waist",
                MotionTrackerPosition::LeftAnkle => "Left ankle",
                MotionTrackerPosition::RightAnkle => "Right ankle",
                MotionTrackerPosition::Unknown => "Motion tracker",
            };
            // Pico's body tracking only tracks once the connected trackers are calibrated.
            let tracking = if status.body_tracking {
                "Tracking"
            } else {
                "Not tracking"
            };
            let state = match tracker.battery {
                Some(battery) => format!("{tracking} · {:.0}%", battery * 100.0),
                None => tracking.to_owned(),
            };
            tracking_row(label, state, status.body_tracking, cx)
        })
        .collect()
}

fn tracking_row(
    label: &'static str,
    state: impl Into<SharedString>,
    active: bool,
    cx: &App,
) -> Div {
    h_flex()
        .gap_2()
        .flex_wrap()
        .justify_between()
        .items_center()
        .text_sm()
        .child(div().child(label))
        .child(
            div()
                .text_color(if active {
                    cx.theme().success
                } else {
                    cx.theme().muted_foreground
                })
                .child(state.into()),
        )
}

fn audio_toggle_row(
    id: &'static str,
    label: &'static str,
    subtitle: &'static str,
    checked: bool,
    disabled: bool,
    on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    h_flex()
        .gap_3()
        .items_center()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
                .child(caption(subtitle, cx)),
        )
        .child(
            Switch::new(id)
                .checked(checked)
                .disabled(disabled)
                .accessibility_label(label)
                .on_click(on_toggle),
        )
}

/// Keeps headset audio toggles in sync across both VR and Desktop settings.
fn set_audio_toggle(cx: &App, field: &str, enabled: bool) {
    let vr_path = balvr_packets::parse_path(&format!("session_settings.audio.{field}.enabled"))
        .expect("valid VR audio path");
    let desktop_path =
        balvr_packets::parse_path(&format!("desktop_settings.audio.{field}.enabled"))
            .expect("valid Desktop audio path");
    models::set_session_values(
        cx,
        vec![
            PathValuePair {
                path: vr_path,
                value: serde_json::Value::Bool(enabled),
            },
            PathValuePair {
                path: desktop_path,
                value: serde_json::Value::Bool(enabled),
            },
        ],
    );
}
