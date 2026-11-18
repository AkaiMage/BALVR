use crate::{InstallationInfo, Progress, ReleaseChannelsInfo, UiMessage, WorkerMessage, actions};
use gpui_kit::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, Styled, Window,
    component::{
        ActiveTheme, Disableable, Selectable, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        progress::Progress as InstallBar,
        scroll::ScrollableElement,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use std::{
    mem,
    sync::mpsc::{Receiver, Sender},
    time::Duration,
};

enum State {
    Default,
    Installing(Progress),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReleaseChannelType {
    Stable,
    Nightly,
}

#[derive(Clone, PartialEq, Eq)]
enum Popup {
    None,
    Add {
        channel: ReleaseChannelType,
        version: String,
        session_version: Option<String>,
    },
    Edit(String),
    Delete(String),
}

pub struct Launcher {
    worker_message_receiver: Receiver<WorkerMessage>,
    ui_message_sender: Sender<UiMessage>,
    state: State,
    release_channels_info: Option<ReleaseChannelsInfo>,
    installations: Vec<InstallationInfo>,
    popup: Popup,
}

impl Launcher {
    pub fn new(
        worker_message_receiver: Receiver<WorkerMessage>,
        ui_message_sender: Sender<UiMessage>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                if this.update(cx, |this, cx| this.poll(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            worker_message_receiver,
            ui_message_sender,
            state: State::Default,
            release_channels_info: None,
            installations: actions::get_installations(),
            popup: Popup::None,
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        while let Ok(msg) = self.worker_message_receiver.try_recv() {
            changed = true;
            match msg {
                WorkerMessage::ReleaseChannelsInfo(data) => self.release_channels_info = Some(data),
                WorkerMessage::ProgressUpdate(progress) => {
                    self.state = State::Installing(progress);
                }
                WorkerMessage::Done => {
                    self.installations = actions::get_installations();
                    self.state = State::Default;
                }
                WorkerMessage::Error(e) => self.state = State::Error(e),
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn versions_for(&self, channel: ReleaseChannelType) -> Vec<String> {
        let Some(info) = &self.release_channels_info else {
            return Vec::new();
        };
        let releases = match channel {
            ReleaseChannelType::Stable => &info.stable,
            ReleaseChannelType::Nightly => &info.nightly,
        };
        releases
            .iter()
            .map(|release| release.version.clone())
            .collect()
    }

    fn quit(&self, cx: &mut Context<Self>) {
        self.ui_message_sender.send(UiMessage::Quit).ok();
        cx.quit();
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        // Unblocks the worker if the window closed without an explicit quit
        self.ui_message_sender.send(UiMessage::Quit).ok();
    }
}

impl Render for Launcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let popup = self.popup.clone();
        let installing = match &self.state {
            State::Installing(progress) => Some((progress.message.clone(), progress.progress)),
            _ => None,
        };
        let error = match &self.state {
            State::Error(message) => Some(message.clone()),
            _ => None,
        };
        let latest = self.release_channels_info.as_ref().and_then(|info| {
            info.stable
                .first()
                .map(|release| format!("Latest stable release: {}", release.version))
        });
        let rows: Vec<(String, bool)> = self
            .installations
            .iter()
            .map(|installation| {
                let known = self.release_channels_info.as_ref().is_some_and(|info| {
                    actions::get_release(info, &installation.version).is_some()
                });
                (
                    installation.version.clone(),
                    installation.is_apk_downloaded || known,
                )
            })
            .collect();
        let can_add = self
            .release_channels_info
            .as_ref()
            .is_some_and(|info| !info.stable.is_empty());

        div()
            .size_full()
            .relative()
            .bg(cx.theme().background)
            .child(match (installing, error) {
                (Some((message, progress)), _) => {
                    installing_view(message, progress).into_any_element()
                }
                (_, Some(message)) => error_view(message, cx).into_any_element(),
                _ => list_view(latest, rows, can_add, cx).into_any_element(),
            })
            .when(
                !matches!(popup, Popup::None) && matches!(self.state, State::Default),
                |this| this.child(self.popup_view(popup, cx)),
            )
    }
}

fn installing_view(message: String, progress: f32) -> impl IntoElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .px_8()
        .child(div().text_sm().child(message))
        .child(
            InstallBar::new("install")
                .value(progress * 100.0)
                .w(px(320.)),
        )
}

fn error_view(message: String, cx: &mut Context<Launcher>) -> impl IntoElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .px_8()
        .child(
            div()
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(cx.theme().danger)
                .child("Error!"),
        )
        .child(div().text_sm().text_center().child(message))
        .child(
            Button::new("close-error")
                .label("Close")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state = State::Default;
                    cx.notify();
                })),
        )
}

fn list_view(
    latest: Option<String>,
    rows: Vec<(String, bool)>,
    can_add: bool,
    cx: &mut Context<Launcher>,
) -> impl IntoElement {
    let empty = rows.is_empty();

    v_flex()
        .size_full()
        .px_6()
        .py_5()
        .gap_4()
        .overflow_y_scrollbar()
        .id("launcher")
        .child(
            v_flex()
                .gap_1()
                .flex_none()
                .child(
                    div()
                        .text_2xl()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child("BALVR Launcher"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(latest.unwrap_or_else(|| "Fetching latest release...".into())),
                ),
        )
        .children(
            rows.into_iter()
                .map(|(version, apk_enabled)| installation_row(version, apk_enabled, cx)),
        )
        .when(empty, |this| {
            this.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("No versions installed"),
            )
        })
        .child(
            Button::new("add-version")
                .label("Add version")
                .primary()
                .disabled(!can_add)
                .on_click(cx.listener(|this, _, _, cx| {
                    let Some(version) = this
                        .release_channels_info
                        .as_ref()
                        .and_then(|info| info.stable.first())
                        .map(|release| release.version.clone())
                    else {
                        return;
                    };
                    this.popup = Popup::Add {
                        channel: ReleaseChannelType::Stable,
                        version,
                        session_version: None,
                    };
                    cx.notify();
                })),
        )
}

fn installation_row(
    version: String,
    apk_enabled: bool,
    cx: &mut Context<Launcher>,
) -> gpui_kit::AnyElement {
    let launch_version = version.clone();
    let apk_version = version.clone();
    let directory_version = version.clone();
    let edit_version = version.clone();

    h_flex()
        .w_full()
        .flex_none()
        .items_center()
        .justify_between()
        .gap_3()
        .p_3()
        .rounded(cx.theme().radius_lg)
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box)
        .child(
            div()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child(version),
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new(format!("launch-{launch_version}"))
                        .label("Launch")
                        .small()
                        .primary()
                        .on_click(cx.listener(
                            move |this, _, _, cx| match actions::launch_dashboard(&launch_version) {
                                Ok(()) => this.quit(cx),
                                Err(e) => {
                                    this.state = State::Error(e.to_string());
                                    cx.notify();
                                }
                            },
                        )),
                )
                .child(
                    Button::new(format!("apk-{apk_version}"))
                        .label("Install APK")
                        .small()
                        .outline()
                        .disabled(!apk_enabled)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let release_info = this
                                .release_channels_info
                                .as_ref()
                                .and_then(|info| actions::get_release(info, &apk_version))
                                .or_else(|| {
                                    this.installations
                                        .iter()
                                        .any(|inst| {
                                            inst.version == apk_version && inst.is_apk_downloaded
                                        })
                                        .then(|| crate::ReleaseInfo {
                                            version: apk_version.clone(),
                                            assets: std::collections::BTreeMap::new(),
                                        })
                                });
                            if let Some(release_info) = release_info {
                                this.ui_message_sender
                                    .send(UiMessage::InstallClient(release_info))
                                    .ok();
                            } else {
                                this.state = State::Error("Failed to get release info".into());
                                cx.notify();
                            }
                        })),
                )
                .child(
                    Button::new(format!("dir-{directory_version}"))
                        .label("Open directory")
                        .small()
                        .outline()
                        .on_click(cx.listener(move |_, _, _, _| {
                            open_directory(actions::installations_dir().join(&directory_version));
                        })),
                )
                .child(
                    Button::new(format!("edit-{edit_version}"))
                        .label("Edit")
                        .small()
                        .outline()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.popup = Popup::Edit(edit_version.clone());
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}

fn open_directory(path: impl AsRef<std::path::Path>) {
    let path = path.as_ref().to_owned();
    std::thread::spawn(move || {
        let mut command = if cfg!(windows) {
            let mut command = std::process::Command::new("explorer");
            command.arg(&path);
            command
        } else if cfg!(target_os = "macos") {
            let mut command = std::process::Command::new("open");
            command.arg(&path);
            command
        } else {
            let mut command = std::process::Command::new("xdg-open");
            command.arg(&path);
            command
        };
        let _ = command.spawn();
    });
}

impl Launcher {
    fn popup_view(&mut self, popup: Popup, cx: &mut Context<Self>) -> impl IntoElement {
        let card = v_flex()
            .w(px(420.))
            .max_h(px(520.))
            .p_5()
            .gap_4()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(match popup {
                Popup::Add {
                    channel,
                    version,
                    session_version,
                } => self.add_dialog(channel, version, session_version, cx),
                Popup::Edit(version) => edit_dialog(version, cx),
                Popup::Delete(version) => delete_dialog(version, cx),
                Popup::None => div().into_any_element(),
            });

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(cx.theme().overlay)
            .occlude()
            .child(card)
    }

    fn add_dialog(
        &mut self,
        channel: ReleaseChannelType,
        version: String,
        session_version: Option<String>,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let versions = self.versions_for(channel);
        let sessions: Vec<String> = self
            .installations
            .iter()
            .filter(|installation| installation.has_session_json)
            .map(|installation| installation.version.clone())
            .collect();
        let version_missing = !versions.iter().any(|candidate| candidate == &version);

        v_flex()
            .gap_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Add version"),
            )
            .child(channel_row(channel, cx))
            .child(labeled(
                "Version",
                version_picker(versions, version.clone(), cx),
                cx,
            ))
            .when(cfg!(windows), |this| {
                this.child(labeled(
                    "Copy session from",
                    session_picker(sessions, session_version.clone(), cx),
                    cx,
                ))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("add-cancel")
                            .label("Cancel")
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.popup = Popup::None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("add-install")
                            .label("Install")
                            .primary()
                            .disabled(version_missing)
                            .on_click(cx.listener(|this, _, _, cx| this.install_selected(cx))),
                    ),
            )
            .into_any_element()
    }

    fn install_selected(&mut self, cx: &mut Context<Self>) {
        let Popup::Add {
            channel,
            version,
            session_version,
        } = mem::replace(&mut self.popup, Popup::None)
        else {
            return;
        };
        let Some(info) = &self.release_channels_info else {
            self.popup = Popup::Add {
                channel,
                version,
                session_version,
            };
            return;
        };
        let releases = match channel {
            ReleaseChannelType::Stable => &info.stable,
            ReleaseChannelType::Nightly => &info.nightly,
        };
        let Some(release_info) = releases
            .iter()
            .find(|release| release.version == version)
            .cloned()
        else {
            self.state = State::Error("Failed to get release info".into());
            cx.notify();
            return;
        };
        self.ui_message_sender
            .send(UiMessage::InstallServer {
                release_info,
                session_version,
            })
            .ok();
        cx.notify();
    }
}

fn channel_row(channel: ReleaseChannelType, cx: &mut Context<Launcher>) -> impl IntoElement {
    labeled(
        "Channel",
        h_flex()
            .gap_2()
            .child(channel_button(
                "Stable",
                ReleaseChannelType::Stable,
                channel,
                cx,
            ))
            .child(channel_button(
                "Nightly",
                ReleaseChannelType::Nightly,
                channel,
                cx,
            ))
            .into_any_element(),
        cx,
    )
}

fn channel_button(
    label: &'static str,
    value: ReleaseChannelType,
    selected: ReleaseChannelType,
    cx: &mut Context<Launcher>,
) -> impl IntoElement {
    let mut button = Button::new(format!("channel-{label}"))
        .label(label)
        .small()
        .selected(selected == value);
    button = if selected == value {
        button.primary()
    } else {
        button.outline()
    };
    button.on_click(cx.listener(move |this, _, _, cx| {
        let Popup::Add { channel, .. } = &this.popup else {
            return;
        };
        if *channel == value {
            return;
        }
        let next = this.versions_for(value).into_iter().next();
        let Popup::Add {
            channel, version, ..
        } = &mut this.popup
        else {
            return;
        };
        *channel = value;
        if let Some(first) = next {
            *version = first;
        }
        cx.notify();
    }))
}

fn version_picker(
    versions: Vec<String>,
    selected: String,
    cx: &mut Context<Launcher>,
) -> gpui_kit::AnyElement {
    if versions.is_empty() {
        return div()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("No releases on this channel")
            .into_any_element();
    }

    v_flex()
        .max_h(px(160.))
        .gap_1()
        .overflow_y_scrollbar()
        .id("version-list")
        .children(versions.into_iter().map(|version| {
            let chosen = version.clone();
            let current = version == selected;
            let mut button = Button::new(format!("version-{version}"))
                .label(version)
                .small()
                .w_full()
                .selected(current);
            button = if current {
                button.primary()
            } else {
                button.ghost()
            };
            button.on_click(cx.listener(move |this, _, _, cx| {
                if let Popup::Add { version, .. } = &mut this.popup {
                    *version = chosen.clone();
                    cx.notify();
                }
            }))
        }))
        .into_any_element()
}

fn session_picker(
    sessions: Vec<String>,
    selected: Option<String>,
    cx: &mut Context<Launcher>,
) -> gpui_kit::AnyElement {
    let mut options = vec![None];
    options.extend(sessions.into_iter().map(Some));

    v_flex()
        .max_h(px(120.))
        .gap_1()
        .overflow_y_scrollbar()
        .id("session-list")
        .children(options.into_iter().map(|option| {
            let label = option.clone().unwrap_or_else(|| "None".into());
            let current = option == selected;
            let mut button = Button::new(format!("session-{label}"))
                .label(label)
                .small()
                .w_full()
                .selected(current);
            button = if current {
                button.primary()
            } else {
                button.ghost()
            };
            button.on_click(cx.listener(move |this, _, _, cx| {
                if let Popup::Add {
                    session_version, ..
                } = &mut this.popup
                {
                    *session_version = option.clone();
                    cx.notify();
                }
            }))
        }))
        .into_any_element()
}

fn labeled(
    label: &'static str,
    control: gpui_kit::AnyElement,
    cx: &mut Context<Launcher>,
) -> gpui_kit::AnyElement {
    v_flex()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(control)
        .into_any_element()
}

fn edit_dialog(version: String, cx: &mut Context<Launcher>) -> gpui_kit::AnyElement {
    let delete_version = version.clone();
    v_flex()
        .gap_4()
        .child(
            div()
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child("Edit version"),
        )
        .child(
            Button::new("delete-version")
                .label("Delete version")
                .danger()
                .w_full()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.popup = Popup::Delete(delete_version.clone());
                    cx.notify();
                })),
        )
        .child(
            h_flex().justify_end().child(
                Button::new("edit-close")
                    .label("Close")
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.popup = Popup::None;
                        cx.notify();
                    })),
            ),
        )
        .into_any_element()
}

fn delete_dialog(version: String, cx: &mut Context<Launcher>) -> gpui_kit::AnyElement {
    let confirm_version = version.clone();
    v_flex()
        .gap_4()
        .child(
            div()
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child("Are you sure?"),
        )
        .child(
            div()
                .text_sm()
                .child(format!("This will permanently delete version {version}")),
        )
        .child(
            h_flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("delete-cancel")
                        .label("Cancel")
                        .outline()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.popup = Popup::None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("delete-confirm")
                        .label("Delete version")
                        .danger()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(e) = actions::delete_installation(&confirm_version) {
                                this.state = State::Error(format!("Failed to delete version: {e}"));
                            } else {
                                this.installations = actions::get_installations();
                            }
                            this.popup = Popup::None;
                            cx.notify();
                        })),
                ),
        )
        .into_any_element()
}
