mod about;
mod advanced;
mod assets;
mod devices;
mod home;
pub mod models;
mod new_version;
mod notifications;
mod performance;
mod setup_wizard;
mod widgets;

use crate::data_sources::{DataSources, PolledEvent, ServerRequest, Waker};
use balvr_common::{error, warn};
use balvr_packets::PathValuePair;
use futures::{StreamExt, channel::mpsc as async_mpsc};
use gpui_kit::{
    Action, AnyView, App, AppContext, Context, Entity, ExternalPaths, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Render, Role, SharedString,
    StatefulInteractiveElement, Styled, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions, actions,
    component::{
        ActiveTheme, Icon, Sizable, Theme, ThemeMode, button::Button, h_flex,
        scroll::ScrollableElement, v_flex,
    },
    div,
    prelude::FluentBuilder,
    px, rgb, size,
};
use models::{Backend, Models, OpenSetupWizardRequested};
use std::{
    path::PathBuf,
    sync::{Arc, mpsc},
};

actions!(dashboard, [OpenSetupWizard, OpenVideoPicker]);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Home,
    Devices,
    Performance,
    Advanced,
    About,
}

impl Page {
    fn label(self) -> &'static str {
        match self {
            Page::Home => "Overview",
            Page::Devices => "Headset setup",
            Page::Performance => "Performance",
            Page::Advanced => "Settings & tools",
            Page::About => "About",
        }
    }

    fn icon(self) -> gpui_kit::assets::IconName {
        use gpui_kit::assets::IconName;
        match self {
            Page::Home => IconName::House,
            Page::Devices => IconName::Headset,
            Page::Performance => IconName::Activity,
            Page::Advanced => IconName::Wrench,
            Page::About => IconName::Info,
        }
    }

    fn is_advanced(self) -> bool {
        matches!(self, Page::Performance | Page::Advanced | Page::About)
    }
}

/// Switches the dashboard to another page, from anywhere in the window.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = dashboard, no_json)]
pub struct OpenPage(pub Page);

pub fn run(events_sender: mpsc::Sender<PolledEvent>, events_receiver: mpsc::Receiver<PolledEvent>) {
    gpui_kit::application()
        .with_assets(assets::DashboardAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            Theme::update(cx, |theme| {
                theme.background = rgb(0x101522).into();
                theme.foreground = rgb(0xe9eef8).into();
                theme.group_box = rgb(0x192131).into();
                theme.border = rgb(0x303b50).into();
                theme.muted_foreground = rgb(0xa6b1c7).into();
                theme.secondary = rgb(0x222d41).into();
                theme.sidebar = rgb(0x131a28).into();
                theme.sidebar_foreground = theme.foreground;
                theme.sidebar_accent = rgb(0x2c3855).into();
                theme.sidebar_accent_foreground = theme.foreground;
                theme.primary = rgb(0xa8b8ff).into();
                theme.primary_hover = rgb(0xc0cbff).into();
                theme.primary_active = rgb(0x93a5f0).into();
                theme.primary_foreground = rgb(0x131a30).into();
                theme.ring = theme.primary;
                theme.radius = px(8.);
                theme.radius_lg = px(12.);
            });

            // The data source threads wake this task, which drains their events on the UI thread
            let (wake_sender, mut wake_receiver) = async_mpsc::unbounded::<()>();
            let waker: Waker = Arc::new(move || {
                wake_sender.unbounded_send(()).ok();
            });
            cx.set_global(Backend(DataSources::new(
                waker,
                events_sender,
                events_receiver,
            )));
            models::request(cx, ServerRequest::GetSession);

            let models = Models::new(cx);

            cx.spawn({
                let models = models.clone();
                async move |cx| {
                    while wake_receiver.next().await.is_some() {
                        // Coalesce the wakeups that piled up while this task waited
                        while wake_receiver.try_recv().is_ok() {}
                        cx.update(|cx| models.pump(cx));
                    }
                }
            })
            .detach();

            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(size(px(1120.), px(800.)), cx)),
                window_min_size: Some(size(px(860.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("BALVR".into()),
                    ..Default::default()
                }),
                app_id: Some("balvr.dashboard".into()),
                ..Default::default()
            };
            gpui_kit::open_window(window_options, cx, |window, cx| {
                cx.new(|cx| Shell::new(models, window, cx))
            })
            .expect("failed to open the dashboard window");

            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
}

struct Shell {
    models: Models,
    focus_handle: FocusHandle,
    page: Page,
    advanced_expanded: bool,
    pages: Vec<(Page, AnyView)>,
    advanced_page: Option<Entity<advanced::AdvancedPage>>,
    notification_bar: Entity<notifications::NotificationBar>,
    setup_wizard: Option<(Entity<setup_wizard::SetupWizard>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl Shell {
    fn new(models: Models, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe(&models.session, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &models.session,
                window,
                |this, _, _: &OpenSetupWizardRequested, window, cx| {
                    this.open_setup_wizard(window, cx)
                },
            ),
            cx.observe_in(&models.session, window, |_, session, window, cx| {
                if let Some(new_version) = session.update(cx, |model, _| model.new_version.take()) {
                    new_version::show(new_version, window, cx);
                }
            }),
        ];

        window.on_window_should_close(cx, {
            let session = models.session.clone();
            let shutting_down = std::rc::Rc::new(std::cell::Cell::new(false));
            move |_, cx| {
                let close_steamvr = session
                    .read(cx)
                    .settings()
                    .is_some_and(|s| s.extra.steamvr_launcher.open_close_steamvr_with_dashboard);
                if !close_steamvr {
                    return true;
                }

                // Waiting for SteamVR can take seconds; keep the window responsive and quit once
                // the shutdown finishes.
                if !shutting_down.replace(true) {
                    let shutdown = shutdown_steamvr(cx);
                    cx.spawn(async move |cx| {
                        shutdown.await;
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                }

                false
            }
        });

        let notification_bar =
            cx.new(|cx| notifications::NotificationBar::new(&models, window, cx));
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        Self {
            models,
            focus_handle,
            page: Page::Home,
            advanced_expanded: false,
            pages: vec![],
            advanced_page: None,
            notification_bar,
            setup_wizard: None,
            _subscriptions: subscriptions,
        }
    }

    fn page_view(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        if let Some((_, view)) = self.pages.iter().find(|(p, _)| *p == page) {
            return view.clone();
        }

        let models = &self.models;
        let view: AnyView = match page {
            Page::Home => cx.new(|cx| home::HomePage::new(models, window, cx)).into(),
            Page::Devices => cx
                .new(|cx| devices::DevicesPage::new(models, window, cx))
                .into(),
            Page::Performance => cx
                .new(|cx| performance::PerformancePage::new(models, window, cx))
                .into(),
            Page::Advanced => {
                let entity = cx.new(|cx| advanced::AdvancedPage::new(models, window, cx));
                self.advanced_page = Some(entity.clone());
                entity.into()
            }
            Page::About => cx
                .new(|cx| about::AboutPage::new(models, window, cx))
                .into(),
        };
        self.pages.push((page, view.clone()));

        view
    }

    fn open_setup_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.setup_wizard.is_some() {
            return;
        }

        let wizard = cx.new(|cx| setup_wizard::SetupWizard::new(&self.models, window, cx));
        let subscription = cx.subscribe(
            &wizard,
            |this, _, event: &setup_wizard::SetupWizardEvent, cx| {
                let setup_wizard::SetupWizardEvent::Close { finished } = *event;
                if finished {
                    models::set_session_values(
                        cx,
                        vec![PathValuePair {
                            path: balvr_packets::parse_path(
                                "session_settings.extra.open_setup_wizard",
                            )
                            .unwrap(),
                            value: serde_json::Value::Bool(false),
                        }],
                    );
                }
                this.setup_wizard = None;
                cx.notify();
            },
        );
        self.setup_wizard = Some((wizard, subscription));
        cx.notify();
    }

    fn select_page(&mut self, page: Page, cx: &mut Context<Self>) {
        let was_advanced = self.page == Page::Advanced;
        self.page = page;
        if page.is_advanced() {
            self.advanced_expanded = true;
        }
        if was_advanced
            && page != Page::Advanced
            && let Some(advanced) = &self.advanced_page
        {
            advanced.update(cx, |advanced, cx| advanced.on_hide(cx));
        }
        cx.notify();
    }

    fn nav_item(&self, page: Page, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selected = self.page == page;
        h_flex()
            .id(SharedString::from(page.label()))
            .h(px(40.))
            .px_3()
            .gap_3()
            .items_center()
            .rounded(cx.theme().radius)
            .text_sm()
            .cursor_pointer()
            .when(selected, |this| {
                this.bg(cx.theme().sidebar_accent)
                    .text_color(cx.theme().sidebar_accent_foreground)
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!selected, |this| {
                this.text_color(cx.theme().sidebar_foreground.opacity(0.7))
                    .hover(|this| this.bg(cx.theme().sidebar_accent.opacity(0.5)))
            })
            .child(Icon::new(page.icon()).small())
            .child(page.label())
            .on_click(cx.listener(move |this, _, _, cx| this.select_page(page, cx)))
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let advanced_selected = self.page.is_advanced();
        v_flex()
            .gap_1()
            .child(self.nav_item(Page::Home, cx))
            .child(self.nav_item(Page::Devices, cx))
            .child(
                v_flex()
                    .mt_6()
                    .pt_4()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .id("advanced-menu")
                            .h(px(36.))
                            .px_3()
                            .gap_3()
                            .items_center()
                            .rounded(cx.theme().radius)
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .cursor_pointer()
                            .hover(|this| this.bg(cx.theme().sidebar_accent.opacity(0.5)))
                            .when(advanced_selected, |this| {
                                this.text_color(cx.theme().sidebar_foreground)
                            })
                            .child(Icon::new(gpui_kit::assets::IconName::Wrench).small())
                            .child(div().flex_1().child("Advanced"))
                            .child(
                                Icon::new(if self.advanced_expanded {
                                    gpui_kit::assets::IconName::ChevronDown
                                } else {
                                    gpui_kit::assets::IconName::ChevronRight
                                })
                                .small(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.advanced_expanded = !this.advanced_expanded;
                                cx.notify();
                            })),
                    )
                    .when(self.advanced_expanded, |this| {
                        this.child(
                            v_flex()
                                .ml_3()
                                .pl_2()
                                .gap_1()
                                .border_l_1()
                                .border_color(cx.theme().border)
                                .children(
                                    [Page::Performance, Page::Advanced, Page::About]
                                        .into_iter()
                                        .map(|page| self.nav_item(page, cx)),
                                ),
                        )
                    }),
            )
    }

    fn render_help(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .p_3()
            .gap_2()
            .rounded(cx.theme().radius_lg)
            .bg(cx.theme().secondary.opacity(0.5))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child("Need a hand?"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Walk through connecting your headset."),
            )
            .child(
                Button::new("sidebar-setup-help")
                    .label("Setup guide")
                    .icon(gpui_kit::assets::IconName::Headset)
                    .outline()
                    .small()
                    .w_full()
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_setup_wizard(window, cx)),
                    ),
            )
    }

    /// Sends the video files among `paths` to the desktop streamer and reports the rest.
    fn open_videos(&self, paths: &[PathBuf], cx: &mut App) {
        for path in paths {
            if crate::desktop::is_video_file(path) {
                models::request(cx, ServerRequest::OpenVideo(path.clone()));
            } else {
                warn!(
                    "{} is not a video. Supported: {}",
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy(),
                    crate::desktop::VIDEO_EXTENSIONS.join(", ")
                );
            }
        }
        // Dashboard logs reach the notification bar only when queued events are drained
        self.models.pump(cx);
    }

    fn pick_videos(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open video".into()),
        });
        cx.spawn(async move |this, cx| {
            let paths = match picked.await {
                // `None` means the picker was cancelled
                Ok(Ok(paths)) => paths.unwrap_or_default(),
                Ok(Err(err)) => {
                    error!("Failed to open the file picker: {err}");
                    vec![]
                }
                Err(_) => vec![],
            };
            this.update(cx, |this, cx| this.open_videos(&paths, cx))
                .ok();
        })
        .detach();
    }

    /// Covers the window while files are dragged over it. It stays hidden otherwise, but keeps
    /// its hitbox so the drag-over style and the drop reach it wherever the cursor is.
    fn render_drop_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        v_flex()
            .absolute()
            .inset_0()
            .invisible()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(theme.background.opacity(0.9))
            .border_2()
            .border_color(theme.primary)
            .child(Icon::new(gpui_kit::assets::IconName::Film).large())
            .child(
                div()
                    .text_xl()
                    .child("Drop a video to play it in the headset"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(crate::desktop::VIDEO_EXTENSIONS.join(", ")),
            )
            .drag_over::<ExternalPaths>(|style, _, _, _| style.visible())
            .on_drop(
                cx.listener(|this, paths: &ExternalPaths, _, cx| {
                    this.open_videos(paths.paths(), cx)
                }),
            )
    }
}

/// Asks the streamer to stop SteamVR and waits for it on a background thread, killing it after a
/// grace period.
pub fn shutdown_steamvr(cx: &App) -> gpui_kit::Task<()> {
    models::request(cx, ServerRequest::ShutdownSteamvr);
    cx.background_executor().spawn(async {
        crate::steamvr_launcher::LAUNCHER
            .lock()
            .ensure_steamvr_shutdown()
    })
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let root = div()
            .id("dashboard-shell")
            .role(Role::Group)
            .aria_label("BALVR dashboard")
            .track_focus(&self.focus_handle)
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|this, _: &OpenSetupWizard, window, cx| {
                this.open_setup_wizard(window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenVideoPicker, _, cx| this.pick_videos(cx)))
            .on_action(cx.listener(|this, OpenPage(page): &OpenPage, _, cx| {
                this.select_page(*page, cx);
            }));

        if self.models.session.read(cx).steamvr_restarting {
            return root
                .child(
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .child(Icon::new(gpui_kit::assets::IconName::RotateCw).large())
                        .child(div().text_xl().child("SteamVR is restarting")),
                )
                .child(self.render_drop_overlay(cx));
        }

        if let Some((wizard, _)) = &self.setup_wizard {
            return root
                .child(wizard.clone())
                .child(self.render_drop_overlay(cx));
        }

        let page = self.page_view(self.page, window, cx);
        let theme = cx.theme();

        root.child(
            h_flex()
                .size_full()
                .child(
                    v_flex()
                        .w(px(240.))
                        .h_full()
                        .flex_none()
                        .p_3()
                        .gap_4()
                        .border_r_1()
                        .border_color(theme.border)
                        .bg(theme.sidebar)
                        .child(
                            v_flex()
                                .px_3()
                                .py_4()
                                .gap_1()
                                .child(
                                    div()
                                        .text_2xl()
                                        .font_weight(FontWeight::BOLD)
                                        .child("BALVR"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Your headset companion"),
                                ),
                        )
                        .child(
                            div()
                                .id("sidebar-navigation")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scrollbar()
                                .child(self.render_nav(cx)),
                        )
                        .child(self.render_help(cx)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .h_full()
                        .min_w_0()
                        .child(
                            // Percentage heights don't resolve against a flex-grown parent, so
                            // the page is pinned to this slot. Without that, a scrollable page
                            // collapses to its title and clips everything under it.
                            div()
                                .flex_1()
                                .min_h_0()
                                .relative()
                                .child(div().absolute().inset_0().overflow_hidden().child(page)),
                        )
                        .child(self.notification_bar.clone()),
                ),
        )
        .child(self.render_drop_overlay(cx))
    }
}
