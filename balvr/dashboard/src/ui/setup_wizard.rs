use super::models::{self, Models};
use crate::data_sources::ServerRequest;
use gpui_kit::{
    AnyElement, Context, EventEmitter, FontWeight, IntoElement, ParentElement, Render, Styled,
    Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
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
    Welcome,
    ResetSettings,
    HardwareRequirements,
    SoftwareRequirements,
    Firewall,
    Recommendations,
    Finished,
}

impl Page {
    const ALL: [Page; 7] = [
        Page::Welcome,
        Page::ResetSettings,
        Page::HardwareRequirements,
        Page::SoftwareRequirements,
        Page::Firewall,
        Page::Recommendations,
        Page::Finished,
    ];

    fn index(self) -> usize {
        Self::ALL.iter().position(|page| *page == self).unwrap()
    }

    fn step_label(self) -> &'static str {
        match self {
            Page::Welcome => "Welcome",
            Page::ResetSettings => "Reset settings",
            Page::HardwareRequirements => "Hardware",
            Page::SoftwareRequirements => "Software",
            Page::Firewall => "Firewall",
            Page::Recommendations => "Recommendations",
            Page::Finished => "Finished",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Page::Welcome => IconName::Sparkles,
            Page::ResetSettings => IconName::RotateCw,
            Page::HardwareRequirements => IconName::Cpu,
            Page::SoftwareRequirements => IconName::Mic,
            Page::Firewall => IconName::ShieldCheck,
            Page::Recommendations => IconName::SlidersHorizontal,
            Page::Finished => IconName::CircleCheck,
        }
    }

    fn subtitle(self) -> &'static str {
        match self {
            Page::Welcome => "This setup wizard will help you setup BALVR.",
            Page::ResetSettings => "Reset settings",
            Page::HardwareRequirements => "Hardware requirements",
            Page::SoftwareRequirements => "Software requirements",
            Page::Firewall => "Firewall",
            Page::Recommendations => "Recommendations",
            Page::Finished => "Finished",
        }
    }

    fn paragraph(self) -> &'static str {
        match self {
            Page::Welcome => "",
            Page::ResetSettings => {
                "It is recommended to reset your settings everytime you update BALVR."
            }
            Page::HardwareRequirements => {
                "BALVR requires a dedicated and recent graphics card. Low-end Intel integrated \
                graphics may fail to work.\nMake sure you have at least one output audio device."
            }
            Page::SoftwareRequirements => {
                if cfg!(windows) {
                    "To stream the headset microphone on Windows you need to install Virtual \
                    Audio Cable, VB-Cable, Voicemeeter"
                } else if cfg!(target_os = "linux") {
                    "You need the PipeWire (0.3.49+ version) audio system to be able to stream \
                    audio and use microphone."
                } else {
                    "Unsupported OS"
                }
            }
            Page::Firewall => {
                "To communicate with the headset, some firewall rules need to be set.\nThis \
                requires administrator rights!"
            }
            Page::Recommendations => {
                "BALVR supports multiple types of PC hardware and headsets but not all might work \
                correctly with default settings. Please try tweaking different settings like \
                resolution, bitrate, encoder and others if your BALVR experience is not optimal."
            }
            Page::Finished => {
                r#"You can always restart this setup wizard from "Advanced" -> "Installation" in the sidebar."#
            }
        }
    }
}

pub struct SetupWizard {
    page: Page,
    /// Set once "Reset settings" was pressed, to confirm the action
    settings_reset: bool,
}

impl EventEmitter<SetupWizardEvent> for SetupWizard {}

impl SetupWizard {
    pub fn new(_models: &Models, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self {
            page: Page::Welcome,
            settings_reset: false,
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
            Page::ResetSettings => Some(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        Button::new("reset-settings")
                            .label("Reset settings")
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
                                .child("Settings reset to defaults"),
                        )
                    })
                    .into_any_element(),
            ),
            #[cfg(windows)]
            Page::SoftwareRequirements => Some(
                Button::new("download-vac")
                    .label("Download Virtual Audio Cable (Lite)")
                    .icon(IconName::Download)
                    .outline()
                    .on_click(|_, _, cx| {
                        cx.open_url("https://software.muzychenko.net/freeware/vac470lite.zip")
                    })
                    .into_any_element(),
            ),
            Page::Firewall => Some(
                Button::new("add-firewall-rules")
                    .label("Add firewall rules")
                    .icon(IconName::ShieldCheck)
                    .outline()
                    .on_click(|_, _, cx| models::request(cx, ServerRequest::AddFirewallRules))
                    .into_any_element(),
            ),
            _ => None,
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
                            .when(step.index() < index, |item| item.icon(IconName::Check))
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
            .px_6()
            .py_4()
            .gap_2()
            .justify_end()
            .border_t_1()
            .border_color(theme.border)
            .when(page != Page::Welcome, |this| {
                this.child(
                    Button::new("setup-wizard-back")
                        .label("Back")
                        .outline()
                        .on_click(cx.listener(move |this, _, _, cx| this.go_to(index - 1, cx))),
                )
            })
            .child(if page == Page::Finished {
                Button::new("setup-wizard-finish")
                    .label("Finish")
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
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.group_box)
                    .overflow_hidden()
                    .child(header)
                    .child(h_flex().min_h(px(368.)).child(stepper).child(content))
                    .child(footer),
            )
    }
}
