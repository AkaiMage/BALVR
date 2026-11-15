//! Everything the simple pages leave out: the full settings tree, logs, installation
//! maintenance and streamer debugging tools.

mod debug;
mod installation;
mod logs;
mod settings_tree;

use super::{
    models::Models,
    settings::{LINKS, SettingsTarget, link_label},
    widgets::caption,
};
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement, Render,
    Styled, Subscription, Window,
    component::{
        ActiveTheme, Sizable, h_flex,
        tab::{Tab, TabBar},
        v_flex,
    },
    div,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdvancedTab {
    Settings,
    Logs,
    Installation,
    Debug,
}

impl AdvancedTab {
    const ALL: [AdvancedTab; 4] = [
        AdvancedTab::Settings,
        AdvancedTab::Logs,
        AdvancedTab::Installation,
        AdvancedTab::Debug,
    ];

    fn label(self) -> &'static str {
        match self {
            AdvancedTab::Settings => "All settings",
            AdvancedTab::Logs => "Logs",
            AdvancedTab::Installation => "Installation",
            AdvancedTab::Debug => "Debug",
        }
    }
}

pub struct AdvancedPage {
    models: Models,
    tab: AdvancedTab,
    settings_target: SettingsTarget,
    /// The user picked VR or Desktop. Until then All settings follows whichever streamer is running.
    settings_target_pinned: bool,
    // Tabs are created when first shown and kept alive, so they keep their state
    vr_settings: Option<Entity<settings_tree::SettingsTree>>,
    desktop_settings: Option<Entity<settings_tree::SettingsTree>>,
    logs: Option<Entity<logs::LogsTab>>,
    installation: Option<Entity<installation::InstallationTab>>,
    debug: Option<Entity<debug::DebugTab>>,
    _subscription: Subscription,
}

impl AdvancedPage {
    pub fn new(models: &Models, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let desktop = models.session.read(cx).desktop_streamer;
        let subscription = cx.observe(&models.link, |_, _, cx| cx.notify());
        Self {
            models: models.clone(),
            tab: AdvancedTab::Settings,
            settings_target: SettingsTarget::from_streamer(desktop),
            settings_target_pinned: false,
            vr_settings: None,
            desktop_settings: None,
            logs: None,
            installation: None,
            debug: None,
            _subscription: subscription,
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
        self.tab = tab;
        cx.notify();
    }

    fn settings_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if !self.settings_target_pinned {
            let desktop = self.models.session.read(cx).desktop_streamer;
            self.settings_target = SettingsTarget::from_streamer(desktop);
        }
        let models = &self.models;
        let selected = SettingsTarget::ALL
            .iter()
            .position(|target| *target == self.settings_target)
            .unwrap_or(0);
        let link = self.models.link.read(cx).link;
        let selected_link = LINKS.iter().position(|l| *l == link).unwrap_or(0);
        let tree = match self.settings_target {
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
                                        this.settings_target_pinned = true;
                                        this.settings_target = SettingsTarget::ALL[*index];
                                        cx.notify();
                                    })),
                            )
                            .child(
                                TabBar::new("advanced-settings-link")
                                    .segmented()
                                    .small()
                                    .selected_index(selected_link)
                                    .children(
                                        LINKS.map(|link| Tab::new().label(link_label(link))),
                                    )
                                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                                        this.models.link.update(cx, |link, cx| {
                                            link.select(LINKS[*index], cx)
                                        });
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

    fn tab_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.tab == AdvancedTab::Settings {
            return self.settings_view(window, cx);
        }
        let models = &self.models;
        match self.tab {
            AdvancedTab::Settings => unreachable!(),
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
                            .child("Advanced"),
                    )
                    .child(div().text_sm().text_color(theme.muted_foreground).child(
                        "Every setting and maintenance tool in one place, for \
                                 troubleshooting and fine-tuning. The other pages cover \
                                 everyday use.",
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
