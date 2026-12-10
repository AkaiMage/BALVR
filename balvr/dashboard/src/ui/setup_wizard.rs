use super::{
    models::{self, Models, SessionModel},
    widgets,
};
use crate::data_sources::ServerRequest;
use gpui_kit::{
    AnyElement, Context, Entity, EventEmitter, FontWeight, IntoElement, ParentElement, Render,
    Styled, Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        scroll::ScrollableElement,
        stepper::{Stepper, StepperItem},
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};

pub enum SetupWizardEvent {
    Close { finished: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    PlugIn,
    Prepare,
    Choose,
}

impl Page {
    const ALL: [Page; 3] = [Page::PlugIn, Page::Prepare, Page::Choose];

    fn index(self) -> usize {
        Self::ALL.iter().position(|page| *page == self).unwrap()
    }

    fn step_label(self) -> &'static str {
        match self {
            Page::PlugIn => "Plug in",
            Page::Prepare => "Let BALVR prepare",
            Page::Choose => "Choose your experience",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Page::PlugIn => IconName::Usb,
            Page::Prepare => IconName::Headset,
            Page::Choose => IconName::CircleCheck,
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Page::PlugIn => "Connect your headset with a USB cable",
            Page::Prepare => "We take care of the headset app",
            Page::Choose => "Desktop or VR? Your choice.",
        }
    }

    fn paragraph(self) -> &'static str {
        match self {
            Page::PlugIn => {
                "Turn on your headset and connect it to this PC with a data-capable USB cable.\n\
                 Put on the headset and allow USB debugging if it asks. Choose Always allow \
                 from this computer if this is your own PC.\n\
                 First time on Pico 4 Enterprise? Enable Developer mode in the headset under \
                 Settings → General → About (tap Software Version 7 times), then turn on \
                 USB debugging under Developer."
            }
            Page::Prepare => {
                "Leave the dashboard open. BALVR checks the connected headset before you start \
                 streaming.\nOn Pico 4 Enterprise, it installs the matching app and enables \
                 microphone, eye and face permissions automatically. With automatic launch \
                 enabled, it opens the app for you too.\n\
                 If eye tracking needs calibration, complete that once in the headset settings."
            }
            Page::Choose => {
                "On Overview, check the Headset card for live setup progress.\n\
                 Choose Start desktop for your PC on a big screen, or Start VR for SteamVR games. \
                 There's no need to change picture or connection settings.\n\
                 You can reopen this guide any time. Overview shows whether your headset is ready."
            }
        }
    }
}

pub struct SetupWizard {
    session: Entity<SessionModel>,
    page: Page,
    advanced: bool,
    /// Records the reset request, not a backend confirmation.
    settings_reset: bool,
    _subscription: Subscription,
}

impl EventEmitter<SetupWizardEvent> for SetupWizard {}

impl SetupWizard {
    pub fn new(models: &Models, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            session: models.session.clone(),
            page: Page::PlugIn,
            advanced: false,
            settings_reset: false,
            _subscription: cx.observe(&models.session, |_, _, cx| cx.notify()),
        }
    }

    fn go_to(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(page) = Page::ALL.get(index) {
            self.page = *page;
            cx.notify();
        }
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.page {
            Page::PlugIn => {
                Some(
                    v_flex()
                        .gap_3()
                        .child(
                            Button::new("advanced-setup-options")
                                .label(if self.advanced {
                                    "Hide advanced setup options"
                                } else {
                                    "Advanced setup options"
                                })
                                .outline()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.advanced = !this.advanced;
                                    cx.notify();
                                })),
                        )
                        .when(self.advanced, |this| {
                            this
                    .child(div().text_sm().child(
                        "USB is the normal connection. Wi-Fi needs the firewall rule below; it is \
                         not required just to prepare the headset over USB.",
                    ))
                    .child(
                        Button::new("add-firewall-rules")
                            .label("Allow Wi-Fi through firewall")
                            .icon(IconName::ShieldCheck)
                            .outline()
                            .on_click(|_, _, cx| models::request(cx, ServerRequest::AddFirewallRules)),
                    )
                    .child(div().text_sm().child(
                        "Only reset if you want to discard your saved settings and start over. \
                         This is not needed for normal setup.",
                    ))
                    .child(
                        Button::new("reset-settings")
                            .label("Reset saved settings")
                            .icon(IconName::RotateCw)
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                models::request(cx, ServerRequest::UpdateSession(Box::default()));
                                this.settings_reset = true;
                                cx.notify();
                            })),
                    )
                    .when(self.settings_reset, |this| {
                        this.child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .text_sm()
                                .text_color(cx.theme().success)
                                .child(Icon::new(IconName::Check).small())
                                .child("Reset requested"),
                        )
                    })
                        })
                        .into_any_element(),
                )
            }
            Page::Prepare => cfg!(windows).then(|| {
                widgets::audio_driver_card("wizard-audio-driver", self.session.clone(), cx)
                    .into_any_element()
            }),
            Page::Choose => (cfg!(windows) || cfg!(target_os = "linux")).then(|| {
                let enabled = crate::autostart::is_enabled();
                let os_label = if cfg!(windows) { "Windows" } else { "Login" };
                widgets::card(cx)
                    .flex_none()
                    .child(widgets::section_title("Launch from inside your headset"))
                    .child(widgets::caption(
                        if cfg!(windows) {
                            "Start a lightweight tray agent when you sign into Windows so you can \
                             launch VR or Desktop directly from the headset lobby—even on a freshly \
                             booted PC without opening the dashboard."
                        } else {
                            "Start a lightweight background agent when you sign in (via XDG autostart) \
                             so you can launch VR or Desktop directly from the headset lobby—even on a \
                             freshly booted PC without opening the dashboard."
                        },
                        cx,
                    ))
                    .child(
                        h_flex().gap_2().child(
                            Button::new("wizard-toggle-autostart")
                                .label(if enabled {
                                    format!("Start with {os_label}: Enabled")
                                } else {
                                    format!("Enable Start with {os_label}")
                                })
                                .icon(if enabled {
                                    IconName::Check
                                } else {
                                    IconName::Play
                                })
                                .when(enabled, |b| b.primary())
                                .when(!enabled, |b| b.outline())
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    if let Err(e) = crate::autostart::set_enabled(!enabled) {
                                        balvr_common::error!(
                                            "Failed to update startup setting: {e:#}"
                                        );
                                    }
                                    cx.notify();
                                })),
                        ),
                    )
                    .into_any_element()
            }),
        }
    }
}

impl Render for SetupWizard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self.page;
        let index = page.index();
        let actions = self.render_actions(cx);
        let theme = cx.theme();

        let header = h_flex()
            .flex_none()
            .px_6()
            .py_4()
            .gap_3()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Welcome to BALVR"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Setup wizard, step {} of {}",
                                index + 1,
                                Page::ALL.len()
                            )),
                    ),
            )
            .child(
                Button::new("close-setup-wizard")
                    .icon(IconName::Close)
                    .ghost()
                    .tooltip("Close the setup wizard")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(SetupWizardEvent::Close { finished: false })
                    })),
            );

        let stepper = div()
            .w(px(210.))
            .flex_none()
            .p_6()
            .border_r_1()
            .border_color(theme.border)
            .child(
                Stepper::new("setup-wizard-steps")
                    .vertical()
                    .h(px(320.))
                    .selected_index(index)
                    .items(Page::ALL.into_iter().map(|step| {
                        StepperItem::new()
                            .icon(step.icon())
                            .child(div().text_sm().child(step.step_label()))
                    }))
                    .on_click(cx.listener(|this, step: &usize, _, cx| this.go_to(*step, cx))),
            );

        let paragraph = page.paragraph();
        let content = v_flex()
            .flex_1()
            .min_w_0()
            .p_8()
            .gap_4()
            .child(
                div()
                    .flex_none()
                    .size(px(48.))
                    .rounded(theme.radius_lg)
                    .bg(theme.secondary)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(page.icon()).large()),
            )
            .child(
                div()
                    .text_xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(page.subtitle()),
            )
            .when(!paragraph.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .text_sm()
                        .children(paragraph.lines().map(|line| div().child(line))),
                )
            })
            .when_some(actions, |this, actions| {
                this.child(div().pt_4().child(actions))
            });

        let footer = h_flex()
            .flex_none()
            .px_6()
            .py_4()
            .gap_2()
            .justify_end()
            .border_t_1()
            .border_color(theme.border)
            .when(page != Page::PlugIn, |this| {
                this.child(
                    Button::new("setup-wizard-back")
                        .label("Back")
                        .outline()
                        .on_click(cx.listener(move |this, _, _, cx| this.go_to(index - 1, cx))),
                )
            })
            .child(if page == Page::Choose {
                Button::new("setup-wizard-finish")
                    .label("Go to dashboard")
                    .primary()
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(SetupWizardEvent::Close { finished: true })
                    }))
            } else {
                Button::new("setup-wizard-next")
                    .label("Next")
                    .primary()
                    .on_click(cx.listener(move |this, _, _, cx| this.go_to(index + 1, cx)))
            });

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .bg(theme.background)
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(860.))
                    .max_h_full()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.group_box)
                    .overflow_hidden()
                    .child(header)
                    .child(
                        h_flex()
                            .min_h(px(0.))
                            .overflow_y_scrollbar()
                            .id("setup-wizard-content")
                            .child(stepper)
                            .child(content),
                    )
                    .child(footer),
            )
    }
}
