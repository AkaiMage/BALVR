use super::models::{LogNotification, Models, SessionModel};
use alvr_common::LogSeverity;
use gpui_kit::{
    Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Task, Window, div, prelude::FluentBuilder, px,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        scroll::ScrollableElement,
    },
};
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    time::{Duration, Instant},
};

/// How long a notification stays before the bar falls back to the tip
const TIMEOUT: Duration = Duration::from_secs(5);
const BAR_HEIGHT: f32 = 36.;
const NOTIFICATION_TIPS: &[&str] = &[
    // The following tips are ordered roughtly in the order settings appear
    r#"If you started having crashes after changing some settings, reset ALVR by re-running "Run setup wizard" from "Advanced"->"Installation" and clicking "Reset settings"."#,
    r#"Some settings are hidden inside collapsed groups in "Advanced"->"All settings". Expand them, or use the search box to find any setting by name."#,
    r#"It's highly advisable to keep audio settings as default in ALVR and modify the default audio device in the taskbar tray."#,
    r#"Increasing "Advanced"->"Video"->"Maximum buffering" may reduce stutters at the cost of more latency."#,
    r#"Sometimes switching between h264 and HEVC codecs is necessary on certain GPUs to fix crashing or fallback to software encoding."#,
    r#"If you're using an NVIDIA GPU, it's best to use high-bitrate H264; if you're using an AMD GPU, HEVC might look better."#,
    r#"If you experience "white snow" flickering, set "Settings"->"Resolution" to "Low" and disable "Advanced"->"Video"->"Foveated encoding"."#,
    r#"Increasing "Advanced"->"Video"->"Color correction"->"Sharpness" may improve the perceived image quality."#,
    r#"If you have problems syncing external controllers or trackers to ALVR tracking space, add one element to "Advanced"->"Headset"->"Extra OpenVR properties", then set a custom "Tracking system name string"."#,
    r#"To change the visual appearance of controllers, set "Advanced"->"Headset"->"Controllers"->"Emulation mode"."#,
    r#"ALVR supports custom button bindings! If you need help, please ask us on our Discord server."#,
    r#"ALVR supports hand tracking gestures ("Settings"->"Hand tracking interaction"->"ALVR bindings"). Check out wiki how to use them properly: https://github.com/alvr-org/ALVR/wiki/Hand-tracking-controller-bindings."#,
    r#"If hand tracking gestures are annoying, you can disable them in "Advanced"->"Headset"->"Controllers"->"Hand tracking interaction". Alternatively, you can enable "Hand tracking interaction"->"Only touch"."#,
    r#"You can fine-tune the controllers' responsiveness with "Advanced"->"Headset"->"Controllers"->"Prediction"."#,
    r#"If the visual controller/hand models do not match the physical controller's position, you can tweak the offset in "Advanced"->"Headset"->"Controllers"->"Left controller position/rotation offset" (affects both controllers)."#,
    r#"When using external trackers or controllers, you should set both "Advanced"->"Headset"->"Position/Rotation recentering mode" to "Disabled"."#,
    r#"You can enable tilt mode. Set "Advanced"->"Headset"->"Position recentering mode" to "Local" and "Advanced"->"Headset"->"Rotation recentering mode" to "Tilted"."#,
    r#"If you often experience image glitching, you can trade that with stutter frames using "Advanced"->"Connection"->"Avoid video glitching"."#,
    r#"You can run custom commands/programs at headset connection/disconnection using "Advanced"->"Connection"->"Enable on connect/disconnect script"."#,
    r#"In case you want to report a bug, to get a log file, enable "Advanced"->"Extra"->"Logging"->"Log to disk". The log will be inside "session_log.txt"."#,
    r#"For hacking purposes, you can enable "Advanced"->"Extra"->"Logging"->"Log tracking", "Log button presses" and "Log haptics". You can get the data using a websocket at ws://localhost:8082/api/events."#,
    r#"In case you want to report a bug and share your log, you should enable "Advanced"->"Extra"->"Logging"->"Prefer backtrace"."#,
    r#"You can quickly cycle through tips like this one with the "Next tip" button, or by toggling "Advanced"->"Extra"->"Logging"->"Show notification tip"."#,
    r#"It's handy to enable "Advanced"->"Extra"->"SteamVR Launcher"->"Open and close SteamVR automatically"."#,
    r#"If you want to share a video recording for reporting a bug, you can enable "Advanced"->"Extra"->"Capture"->"Rolling video files" to limit the file size of the upload."#,
    // Miscellaneous
    r#"If your headset does not appear in the device list, it might be in a different subnet. Try "Devices"->"Add device manually" with IP shown from inside device."#,
];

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
        self.min_notification_level = logging.notification_level;

        if logging.show_notification_tip {
            if self.tip.is_none() {
                self.tip = Some(random_tip_index());
                self.tip_dismissed = false;
            }
        } else {
            self.tip = None;
        }
        cx.notify();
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
        let replaces_current = self
            .notification
            .as_ref()
            .is_none_or(|current| now > current.received + TIMEOUT || severity >= current.severity);

        if severity >= min_severity && replaces_current {
            self.notification = Some(Notification {
                message: event.entry.content.clone().into(),
                severity,
                received: now,
            });
            self.expiry = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TIMEOUT).await;
                this.update(cx, |this, cx| {
                    this.notification = None;
                    this.expanded = false;
                    cx.notify();
                })
                .ok();
            }));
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
