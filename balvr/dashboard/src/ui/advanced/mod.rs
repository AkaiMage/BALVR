//! Everything the simple pages leave out: the full settings tree, logs, installation
//! maintenance and streamer debugging tools.

mod debug;
mod installation;
mod logs;
mod settings_tree;

use super::{
    models::Models,
    widgets::{self, caption},
};
use balvr_session::StreamLink;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement, Render,
    Styled, Subscription, Window,
    component::{
        ActiveTheme, Disableable, Sizable,
        button::Button,
        h_flex,
        scroll::ScrollableElement,
        tab::{Tab, TabBar},
        v_flex,
    },
    div,
    prelude::FluentBuilder,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTarget {
    Vr,
    Desktop,
}

impl SettingsTarget {
    const ALL: [Self; 2] = [Self::Vr, Self::Desktop];

    fn from_streamer(desktop_streamer: bool) -> Self {
        if desktop_streamer {
            Self::Desktop
        } else {
            Self::Vr
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Vr => "VR",
            Self::Desktop => "Desktop",
        }
    }
}

/// Order of the USB / Wi-Fi selectors
const LINKS: [StreamLink; 2] = [StreamLink::Usb, StreamLink::Wifi];

fn link_label(link: StreamLink) -> &'static str {
    match link {
        StreamLink::Usb => "USB",
        StreamLink::Wifi => "Wi-Fi",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdvancedTab {
    Settings,
    Logs,
    Installation,
    Debug,
    Tools,
}

impl AdvancedTab {
    const ALL: [AdvancedTab; 5] = [
        AdvancedTab::Settings,
        AdvancedTab::Logs,
        AdvancedTab::Installation,
        AdvancedTab::Debug,
        AdvancedTab::Tools,
    ];

    fn label(self) -> &'static str {
        match self {
            AdvancedTab::Settings => "Settings",
            AdvancedTab::Logs => "Logs",
            AdvancedTab::Installation => "Installation",
            AdvancedTab::Debug => "Debug",
            AdvancedTab::Tools => "Launch & recovery",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTargetMode {
    /// Follows whichever streamer is currently running.
    FollowStreamer,
    /// The user explicitly picked VR or Desktop.
    Pinned(SettingsTarget),
}

impl SettingsTargetMode {
    fn resolve(self, desktop_streamer: bool) -> SettingsTarget {
        match self {
            Self::FollowStreamer => SettingsTarget::from_streamer(desktop_streamer),
            Self::Pinned(target) => target,
        }
    }
}

pub struct AdvancedPage {
    models: Models,
    tab: AdvancedTab,
    settings_target_mode: SettingsTargetMode,
    // Tabs are created when first shown and kept alive, so they keep their state
    vr_settings: Option<Entity<settings_tree::SettingsTree>>,
    desktop_settings: Option<Entity<settings_tree::SettingsTree>>,
    logs: Option<Entity<logs::LogsTab>>,
    installation: Option<Entity<installation::InstallationTab>>,
    debug: Option<Entity<debug::DebugTab>>,
    _subscriptions: Vec<Subscription>,
}

impl AdvancedPage {
    pub fn new(models: &Models, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe(&models.link, |_, _, cx| cx.notify()),
            cx.observe(&models.session, |_, _, cx| cx.notify()),
        ];
        Self {
            models: models.clone(),
            tab: AdvancedTab::Settings,
            settings_target_mode: SettingsTargetMode::FollowStreamer,
            vr_settings: None,
            desktop_settings: None,
            logs: None,
            installation: None,
            debug: None,
            _subscriptions: subscriptions,
        }
    }

    /// Called by `Shell` when navigating away from the Advanced page so background polling and
    /// off-screen log mirroring pause immediately.
    pub fn on_hide(&mut self, cx: &mut Context<Self>) {
        if let Some(installation) = &self.installation {
            installation.update(cx, |installation, _| installation.stop_polling());
        }
        if let Some(logs) = &self.logs {
            logs.update(cx, |logs, _| logs.set_visible(false));
        }
    }

    fn select(&mut self, tab: AdvancedTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        if self.tab == AdvancedTab::Installation
            && let Some(installation) = &self.installation
        {
            installation.update(cx, |installation, _| installation.stop_polling());
        }
        if self.tab == AdvancedTab::Logs
            && let Some(logs) = &self.logs
        {
            logs.update(cx, |logs, _| logs.set_visible(false));
        }
        self.tab = tab;
        cx.notify();
    }

    fn settings_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let desktop = self.models.session.read(cx).is_desktop_streamer();
        let settings_target = self.settings_target_mode.resolve(desktop);
        let models = &self.models;
        let selected = SettingsTarget::ALL
            .iter()
            .position(|target| *target == settings_target)
            .unwrap_or(0);
        let link = self.models.link.read(cx).link();
        let selected_link = LINKS.iter().position(|l| *l == link).unwrap_or(0);
        let tree = match settings_target {
            SettingsTarget::Vr => self
                .vr_settings
                .get_or_insert_with(|| {
                    cx.new(|cx| {
                        settings_tree::SettingsTree::new(
                            models,
                            settings_tree::SettingsRoot::Vr,
                            window,
                            cx,
                        )
                    })
                })
                .clone(),
            SettingsTarget::Desktop => self
                .desktop_settings
                .get_or_insert_with(|| {
                    cx.new(|cx| {
                        settings_tree::SettingsTree::new(
                            models,
                            settings_tree::SettingsRoot::Desktop,
                            window,
                            cx,
                        )
                    })
                })
                .clone(),
        };

        v_flex()
            .size_full()
            .gap_3()
            .child(
                v_flex()
                    .flex_none()
                    .px_8()
                    .pt_4()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_3()
                            .flex_wrap()
                            .child(
                                TabBar::new("advanced-settings-target")
                                    .segmented()
                                    .small()
                                    .selected_index(selected)
                                    .children(
                                        SettingsTarget::ALL
                                            .map(|target| Tab::new().label(target.label())),
                                    )
                                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                                        this.settings_target_mode =
                                            SettingsTargetMode::Pinned(SettingsTarget::ALL[*index]);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                TabBar::new("advanced-settings-link")
                                    .segmented()
                                    .small()
                                    .selected_index(selected_link)
                                    .children(LINKS.map(|link| Tab::new().label(link_label(link))))
                                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                                        this.models
                                            .link
                                            .update(cx, |link, cx| link.select(LINKS[*index], cx));
                                    })),
                            ),
                    )
                    .child(caption(
                        "Settings marked USB or Wi-Fi apply only to that link. The rest are \
                         shared.",
                        cx,
                    )),
            )
            .child(div().flex_1().min_h_0().child(tree))
            .into_any_element()
    }

    fn tools_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let session = self.models.session.read(cx);
        let can_restart = session.is_steamvr_streamer() && !session.steamvr_restarting;

        v_flex()
            .size_full()
            .px_8()
            .py_5()
            .gap_5()
            .child(
                widgets::card(cx)
                    .flex_none()
                    .child(widgets::section_title("Restart SteamVR"))
                    .child(caption(
                        "Restart a running VR session after changing settings or when \
                         troubleshooting. Your current VR session will end.",
                        cx,
                    ))
                    .child(
                        h_flex().child(
                            Button::new("advanced-restart-steamvr")
                                .label("Restart SteamVR")
                                .icon(gpui_kit::assets::IconName::RotateCw)
                                .outline()
                                .disabled(!can_restart)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.models
                                        .session
                                        .update(cx, |session, cx| session.restart_steamvr(cx));
                                })),
                        ),
                    ),
            )
            .when(cfg!(windows), |this| {
                this.child(
                    widgets::card(cx)
                        .flex_none()
                        .child(widgets::section_title("Alternative OpenXR launch"))
                        .child(caption(
                            "Launch BALVR's OpenXR runtime instead of SteamVR. \
                             Use this only for an OpenXR setup.",
                            cx,
                        ))
                        .child(
                            h_flex().child(
                                Button::new("advanced-launch-openxr")
                                    .label("Launch BALVR OpenXR")
                                    .outline()
                                    .on_click(|_, _, _| {
                                        #[cfg(windows)]
                                        crate::openxr_runtime::launch_openxr(
                                            &crate::get_filesystem_layout(),
                                        );
                                    }),
                            ),
                        ),
                )
            })
            .overflow_y_scrollbar()
            .id("advanced-launch-recovery")
            .into_any_element()
    }

    fn tab_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.tab == AdvancedTab::Settings {
            return self.settings_view(window, cx);
        }
        if self.tab == AdvancedTab::Tools {
            return self.tools_view(cx);
        }
        let models = &self.models;
        match self.tab {
            AdvancedTab::Settings | AdvancedTab::Tools => unreachable!(),
            AdvancedTab::Logs => self
                .logs
                .get_or_insert_with(|| cx.new(|cx| logs::LogsTab::new(models, window, cx)))
                .clone()
                .into_any_element(),
            AdvancedTab::Installation => self
                .installation
                .get_or_insert_with(|| {
                    cx.new(|cx| installation::InstallationTab::new(models, window, cx))
                })
                .clone()
                .into_any_element(),
            AdvancedTab::Debug => self
                .debug
                .get_or_insert_with(|| cx.new(|cx| debug::DebugTab::new(models, window, cx)))
                .clone()
                .into_any_element(),
        }
    }
}

impl Render for AdvancedPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = AdvancedTab::ALL
            .iter()
            .position(|tab| *tab == self.tab)
            .unwrap_or(0);
        let content = self.tab_view(window, cx);
        let theme = cx.theme();

        v_flex()
            .size_full()
            .child(
                v_flex()
                    .flex_none()
                    .px_8()
                    .pt_6()
                    .gap_1()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Settings & tools"),
                    )
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        "Technical settings, diagnostics, and maintenance. \
                         For everyday use, return to Overview.",
                    )),
            )
            .child(
                div().flex_none().px_8().pt_4().child(
                    TabBar::new("advanced-tabs")
                        .underline()
                        .selected_index(selected)
                        .children(AdvancedTab::ALL.map(|tab| Tab::new().label(tab.label())))
                        .on_click(cx.listener(|this, index: &usize, _, cx| {
                            this.select(AdvancedTab::ALL[*index], cx)
                        })),
                ),
            )
            .child(div().flex_1().min_h_0().w_full().child(content))
    }
}
