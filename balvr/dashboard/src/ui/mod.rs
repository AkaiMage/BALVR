mod about;
mod advanced;
mod assets;
mod devices;
mod home;
pub mod models;
mod new_version;
mod notifications;
mod performance;
mod preset_control;
mod settings;
mod setup_wizard;
mod widgets;

use crate::data_sources::{DataSources, PolledEvent, ServerRequest, Waker};
use balvr_common::{BALVR_GIT_COMMIT, error, warn};
use balvr_packets::PathValuePair;
use futures::{StreamExt, channel::mpsc as async_mpsc};
use gpui_kit::{
    Action, AnyView, App, AppContext, Context, Entity, ExternalPaths, FontWeight,
    InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions, actions,
    component::{
        ActiveTheme, Icon, Sizable, Theme, ThemeMode,
        button::{Button, ButtonVariants},
        h_flex, v_flex,
    },
    div,
    prelude::FluentBuilder,
    px, size,
};
use models::{Backend, Models, OpenSetupWizardRequested};
use std::{
    path::PathBuf,
    sync::{Arc, mpsc},
};

actions!(dashboard, [OpenSetupWizard]);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Home,
    Devices,
    Settings,
    Performance,
    Advanced,
    About,
}

impl Page {
    const ALL: [Page; 6] = [
        Page::Home,
        Page::Devices,
        Page::Settings,
        Page::Performance,
        Page::Advanced,
        Page::About,
    ];

    fn label(self) -> &'static str {
        match self {
            Page::Home => "Home",
            Page::Devices => "Devices",
            Page::Settings => "Settings",
            Page::Performance => "Performance",
            Page::Advanced => "Advanced",
            Page::About => "About",
        }
    }

    fn icon(self) -> gpui_kit::assets::IconName {
        use gpui_kit::assets::IconName;
        match self {
            Page::Home => IconName::House,
            Page::Devices => IconName::Headset,
            Page::Settings => IconName::SlidersHorizontal,
            Page::Performance => IconName::Activity,
            Page::Advanced => IconName::Wrench,
            Page::About => IconName::Info,
        }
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
                window_bounds: Some(WindowBounds::centered(size(px(1080.), px(720.)), cx)),
                window_min_size: Some(size(px(860.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("BALVR Dashboard (streamer {BALVR_GIT_COMMIT})").into()),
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
    page: Page,
    pages: Vec<(Page, AnyView)>,
    notification_bar: Entity<notifications::NotificationBar>,
    setup_wizard: Option<Entity<setup_wizard::SetupWizard>>,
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
            move |_, cx| {
                let close_steamvr =
                    session.read(cx).settings.as_ref().is_some_and(|s| {
                        s.extra.steamvr_launcher.open_close_steamvr_with_dashboard
                    });
                if close_steamvr {
                    shutdown_steamvr(cx);
                }

                true
            }
        });

        let notification_bar =
            cx.new(|cx| notifications::NotificationBar::new(&models, window, cx));

        Self {
            models,
            page: Page::Home,
            pages: vec![],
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
            Page::Settings => cx
                .new(|cx| settings::SettingsPage::new(models, window, cx))
                .into(),
            Page::Performance => cx
                .new(|cx| performance::PerformancePage::new(models, window, cx))
                .into(),
            Page::Advanced => cx
                .new(|cx| advanced::AdvancedPage::new(models, window, cx))
                .into(),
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
        self._subscriptions.push(cx.subscribe(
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
        ));
        self.setup_wizard = Some(wizard);
        cx.notify();
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().gap_1().children(Page::ALL.into_iter().map(|page| {
            let selected = self.page == page;
            h_flex()
                .id(SharedString::from(page.label()))
                .h(px(36.))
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.page = page;
                    cx.notify();
                }))
        }))
    }

    fn render_steamvr_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (connected, desktop) = {
            let session = self.models.session.read(cx);
            (session.server_connected, session.desktop_streamer)
        };
        let theme = cx.theme();

        v_flex()
            .gap_2()
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .child(div().size(px(8.)).rounded_full().bg(if connected {
                        theme.success
                    } else {
                        theme.muted_foreground
                    }))
                    .child(if desktop {
                        "Desktop streamer running"
                    } else if connected {
                        "Streamer running"
                    } else {
                        "Streamer stopped"
                    }),
            )
            .when(desktop, |this| {
                this.child(
                    Button::new("stop-desktop")
                        .label("Stop Desktop")
                        .small()
                        .w_full()
                        .on_click(|_, _, cx| {
                            models::request(cx, ServerRequest::ShutdownSteamvr);
                        }),
                )
                .child(
                    Button::new("open-video")
                        .label("Open video")
                        .icon(gpui_kit::assets::IconName::Film)
                        .outline()
                        .small()
                        .w_full()
                        .on_click(cx.listener(|this, _, _, cx| this.pick_videos(cx))),
                )
            })
            .when(!desktop, |this| {
                this.child(if connected {
                    Button::new("restart-steamvr")
                        .label("Restart SteamVR")
                        .small()
                        .w_full()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.models
                                .session
                                .update(cx, |session, cx| session.restart_steamvr(cx))
                        }))
                } else {
                    Button::new("launch-steamvr")
                        .label("Launch SteamVR")
                        .primary()
                        .small()
                        .w_full()
                        .on_click(|_, _, cx| {
                            cx.background_executor()
                                .spawn(async {
                                    crate::steamvr_launcher::LAUNCHER.lock().launch_steamvr()
                                })
                                .detach()
                        })
                })
            })
            .when(!connected && cfg!(windows), |this| {
                this.child(
                    Button::new("start-desktop")
                        .label("Start Desktop")
                        .outline()
                        .small()
                        .w_full()
                        .on_click(|_, _, cx| {
                            cx.background_executor()
                                .spawn(async {
                                    crate::desktop::launch(&crate::get_filesystem_layout())
                                })
                                .detach()
                        }),
                )
            })
            .when(cfg!(windows), |this| {
                this.child(
                    Button::new("launch-openxr")
                        .label("Launch BALVR OpenXR")
                        .ghost()
                        .small()
                        .w_full()
                        .on_click(|_, _, _| {
                            #[cfg(windows)]
                            crate::openxr_runtime::launch_openxr(&crate::get_filesystem_layout());
                        }),
                )
            })
    }

    /// Sends the video files among `paths` to the desktop streamer and reports the rest.
    fn open_videos(&self, paths: &[PathBuf], cx: &mut App) {
        for path in paths {
            if crate::desktop::is_video_file(path) {
                models::request(cx, ServerRequest::OpenVideo(path.clone()));
            } else {
                warn!(
                    "{} is not a video. Supported: {}",
                    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy(),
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
            this.update(cx, |this, cx| this.open_videos(&paths, cx)).ok();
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
            .child(div().text_xl().child("Drop a video to play it in the headset"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(crate::desktop::VIDEO_EXTENSIONS.join(", ")),
            )
            .drag_over::<ExternalPaths>(|style, _, _, _| style.visible())
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.open_videos(paths.paths(), cx)
            }))
    }
}

/// Asks the streamer to stop SteamVR and waits for it, killing it after a grace period.
pub fn shutdown_steamvr(cx: &App) {
    models::request(cx, ServerRequest::ShutdownSteamvr);
    crate::steamvr_launcher::LAUNCHER
        .lock()
        .ensure_steamvr_shutdown();
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let root = div()
            .size_full()
            .relative()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|this, _: &OpenSetupWizard, window, cx| {
                this.open_setup_wizard(window, cx)
            }))
            .on_action(cx.listener(|this, OpenPage(page): &OpenPage, _, cx| {
                this.page = *page;
                cx.notify();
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

        if let Some(wizard) = &self.setup_wizard {
            return root.child(wizard.clone()).child(self.render_drop_overlay(cx));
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
                            h_flex()
                                .px_2()
                                .pt_1()
                                .gap_2()
                                .items_baseline()
                                .child(div().text_xl().font_weight(FontWeight::BOLD).child("BALVR"))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(BALVR_GIT_COMMIT),
                                ),
                        )
                        .child(self.render_nav(cx))
                        .child(div().flex_1())
                        .child(self.render_steamvr_card(cx)),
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
