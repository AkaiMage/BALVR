//! Everything the simple pages leave out: the full settings tree, logs, installation
//! maintenance and streamer debugging tools.

mod debug;
mod installation;
mod logs;
mod settings_tree;

use super::models::Models;
use gpui_kit::{
    AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement, Render,
    Styled, Window, div,
    component::{
        ActiveTheme,
        tab::{Tab, TabBar},
        v_flex,
    },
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
    // Tabs are created when first shown and kept alive, so they keep their state
    settings_tree: Option<Entity<settings_tree::SettingsTree>>,
    logs: Option<Entity<logs::LogsTab>>,
    installation: Option<Entity<installation::InstallationTab>>,
    debug: Option<Entity<debug::DebugTab>>,
}

impl AdvancedPage {
    pub fn new(models: &Models, _: &mut Window, _: &mut Context<Self>) -> Self {
        Self {
            models: models.clone(),
            tab: AdvancedTab::Settings,
            settings_tree: None,
            logs: None,
            installation: None,
            debug: None,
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

    fn tab_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let models = &self.models;
        match self.tab {
            AdvancedTab::Settings => self
                .settings_tree
                .get_or_insert_with(|| {
                    cx.new(|cx| settings_tree::SettingsTree::new(models, window, cx))
                })
                .clone()
                .into_any_element(),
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
                    .px_8()
                    .pt_6()
                    .gap_1()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Advanced"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(
                                "Every setting and maintenance tool in one place, for \
                                 troubleshooting and fine-tuning. The other pages cover \
                                 everyday use.",
                            ),
                    ),
            )
            .child(
                div().px_8().pt_4().child(
                    TabBar::new("advanced-tabs")
                        .underline()
                        .selected_index(selected)
                        .children(
                            AdvancedTab::ALL
                                .map(|tab| Tab::new().label(tab.label())),
                        )
                        .on_click(cx.listener(|this, index: &usize, _, cx| {
                            this.select(AdvancedTab::ALL[*index], cx)
                        })),
                ),
            )
            .child(div().flex_1().min_h_0().w_full().child(content))
    }
}
