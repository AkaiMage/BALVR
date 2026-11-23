use super::models::{LogNotification, Models, SessionModel};
use balvr_common::LogSeverity;
use gpui_kit::{
    Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Task, Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        scroll::ScrollableElement,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    time::{Duration, Instant},
};

/// How long info/debug and warning notifications stay before falling back to the tip.
/// Errors stay pinned until dismissed so they aren't missed while wearing the headset.
const INFO_TIMEOUT: Duration = Duration::from_secs(5);
const WARNING_TIMEOUT: Duration = Duration::from_secs(15);
const BAR_HEIGHT: f32 = 36.;
const NOTIFICATION_TIPS: &[&str] = &[
    "Start desktop to use your PC on a big screen, or start VR to play PC VR games.",
    "Plug your headset into this PC with a USB data cable. BALVR handles headset preparation.",
    "Allow USB debugging in the headset when asked. On your own PC, choose Always allow.",
    "The Headset card shows setup progress. You don't need to install the Pico 4 Enterprise app by hand.",
    "Trackers are optional. Turn them on and pair them in your headset to see their status on Overview.",
    "Need help connecting? Open Setup guide in the sidebar.",
    "Desktop and VR run one at a time. Stop the current streamer before switching.",
    "Headset speakers and mic can be toggled on Overview; picture and technical controls are in Advanced.",
];

fn notification_timeout(severity: LogSeverity) -> Option<Duration> {
    match severity {
        LogSeverity::Error => None,
        LogSeverity::Warning => Some(WARNING_TIMEOUT),
        LogSeverity::Info | LogSeverity::Debug => Some(INFO_TIMEOUT),
    }
}

struct Notification {
    message: SharedString,
    severity: LogSeverity,
    received: Instant,
}

/// Slim bar at the bottom of the window showing the latest notification, or a tip.
pub struct NotificationBar {
    session: Entity<SessionModel>,
    min_notification_level: LogSeverity,
    notification: Option<Notification>,
    /// Index into `NOTIFICATION_TIPS`, present while tips are enabled
    tip: Option<usize>,
    tip_dismissed: bool,
    expanded: bool,
    /// Clears the notification once it times out
    expiry: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl NotificationBar {
    pub fn new(models: &Models, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe(&models.session, |this, _, cx| this.update_settings(cx)),
            cx.subscribe(&models.logs, |this, _, event: &LogNotification, cx| {
                this.push_notification(event, cx)
            }),
        ];

        let mut this = Self {
            session: models.session.clone(),
            min_notification_level: LogSeverity::Debug,
            notification: None,
            tip: None,
            tip_dismissed: false,
            expanded: false,
            expiry: None,
            _subscriptions: subscriptions,
        };
        this.update_settings(cx);

        this
    }

    fn update_settings(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = &self.session.read(cx).settings else {
            return;
        };
        let logging = &settings.extra.logging;
        let prev_level = self.min_notification_level;
        let prev_tip = self.tip;
        let prev_dismissed = self.tip_dismissed;
        self.min_notification_level = logging.notification_level;

        if logging.show_notification_tip {
            if self.tip.is_none() {
                self.tip = Some(random_tip_index());
                self.tip_dismissed = false;
            }
        } else {
            self.tip = None;
        }
        if self.min_notification_level != prev_level
            || self.tip != prev_tip
            || self.tip_dismissed != prev_dismissed
        {
            cx.notify();
        }
    }

    fn push_notification(&mut self, event: &LogNotification, cx: &mut Context<Self>) {
        let now = Instant::now();
        let min_severity = if event.from_dashboard {
            if cfg!(debug_assertions) {
                LogSeverity::Debug
            } else {
                LogSeverity::Info
            }
        } else {
            self.min_notification_level
        };

        let severity = event.entry.severity;
        let replaces_current = self.notification.as_ref().is_none_or(|current| {
            let expired = notification_timeout(current.severity)
                .is_some_and(|timeout| now > current.received + timeout);
            expired || severity >= current.severity
        });

        if severity >= min_severity && replaces_current {
            self.notification = Some(Notification {
                message: event.entry.content.clone().into(),
                severity,
                received: now,
            });
            self.expiry = notification_timeout(severity).map(|timeout| {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(timeout).await;
                    this.update(cx, |this, cx| {
                        this.notification = None;
                        this.expanded = false;
                        cx.notify();
                    })
                    .ok();
                })
            });
            cx.notify();
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if self.notification.take().is_some() {
            self.expiry = None;
        } else {
            self.tip_dismissed = true;
        }
        self.expanded = false;
        cx.notify();
    }

    fn next_tip(&mut self, cx: &mut Context<Self>) {
        if let Some(tip) = &mut self.tip {
            *tip = (*tip + 1) % NOTIFICATION_TIPS.len();
            cx.notify();
        }
    }
}

fn random_tip_index() -> usize {
    // Hash keys are randomly seeded, which is enough randomness to pick a tip
    RandomState::new().build_hasher().finish() as usize % NOTIFICATION_TIPS.len()
}

impl Render for NotificationBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let (icon, accent, label, message, is_tip): (IconName, Hsla, &str, SharedString, bool) =
            if let Some(notification) = &self.notification {
                let (icon, accent, label) = match notification.severity {
                    LogSeverity::Error => (IconName::CircleX, theme.danger, "Error"),
                    LogSeverity::Warning => (IconName::TriangleAlert, theme.warning, "Warning"),
                    LogSeverity::Info => (IconName::Info, theme.info, "Info"),
                    LogSeverity::Debug => (IconName::Bug, theme.muted_foreground, "Debug"),
                };
                (icon, accent, label, notification.message.clone(), false)
            } else if let Some(tip) = self.tip.filter(|_| !self.tip_dismissed) {
                (
                    IconName::Lightbulb,
                    theme.muted_foreground,
                    "Tip",
                    NOTIFICATION_TIPS[tip].into(),
                    true,
                )
            } else {
                return div().id("notification-bar");
            };

        let expanded = self.expanded;

        h_flex()
            .id("notification-bar")
            .w_full()
            .flex_none()
            .px_4()
            .gap_3()
            .border_t_1()
            .border_color(theme.border)
            .bg(if is_tip {
                theme.sidebar
            } else {
                accent.opacity(0.12)
            })
            .text_sm()
            .map(|this| {
                if expanded {
                    this.items_start().py_2()
                } else {
                    this.h(px(BAR_HEIGHT)).items_center()
                }
            })
            .child(
                h_flex()
                    .flex_none()
                    .h(px(BAR_HEIGHT - 16.))
                    .gap_2()
                    .items_center()
                    .text_color(accent)
                    .child(Icon::new(icon).small())
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(label)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(if is_tip {
                        theme.muted_foreground
                    } else {
                        theme.foreground
                    })
                    .map(|this| {
                        if expanded {
                            this.child(
                                div()
                                    .max_h(px(200.))
                                    .py_0p5()
                                    .child(message)
                                    .overflow_y_scrollbar()
                                    .id("notification-message"),
                            )
                        } else {
                            this.truncate().child(message)
                        }
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .h(px(BAR_HEIGHT - 16.))
                    .gap_1()
                    .items_center()
                    .when(is_tip, |this| {
                        this.child(
                            Button::new("next-tip")
                                .icon(IconName::RefreshCw)
                                .ghost()
                                .xsmall()
                                .tooltip("Next tip")
                                .on_click(cx.listener(|this, _, _, cx| this.next_tip(cx))),
                        )
                    })
                    .child(
                        Button::new("expand-notification")
                            .icon(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronUp
                            })
                            .ghost()
                            .xsmall()
                            .tooltip(if expanded {
                                "Collapse"
                            } else {
                                "Show the full message"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.expanded = !this.expanded;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("dismiss-notification")
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .tooltip("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss(cx))),
                    ),
            )
    }
}
