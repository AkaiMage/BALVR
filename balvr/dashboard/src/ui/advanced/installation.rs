//! Setup wizard, firewall rules and the OpenVR driver registry.

use crate::{
    data_sources::ServerRequest,
    ui::{
        OpenSetupWizard,
        models::{self, Models},
        widgets,
    },
};
use gpui_kit::{
    Context, IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Task, Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        scroll::ScrollableElement,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
};
use std::time::Duration;

/// How often the driver list is refreshed while the tab is on screen, as SteamVR or other
/// tools may change it at any time.
const DRIVER_UPDATE_INTERVAL: Duration = Duration::from_secs(1);

enum DriverPollState {
    Idle,
    /// Refreshes the driver list while the tab is on screen. Dropping `_task` stops the refresh.
    Active {
        _task: Task<()>,
        /// Set by every render and cleared by every refresh: still unset at the next refresh means
        /// the tab went off screen.
        rendered_since_tick: bool,
    },
}

pub struct InstallationTab {
    models: Models,
    poll: DriverPollState,
    _subscription: Subscription,
}

impl InstallationTab {
    pub fn new(models: &Models, _: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            models: models.clone(),
            poll: DriverPollState::Idle,
            _subscription: cx.observe(&models.session, |_, _, cx| cx.notify()),
        }
    }

    /// Stops refreshing the driver list, until the tab is shown again.
    pub fn stop_polling(&mut self) {
        self.poll = DriverPollState::Idle;
    }

    fn on_render(&mut self, cx: &mut Context<Self>) {
        match &mut self.poll {
            DriverPollState::Active {
                rendered_since_tick,
                ..
            } => {
                *rendered_since_tick = true;
            }
            DriverPollState::Idle => {
                let task = cx.spawn(async move |this, cx| {
                    loop {
                        let shown = this
                            .update(cx, |this, cx| match &mut this.poll {
                                DriverPollState::Active {
                                    rendered_since_tick,
                                    ..
                                } if *rendered_since_tick => {
                                    *rendered_since_tick = false;
                                    models::request(cx, ServerRequest::GetDriverList);
                                    // Renders again only if still on screen, which marks it as shown
                                    cx.notify();
                                    true
                                }
                                _ => {
                                    this.poll = DriverPollState::Idle;
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if !shown {
                            break;
                        }

                        cx.background_executor().timer(DRIVER_UPDATE_INTERVAL).await;
                    }
                });
                self.poll = DriverPollState::Active {
                    _task: task,
                    rendered_since_tick: true,
                };
            }
        }
    }
}

impl Render for InstallationTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.on_render(cx);

        let drivers = self.models.session.read(cx).drivers.clone();

        let setup = widgets::card(cx)
            .flex_none()
            .child(widgets::section_title("Setup wizard"))
            .child(widgets::caption(
                "Walks through first-time setup again: plugging in your headset, automatic \
                 preparation, headset audio driver, and choosing Desktop or VR.",
                cx,
            ))
            .child(
                h_flex().child(
                    Button::new("run-setup-wizard")
                        .label("Run setup wizard")
                        .icon(IconName::Sparkles)
                        .primary()
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(OpenSetupWizard), cx)
                        }),
                ),
            );

        let audio_driver = cfg!(windows).then(|| {
            widgets::audio_driver_card("install-audio-driver", self.models.session.clone(), cx)
        });

        #[cfg(target_os = "linux")]
        let dfr_dxvk_card = Some({
            let status = crate::dfr_dxvk_linux::probe();
            let status_text = if status.proton_count == 0 {
                "No Proton installations found under Steam.".to_string()
            } else if status.patched_count > 0 {
                let tag = status
                    .cached_tag
                    .as_deref()
                    .map(|t| format!(" ({t})"))
                    .unwrap_or_default();
                format!(
                    "Patched on {}/{} Proton installs{tag}. Originals are backed up and automatically \
                     restored when SteamVR/BALVR exits.",
                    status.patched_count, status.proton_count
                )
            } else {
                format!(
                    "Stock DXVK ({} Proton installs detected). Enable Headset → Eye tracking → \
                     Dynamic Foveated Rendering (DXVK VRS) to auto-apply when SteamVR starts and \
                     auto-restore on exit.",
                    status.proton_count
                )
            };
            widgets::card(cx)
                .flex_none()
                .child(widgets::section_title(
                    "Dynamic Foveated Rendering (Linux Proton DXVK)",
                ))
                .child(widgets::caption(status_text, cx))
                .child(widgets::caption(
                    "Automatically configures DXVK_GAZE_VRS via Proton's user_settings.py — no \
                     Steam launch options needed (any Steam launch options override defaults).",
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("apply-linux-dfr-dxvk")
                                .label(if status.patched_count > 0 {
                                    "Reapply DXVK patch"
                                } else {
                                    "Apply DXVK patch now"
                                })
                                .icon(IconName::Play)
                                .when(status.patched_count == 0, |b| b.primary())
                                .when(status.patched_count > 0, |b| b.outline())
                                .on_click(cx.listener(|_, _, _, cx| {
                                    if let Err(e) = crate::dfr_dxvk_linux::apply_all() {
                                        balvr_common::error!(
                                            "Failed to apply Linux DFR DXVK patch: {e:#}"
                                        );
                                    }
                                    cx.notify();
                                })),
                        )
                        .when(status.patched_count > 0, |row| {
                            row.child(
                                Button::new("restore-linux-dfr-dxvk")
                                    .label("Restore stock DXVK")
                                    .icon(IconName::Undo)
                                    .outline()
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        if let Err(e) = crate::dfr_dxvk_linux::restore_all() {
                                            balvr_common::error!(
                                                "Failed to restore stock Proton DXVK: {e:#}"
                                            );
                                        }
                                        cx.notify();
                                    })),
                            )
                        }),
                )
        });
        #[cfg(not(target_os = "linux"))]
        let dfr_dxvk_card: Option<gpui_kit::Div> = None;

        let autostart_card =
            (cfg!(windows) || cfg!(target_os = "linux")).then(|| {
                let enabled = crate::autostart::is_enabled();
                let os_label = if cfg!(windows) { "Windows" } else { "Login" };
                widgets::card(cx)
                .flex_none()
                .child(widgets::section_title(format!("Background agent (Start with {os_label})")))
                .child(widgets::caption(
                    if cfg!(windows) {
                        "Starts a lightweight tray agent when you sign into Windows so you can launch \
                         VR or Desktop directly from inside the headset without opening the dashboard."
                    } else {
                        "Starts a lightweight background agent when you sign in (via XDG autostart) so \
                         you can launch VR or Desktop directly from inside the headset without opening the dashboard."
                    },
                    cx,
                ))
                .child(
                    h_flex().gap_2().child(
                        Button::new("toggle-autostart-agent")
                            .label(if enabled {
                                "Enabled — Click to disable".to_string()
                            } else {
                                format!("Enable Start with {os_label}")
                            })
                            .icon(if enabled {
                                IconName::Check
                            } else {
                                IconName::Play
                            })
                            .when(enabled, |b| b.primary())
                            .when(!enabled, |b| b.outline())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if let Err(e) = crate::autostart::set_enabled(!enabled) {
                                    balvr_common::error!(
                                        "Failed to update startup setting: {e:#}"
                                    );
                                }
                                cx.notify();
                            })),
                    ),
                )
            });

        let firewall = widgets::card(cx)
            .flex_none()
            .child(widgets::section_title("Firewall"))
            .child(widgets::caption(
                "Allows BALVR through the system firewall so the headset can find this PC and \
                 stream from it. Removing the rules blocks incoming connections again.",
                cx,
            ))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("add-firewall-rules")
                            .label("Add firewall rules")
                            .icon(IconName::ShieldCheck)
                            .outline()
                            .on_click(|_, _, cx| {
                                models::request(cx, ServerRequest::AddFirewallRules)
                            }),
                    )
                    .child(
                        Button::new("remove-firewall-rules")
                            .label("Remove firewall rules")
                            .ghost()
                            .on_click(|_, _, cx| {
                                models::request(cx, ServerRequest::RemoveFirewallRules)
                            }),
                    ),
            );

        let theme = cx.theme();
        let driver_list = if drivers.is_empty() {
            div()
                .py_2()
                .child(widgets::caption("No OpenVR drivers are registered.", cx))
                .into_any_element()
        } else {
            v_flex()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .children(drivers.into_iter().enumerate().map(|(index, path)| {
                    let label = SharedString::from(path.to_string_lossy().into_owned());
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_2()
                        .gap_3()
                        .items_center()
                        .when(index > 0, |this| {
                            this.border_t_1().border_color(theme.border)
                        })
                        .child(
                            Icon::new(IconName::FolderOpen)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_family(theme.mono_font_family.clone())
                                .child(label.clone()),
                        )
                        .child(
                            Button::new(("unregister-driver", index))
                                .label("Remove")
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .tooltip(label)
                                .on_click(move |_, _, cx| {
                                    models::request(
                                        cx,
                                        ServerRequest::UnregisterDriver(path.clone()),
                                    )
                                }),
                        )
                }))
                .into_any_element()
        };

        let drivers = widgets::card(cx)
            .flex_none()
            .child(widgets::section_title("Registered OpenVR drivers"))
            .child(widgets::caption(
                "SteamVR loads every driver listed here. Keep a single BALVR driver registered: \
                 the one of the installation you use. SteamVR must be installed and opened once; \
                 if BALVR doesn't connect, check SteamVR → Settings → Startup/Shutdown → Manage \
                 Add-ons and ensure BALVR is enabled.",
                cx,
            ))
            .child(driver_list)
            .child(
                h_flex().child(
                    Button::new("register-balvr-driver")
                        .label("Register BALVR driver")
                        .icon(IconName::Plus)
                        .outline()
                        .on_click(|_, _, cx| {
                            models::request(cx, ServerRequest::RegisterBalvrDriver)
                        }),
                ),
            );

        v_flex()
            .size_full()
            .px_8()
            .py_5()
            .gap_5()
            .child(setup)
            .when_some(autostart_card, |this, card| this.child(card))
            .when_some(audio_driver, |this, card| this.child(card))
            .when_some(dfr_dxvk_card, |this, card| this.child(card))
            .child(firewall)
            .child(drivers)
            .overflow_y_scrollbar()
            .id("advanced-installation")
    }
}
