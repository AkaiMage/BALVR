//! Headsets the streamer knows about: the USB connection with its Wi-Fi fallback, newly
//! announced headsets waiting to be trusted, and the trusted wireless headsets.

use super::{
    models::{AudioDriverStatus, Models, request},
    widgets::{
        audio_driver_card, caption, card, page, section_title, status_dot, wired_preparation_text,
    },
};
use crate::data_sources::{ServerRequest, WiredPreparationStatus};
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
    advanced_connections: bool,
    _subscriptions: Vec<Subscription>,
}

impl DevicesPage {
    pub fn new(models: &Models, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        if models.session.read(cx).session().is_none() {
            request(cx, ServerRequest::GetSession);
        }

        Self {
            models: models.clone(),
            advanced_connections: false,
            _subscriptions: vec![cx.observe(&models.session, |_, _, cx| cx.notify())],
        }
    }
}

impl Render for DevicesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.models.session.read(cx);
        let server_connected = model.is_connected();
        let adb_download_progress = model.adb_download_progress();
        let preparation = model.wired_preparation.clone();
        let show_audio_driver =
            cfg!(windows) && !matches!(model.audio_driver, AudioDriverStatus::Installed);
        let clients = model.session().map(|session| {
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
            "Headset setup",
            Some("Plug in your headset. BALVR takes care of the app.".into()),
            cx,
        );

        body = body.child(
            card(cx)
                .child(section_title("One cable. No manual installation."))
                .child(caption("1. Turn on your headset and plug it into this PC with a USB data cable.", cx))
                .child(caption(
                    "2. Allow USB debugging in the headset if asked. BALVR checks the app \
                     and prepares your Pico 4 Enterprise automatically.",
                    cx,
                ))
                .child(caption(
                    "3. When the Headset card says Ready, choose Start desktop or Start VR on Overview.",
                    cx,
                )),
        );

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

        let advanced = self.advanced_connections;
        body.child(wired_section(
            wired,
            wireless,
            adb_download_progress,
            advanced,
            server_connected,
            &preparation,
            cx,
        ))
        .when(show_audio_driver, |this| {
            this.child(audio_driver_card(
                "devices-audio-driver",
                self.models.session.clone(),
                cx,
            ))
        })
        .child(
            Button::new("advanced-connection-options")
                .label(if advanced {
                    "Hide advanced connection options"
                } else {
                    "Advanced connection options"
                })
                .outline()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.advanced_connections = !this.advanced_connections;
                    cx.notify();
                })),
        )
        .when(advanced, |this| {
            this.child(caption(
                "Wi-Fi is optional. Connect the headset and PC to the same network, start a \
                 streamer, and approve only a headset you recognize. Manual addresses are only \
                 needed if automatic discovery does not work.",
                cx,
            ))
            .child(new_devices_section(&untrusted, advanced, cx))
            .child(trusted_devices_section(
                &wireless_trusted,
                advanced,
                server_connected,
                cx,
            ))
        })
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

fn wired_section(
    wired: Option<&Client>,
    wireless: Option<&Client>,
    adb_download_progress: Option<f32>,
    advanced: bool,
    server_connected: bool,
    preparation: &WiredPreparationStatus,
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
                    .child(section_title("USB connection"))
                    .child(caption("Use a data-capable USB cable. Allow USB debugging in the headset when asked.", cx)),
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

    if !server_connected {
        let (state, detail) = wired_preparation_text(preparation);
        section = section.child(
            v_flex()
                .gap_1()
                .child(section_title(state.to_owned()))
                .child(caption(detail.to_owned(), cx)),
        );
    }

    if let Some(progress) = adb_download_progress.filter(|p| *p < 1.0) {
        section = section.child(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .justify_between()
                        .text_sm()
                        .child("Downloading USB connection tools")
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(format!("{:.0}%", progress * 100.0)),
                        ),
                )
                .child(Progress::new("adb-download").value(progress * 100.0)),
        );
    } else if let Some((_, data)) = wired.filter(|_| server_connected) {
        section = section.child(
            device_row(cx)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .child(data.display_name.clone()),
                )
                .child(connection_status(
                    &data.connection_state,
                    server_connected,
                    cx,
                )),
        );
    }

    if advanced && (wired.is_some() || wireless.is_some()) {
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
                    .child("Switching to Wi-Fi"),
            )
            .child(caption(
                if wired_enabled {
                    "Unplug the cable to use Wi-Fi on the same home network. \
                     Plug it back in to use USB again."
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
                    || "Wi-Fi address not available yet".to_owned(),
                    |ip| ip.to_string(),
                );
            let forget_hostname = hostname.clone();
            let edit_hostname = hostname.clone();
            let edit_ips = sorted_ips(data);

            fallback = fallback.child(
                device_row(cx)
                    .child(div().flex_1().min_w_0().text_sm().child(if advanced {
                        address
                    } else {
                        "Headset Wi-Fi connection".to_owned()
                    }))
                    .child(connection_status(
                        &data.connection_state,
                        server_connected,
                        cx,
                    ))
                    .when(advanced, |this| {
                        this.child(
                            Button::new("wireless-fallback-edit")
                                .label("Edit")
                                .icon(IconName::Pencil)
                                .ghost()
                                .small()
                                .on_click(move |_, window, cx| {
                                    open_client_editor(
                                        ClientEditorTarget::EditExisting {
                                            hostname: edit_hostname.clone(),
                                            ips: edit_ips.clone(),
                                        },
                                        window,
                                        cx,
                                    )
                                }),
                        )
                    })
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
            fallback =
                fallback.child(device_row(cx).child(
                    div().text_sm().text_color(theme.muted_foreground).child(
                        "Connect the headset by USB first to remember its Wi-Fi connection.",
                    ),
                ));
        }

        section = section.child(fallback);
    }

    section
}

fn new_devices_section(clients: &[Client], advanced: bool, cx: &App) -> impl IntoElement {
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
                    .child(section_title("Waiting for your approval"))
                    .child(caption(
                        "Approve your headset to allow it to connect to this PC.",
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
            .child(device_details(hostname, data, advanced, cx))
            .child(
                Button::new(SharedString::from(format!("trust-{hostname}")))
                    .label("Approve headset")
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

fn trusted_devices_section(
    clients: &[&Client],
    advanced: bool,
    server_connected: bool,
    cx: &App,
) -> impl IntoElement {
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
                    .child(section_title("Your saved headsets"))
                    .child(caption("Headsets allowed to connect over Wi-Fi.", cx)),
            )
            .when(advanced, |this| {
                this.child(
                    Button::new("add-device-manually")
                        .label("Add device manually")
                        .icon(IconName::Plus)
                        .outline()
                        .small()
                        .on_click(|_, window, cx| {
                            open_client_editor(ClientEditorTarget::AddNew, window, cx)
                        }),
                )
            }),
    );

    if clients.is_empty() {
        return section.child(empty_state(
            "No saved headsets yet. Open BALVR on your headset, then approve it above.",
            cx,
        ));
    }

    section.children(clients.iter().map(|(hostname, data)| {
        let edit_hostname = hostname.clone();
        let edit_ips = sorted_ips(data);
        let remove_hostname = hostname.clone();

        device_row(cx)
            .child(icon_tile(IconName::Headset, cx))
            .child(device_details(hostname, data, advanced, cx))
            .child(connection_status(
                &data.connection_state,
                server_connected,
                cx,
            ))
            .when(advanced, |this| {
                this.child(
                    Button::new(SharedString::from(format!("edit-{hostname}")))
                        .label("Edit")
                        .icon(IconName::Pencil)
                        .ghost()
                        .small()
                        .on_click(move |_, window, cx| {
                            open_client_editor(
                                ClientEditorTarget::EditExisting {
                                    hostname: edit_hostname.clone(),
                                    ips: edit_ips.clone(),
                                },
                                window,
                                cx,
                            )
                        }),
                )
            })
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

/// Show identifying network details only when advanced options are open.
fn device_details(
    hostname: &str,
    data: &ClientConnectionConfig,
    advanced: bool,
    cx: &App,
) -> impl IntoElement {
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
        .when(advanced, |this| {
            let current_ip = data
                .current_ip
                .map_or_else(|| "Unknown IP".to_owned(), |ip| ip.to_string());
            let manual_ips = sorted_ips(data);
            this.child(caption(format!("{hostname} · {current_ip}"), cx))
                .when(!manual_ips.is_empty(), |this| {
                    this.child(caption(
                        format!("Manual IPs: {}", manual_ips.join(", ")),
                        cx,
                    ))
                })
        })
}

fn connection_status(
    state: &ConnectionState,
    server_connected: bool,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let (color, label) = if !server_connected {
        (theme.muted_foreground, "Not connected")
    } else {
        match state {
            ConnectionState::Disconnected => (theme.muted_foreground, "Disconnected"),
            ConnectionState::Connecting => (theme.warning, "Connecting"),
            ConnectionState::Connected => (theme.success, "Connected"),
            ConnectionState::Streaming => (theme.success, "Streaming"),
            ConnectionState::Disconnecting => (theme.warning, "Disconnecting"),
        }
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

enum ClientEditorTarget {
    AddNew,
    EditExisting { hostname: String, ips: Vec<String> },
}

/// Opens the dialog that adds a headset or edits the manual IPs of a known one.
fn open_client_editor(target: ClientEditorTarget, window: &mut Window, cx: &mut App) {
    let title = match &target {
        ClientEditorTarget::AddNew => "Add device",
        ClientEditorTarget::EditExisting { .. } => "Edit connection",
    };
    let editor = cx.new(|cx| ClientEditor::new(target, window, cx));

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

enum ClientEditorMode {
    AddNew {
        hostname: Entity<InputState>,
        _subscription: Subscription,
    },
    EditExisting {
        hostname: String,
    },
}

struct ClientEditor {
    mode: ClientEditorMode,
    ips: Vec<(Entity<InputState>, Subscription)>,
}

impl ClientEditor {
    fn new(target: ClientEditorTarget, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (mode, ips) = match target {
            ClientEditorTarget::AddNew => {
                let input = cx.new(|cx| {
                    InputState::new(window, cx).default_value(NEW_DEVICE_HOSTNAME.to_owned())
                });
                let subscription = cx.observe(&input, |_, _, cx| cx.notify());
                (
                    ClientEditorMode::AddNew {
                        hostname: input,
                        _subscription: subscription,
                    },
                    vec![],
                )
            }
            ClientEditorTarget::EditExisting { hostname, ips } => {
                (ClientEditorMode::EditExisting { hostname }, ips)
            }
        };
        let mut this = Self { mode, ips: vec![] };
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
        let manual_ips = self
            .ips
            .iter()
            .filter_map(|(input, _)| input.read(cx).value().trim().parse().ok())
            .collect();

        let (hostname, action) = match &self.mode {
            ClientEditorMode::AddNew { hostname, .. } => {
                let hostname = hostname.read(cx).value().to_string();
                if hostname.trim().is_empty() {
                    return false;
                }
                (
                    hostname,
                    ClientConnectionsAction::AddIfMissing {
                        trusted: true,
                        manual_ips,
                    },
                )
            }
            ClientEditorMode::EditExisting { hostname } => (
                hostname.clone(),
                ClientConnectionsAction::SetManualIps(manual_ips),
            ),
        };
        request(cx, ServerRequest::UpdateClientList { hostname, action });

        true
    }
}

impl Render for ClientEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let warning = cx.theme().warning;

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

        let hostname_section = match &self.mode {
            ClientEditorMode::AddNew { hostname, .. } => {
                let hostname_empty = hostname.read(cx).value().trim().is_empty();
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Hostname"),
                    )
                    .child(Input::new(hostname))
                    .child(caption(
                        "As shown by BALVR on the headset, for example 1234.client.local.",
                        cx,
                    ))
                    .when(hostname_empty, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(warning)
                                .child("Enter the hostname of the headset."),
                        )
                    })
            }
            ClientEditorMode::EditExisting { hostname } => v_flex()
                .gap_1p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Hostname"),
                )
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().muted.opacity(0.4))
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(hostname.clone()),
                )
                .child(caption(
                    "The hostname identifies the headset and can't be changed.",
                    cx,
                )),
        };

        v_flex().gap_5().child(hostname_section).child(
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
