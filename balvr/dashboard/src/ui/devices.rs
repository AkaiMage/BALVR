//! Headsets the streamer knows about: the USB connection with its Wi-Fi fallback, newly
//! announced headsets waiting to be trusted, and the trusted wireless headsets.

use super::{
    models::{Models, request},
    widgets::{caption, card, page, section_title, status_dot},
};
use crate::data_sources::ServerRequest;
use balvr_common::ConnectionState;
use balvr_packets::ClientConnectionsAction;
use balvr_session::ClientConnectionConfig;
use balvr_sockets::{WIRED_CLIENT_HOSTNAME, WIRELESS_CLIENT_HOSTNAME};
use gpui_kit::{
    App, AppContext, Context, Div, Entity, FontWeight, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        dialog::{DialogAction, DialogClose, DialogFooter},
        h_flex,
        input::{Input, InputState},
        progress::Progress,
        switch::Switch,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use std::net::IpAddr;

type Client = (String, ClientConnectionConfig);

/// Hostname proposed when adding a headset by hand, to be replaced with the real one
const NEW_DEVICE_HOSTNAME: &str = "XXXX.client.local.";

pub struct DevicesPage {
    models: Models,
    _subscriptions: Vec<Subscription>,
}

impl DevicesPage {
    pub fn new(models: &Models, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        if models.session.read(cx).session.is_none() {
            request(cx, ServerRequest::GetSession);
        }

        Self {
            models: models.clone(),
            _subscriptions: vec![cx.observe(&models.session, |_, _, cx| cx.notify())],
        }
    }
}

impl Render for DevicesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.models.session.read(cx);
        let server_connected = model.server_connected;
        let adb_download_progress = model.adb_download_progress;
        let clients = model.session.as_ref().map(|session| {
            let mut clients = session
                .client_connections
                .iter()
                .map(|(hostname, config)| (hostname.clone(), config.clone()))
                .collect::<Vec<Client>>();
            clients.sort_by(|(a, _), (b, _)| a.cmp(b));
            let (trusted, untrusted) = clients
                .into_iter()
                .partition::<Vec<_>, _>(|(_, config)| config.trusted);

            (trusted, untrusted, session.wired_fallback_hostname.clone())
        });

        let mut body = page(
            "devices-page",
            "Devices",
            Some("Headsets this PC streams to, over USB or Wi-Fi.".into()),
            cx,
        );

        if !server_connected {
            body = body.child(streamer_stopped_banner(cx));
        }

        let Some((trusted, untrusted, wired_fallback_hostname)) = clients else {
            return body.child(card(cx).child(caption("Loading the device list…", cx)));
        };

        let wired = trusted
            .iter()
            .find(|(hostname, _)| hostname == WIRED_CLIENT_HOSTNAME);
        let wireless = wireless_fallback_client(&trusted, wired_fallback_hostname.as_deref());
        let wireless_trusted = trusted
            .iter()
            .filter(|(hostname, _)| {
                hostname != WIRED_CLIENT_HOSTNAME
                    && hostname != WIRELESS_CLIENT_HOSTNAME
                    && wired_fallback_hostname.as_deref() != Some(hostname.as_str())
            })
            .collect::<Vec<_>>();

        body.child(wired_section(wired, wireless, adb_download_progress, cx))
            .child(new_devices_section(&untrusted, cx))
            .child(trusted_devices_section(&wireless_trusted, cx))
    }
}

/// The Wi-Fi entry the wired headset falls back to: the one remembered from the last cable
/// connection, else the generic wireless entry.
fn wireless_fallback_client<'a>(
    clients: &'a [Client],
    remembered: Option<&str>,
) -> Option<&'a Client> {
    remembered
        .and_then(|hostname| clients.iter().find(|(name, _)| name == hostname))
        .or_else(|| {
            clients
                .iter()
                .find(|(hostname, _)| hostname == WIRELESS_CLIENT_HOSTNAME)
        })
}

fn streamer_stopped_banner(cx: &App) -> impl IntoElement {
    let theme = cx.theme();

    h_flex()
        .gap_4()
        .p_4()
        .items_center()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.warning.opacity(0.5))
        .bg(theme.warning.opacity(0.08))
        .child(
            div()
                .flex_none()
                .text_color(theme.warning)
                .child(Icon::new(IconName::TriangleAlert)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("The streamer is not running"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(if cfg!(windows) {
                            "Start Desktop to stream this PC's screen, Launch BALVR OpenXR for \
                             OpenXR games, or SteamVR for SteamVR games. Devices are discovered \
                             after one of them is running."
                        } else {
                            "BALVR requires running SteamVR. \
                             Devices will not be discovered or connected."
                        }),
                )
                .child(caption(
                    "Changes made here are still saved and apply the next time it starts.",
                    cx,
                )),
        )
        .child(
            h_flex()
                .flex_none()
                .gap_2()
                .when(cfg!(windows), |this| {
                    this.child(
                        Button::new("devices-start-desktop")
                            .label("Start Desktop")
                            .outline()
                            .small()
                            .on_click(|_, _, cx| {
                                cx.background_executor()
                                    .spawn(async {
                                        crate::desktop::launch(&crate::get_filesystem_layout())
                                    })
                                    .detach()
                            }),
                    )
                    .child(
                        Button::new("devices-launch-openxr")
                            .label("Launch BALVR OpenXR")
                            .outline()
                            .small()
                            .on_click(|_, _, _| {
                                #[cfg(windows)]
                                crate::openxr_runtime::launch_openxr(
                                    &crate::get_filesystem_layout(),
                                );
                            }),
                    )
                })
                .child(
                    Button::new("devices-launch-steamvr")
                        .label("Launch SteamVR")
                        .primary()
                        .small()
                        .on_click(|_, _, cx| {
                            cx.background_executor()
                                .spawn(async {
                                    crate::steamvr_launcher::LAUNCHER.lock().launch_steamvr()
                                })
                                .detach()
                        }),
                ),
        )
}

fn wired_section(
    wired: Option<&Client>,
    wireless: Option<&Client>,
    adb_download_progress: Option<f32>,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let wired_enabled = wired.is_some();

    let mut section = card(cx).child(
        h_flex()
            .gap_3()
            .items_center()
            .child(icon_tile(IconName::Usb, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(section_title("Wired connection"))
                    .child(caption("Stream to the headset through the USB cable.", cx)),
            )
            .child(
                Switch::new("wired-connection")
                    .checked(wired_enabled)
                    .accessibility_label("Wired connection")
                    .on_click(|wired, _, cx| {
                        let action = if *wired {
                            ClientConnectionsAction::AddIfMissing {
                                trusted: true,
                                manual_ips: Vec::new(),
                            }
                        } else {
                            ClientConnectionsAction::RemoveEntry
                        };
                        request(
                            cx,
                            ServerRequest::UpdateClientList {
                                hostname: WIRED_CLIENT_HOSTNAME.to_owned(),
                                action,
                            },
                        );
                    }),
            ),
    );

    if let Some(progress) = adb_download_progress.filter(|p| *p < 1.0) {
        section = section.child(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .justify_between()
                        .text_sm()
                        .child("Downloading ADB platform tools")
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(format!("{:.0}%", progress * 100.0)),
                        ),
                )
                .child(Progress::new("adb-download").value(progress * 100.0)),
        );
    } else if let Some((_, data)) = wired {
        section = section.child(
            device_row(cx)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .child(data.display_name.clone()),
                )
                .child(connection_status(&data.connection_state, cx)),
        );
    }

    if wired.is_some() || wireless.is_some() {
        let mut fallback = v_flex()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(Icon::new(IconName::Wifi).small())
                    .child("Wireless fallback"),
            )
            .child(caption(
                if wired_enabled {
                    "Unplug the cable to stream over Wi-Fi. Plug it back in to use USB again. \
                     Over Wi-Fi the stream uses the Wi-Fi framerate, bitrate, codec and foveation."
                } else {
                    "Saved from the last time the cable was connected."
                },
                cx,
            ));

        if let Some((hostname, data)) = wireless {
            let address = data
                .current_ip
                .or_else(|| data.manual_ips.iter().next().copied())
                .map_or_else(
                    || "Waiting for the headset Wi-Fi address".to_owned(),
                    |ip| ip.to_string(),
                );
            let forget_hostname = hostname.clone();
            let edit_hostname = hostname.clone();
            let edit_ips = sorted_ips(data);

            fallback = fallback.child(
                device_row(cx)
                    .child(div().flex_1().min_w_0().text_sm().child(address))
                    .child(connection_status(&data.connection_state, cx))
                    .child(
                        Button::new("wireless-fallback-edit")
                            .label("Edit")
                            .icon(IconName::Pencil)
                            .ghost()
                            .small()
                            .on_click(move |_, window, cx| {
                                open_client_editor(
                                    false,
                                    edit_hostname.clone(),
                                    edit_ips.clone(),
                                    window,
                                    cx,
                                )
                            }),
                    )
                    .child(
                        Button::new("wireless-fallback-forget")
                            .label("Forget")
                            .icon(IconName::Trash)
                            .ghost()
                            .small()
                            .tooltip("Not saved again until the cable is plugged back in.")
                            .on_click(move |_, _, cx| {
                                request(
                                    cx,
                                    ServerRequest::UpdateClientList {
                                        hostname: forget_hostname.clone(),
                                        action: ClientConnectionsAction::RemoveEntry,
                                    },
                                )
                            }),
                    ),
            );
        } else {
            fallback = fallback.child(
                device_row(cx).child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Waiting for the headset Wi-Fi address"),
                ),
            );
        }

        section = section.child(fallback);
    }

    section
}

fn new_devices_section(clients: &[Client], cx: &App) -> impl IntoElement {
    let section = card(cx).child(
        h_flex()
            .gap_3()
            .items_center()
            .child(icon_tile(IconName::RadioTower, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(section_title("New wireless devices"))
                    .child(caption(
                        "Headsets running BALVR on this network. Trust one to let it connect.",
                        cx,
                    )),
            ),
    );

    if clients.is_empty() {
        return section.child(empty_state(
            "No new headsets found. Open BALVR on the headset while it is on the same network \
             as this PC.",
            cx,
        ));
    }

    section.children(clients.iter().map(|(hostname, data)| {
        let trust_hostname = hostname.clone();
        device_row(cx)
            .child(icon_tile(IconName::Headset, cx))
            .child(device_details(hostname, data, cx))
            .child(
                Button::new(SharedString::from(format!("trust-{hostname}")))
                    .label("Trust")
                    .icon(IconName::ShieldCheck)
                    .primary()
                    .small()
                    .on_click(move |_, _, cx| {
                        request(
                            cx,
                            ServerRequest::UpdateClientList {
                                hostname: trust_hostname.clone(),
                                action: ClientConnectionsAction::Trust,
                            },
                        )
                    }),
            )
    }))
}

fn trusted_devices_section(clients: &[&Client], cx: &App) -> impl IntoElement {
    let section = card(cx).child(
        h_flex()
            .gap_3()
            .items_center()
            .child(icon_tile(IconName::Wifi, cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(section_title("Trusted wireless devices"))
                    .child(caption("Headsets allowed to connect over Wi-Fi.", cx)),
            )
            .child(
                Button::new("add-device-manually")
                    .label("Add device manually")
                    .icon(IconName::Plus)
                    .outline()
                    .small()
                    .on_click(|_, window, cx| {
                        open_client_editor(true, NEW_DEVICE_HOSTNAME.into(), vec![], window, cx)
                    }),
            ),
    );

    if clients.is_empty() {
        return section.child(empty_state(
            "No trusted headsets yet. Trust a new device above, or add one manually by its \
             hostname and IP address.",
            cx,
        ));
    }

    section.children(clients.iter().map(|(hostname, data)| {
        let edit_hostname = hostname.clone();
        let edit_ips = sorted_ips(data);
        let remove_hostname = hostname.clone();

        device_row(cx)
            .child(icon_tile(IconName::Headset, cx))
            .child(device_details(hostname, data, cx))
            .child(connection_status(&data.connection_state, cx))
            .child(
                Button::new(SharedString::from(format!("edit-{hostname}")))
                    .label("Edit")
                    .icon(IconName::Pencil)
                    .ghost()
                    .small()
                    .on_click(move |_, window, cx| {
                        open_client_editor(
                            false,
                            edit_hostname.clone(),
                            edit_ips.clone(),
                            window,
                            cx,
                        )
                    }),
            )
            .child(
                Button::new(SharedString::from(format!("remove-{hostname}")))
                    .label("Remove")
                    .icon(IconName::Trash)
                    .ghost()
                    .small()
                    .on_click(move |_, _, cx| {
                        request(
                            cx,
                            ServerRequest::UpdateClientList {
                                hostname: remove_hostname.clone(),
                                action: ClientConnectionsAction::RemoveEntry,
                            },
                        )
                    }),
            )
    }))
}

/// Display name, hostname, current IP and manually entered IPs of a headset.
fn device_details(hostname: &str, data: &ClientConnectionConfig, cx: &App) -> impl IntoElement {
    let current_ip = data
        .current_ip
        .map_or_else(|| "Unknown IP".to_owned(), |ip| ip.to_string());
    let manual_ips = sorted_ips(data);

    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(data.display_name.clone()),
        )
        .child(caption(format!("{hostname} · {current_ip}"), cx))
        .when(!manual_ips.is_empty(), |this| {
            this.child(caption(
                format!("Manual IPs: {}", manual_ips.join(", ")),
                cx,
            ))
        })
}

fn connection_status(state: &ConnectionState, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (color, label) = match state {
        ConnectionState::Disconnected => (theme.muted_foreground, "Disconnected"),
        ConnectionState::Connecting => (theme.warning, "Connecting"),
        ConnectionState::Connected => (theme.success, "Connected"),
        ConnectionState::Streaming => (theme.success, "Streaming"),
        ConnectionState::Disconnecting => (theme.warning, "Disconnecting"),
    };

    h_flex()
        .flex_none()
        .gap_2()
        .items_center()
        .text_sm()
        .child(status_dot(color))
        .child(label)
}

/// Inner surface for one device inside a section card.
fn device_row(cx: &App) -> Div {
    let theme = cx.theme();

    h_flex()
        .gap_3()
        .px_3()
        .py_2p5()
        .items_center()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
}

fn icon_tile(icon: IconName, cx: &App) -> impl IntoElement {
    let theme = cx.theme();

    div()
        .flex_none()
        .size(px(36.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme.radius)
        .bg(theme.secondary)
        .text_color(theme.muted_foreground)
        .child(Icon::new(icon))
}

fn empty_state(text: &'static str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();

    div()
        .px_3()
        .py_4()
        .rounded(theme.radius)
        .border_1()
        .border_dashed()
        .border_color(theme.border)
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(text)
}

fn sorted_ips(data: &ClientConnectionConfig) -> Vec<String> {
    let mut ips = data.manual_ips.iter().copied().collect::<Vec<IpAddr>>();
    ips.sort();
    ips.into_iter().map(|ip| ip.to_string()).collect()
}

/// Opens the dialog that adds a headset (`new_device`) or edits the manual IPs of a known one.
fn open_client_editor(
    new_device: bool,
    hostname: String,
    ips: Vec<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let editor = cx.new(|cx| ClientEditor::new(new_device, hostname, ips, window, cx));
    let title = if new_device {
        "Add device"
    } else {
        "Edit connection"
    };

    window.open_dialog(cx, move |dialog, _, _| {
        let editor_on_ok = editor.clone();
        dialog
            .title(title)
            .w(px(480.))
            .child(editor.clone())
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label("Cancel").outline()))
                    .child(
                        DialogAction::new()
                            .child(Button::new("save-device").label("Save").primary()),
                    ),
            )
            .on_ok(move |_, _, cx| editor_on_ok.read(cx).save(cx))
    });
}

struct ClientEditor {
    new_device: bool,
    hostname: Entity<InputState>,
    ips: Vec<(Entity<InputState>, Subscription)>,
    _hostname_subscription: Subscription,
}

impl ClientEditor {
    fn new(
        new_device: bool,
        hostname: String,
        ips: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hostname = cx.new(|cx| InputState::new(window, cx).default_value(hostname));
        let hostname_subscription = cx.observe(&hostname, |_, _, cx| cx.notify());
        let mut this = Self {
            new_device,
            hostname,
            ips: vec![],
            _hostname_subscription: hostname_subscription,
        };
        for ip in ips {
            this.push_ip(ip, window, cx);
        }

        this
    }

    fn push_ip(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("192.168.X.X")
                .default_value(value)
        });
        // Re-render to update the validation hint while typing
        let subscription = cx.observe(&input, |_, _, cx| cx.notify());
        self.ips.push((input, subscription));
    }

    /// Sends the edit. Addresses that don't parse are left out. Returns whether the dialog can
    /// close.
    fn save(&self, cx: &App) -> bool {
        let hostname = self.hostname.read(cx).value().to_string();
        if hostname.trim().is_empty() {
            return false;
        }

        let manual_ips = self
            .ips
            .iter()
            .filter_map(|(input, _)| input.read(cx).value().trim().parse().ok())
            .collect();

        let action = if self.new_device {
            ClientConnectionsAction::AddIfMissing {
                trusted: true,
                manual_ips,
            }
        } else {
            ClientConnectionsAction::SetManualIps(manual_ips)
        };
        request(cx, ServerRequest::UpdateClientList { hostname, action });

        true
    }
}

impl Render for ClientEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let warning = cx.theme().warning;
        let hostname_empty = self.hostname.read(cx).value().trim().is_empty();

        let ip_rows = self
            .ips
            .iter()
            .enumerate()
            .map(|(index, (input, _))| {
                let value = input.read(cx).value();
                let value = value.trim();
                let invalid = !value.is_empty() && value.parse::<IpAddr>().is_err();

                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(input)))
                            .child(
                                Button::new(("remove-ip", index))
                                    .icon(IconName::Minus)
                                    .ghost()
                                    .small()
                                    .tooltip("Remove this address")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        drop(this.ips.remove(index));
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when(invalid, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(warning)
                                .child("Not a valid IP address, it will not be saved."),
                        )
                    })
            })
            .collect::<Vec<_>>();

        v_flex()
            .gap_5()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Hostname"),
                    )
                    .child(Input::new(&self.hostname).disabled(!self.new_device))
                    .child(if self.new_device {
                        caption(
                            "As shown by BALVR on the headset, for example 1234.client.local.",
                            cx,
                        )
                    } else {
                        caption(
                            "The hostname identifies the headset and can't be changed.",
                            cx,
                        )
                    })
                    .when(self.new_device && hostname_empty, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(warning)
                                .child("Enter the hostname of the headset."),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("IP addresses"),
                    )
                    .child(caption(
                        "Addresses the streamer connects to directly, for networks where the \
                         headset is not discovered automatically.",
                        cx,
                    ))
                    .children(ip_rows)
                    .child(
                        h_flex().child(
                            Button::new("add-ip")
                                .label("Add address")
                                .icon(IconName::Plus)
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.push_ip(String::new(), window, cx);
                                    cx.notify();
                                })),
                        ),
                    ),
            )
    }
}
