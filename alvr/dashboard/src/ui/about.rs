use super::{models::Models, widgets};
use alvr_common::ALVR_VERSION;
use gpui_kit::{
    Context, FontWeight, IntoElement, ParentElement, Render, Styled, Window, div, px,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        scroll::ScrollableElement,
        v_flex,
    },
};

const LICENSE: &str = include_str!("../../../../LICENSE");

const LINKS: &[(&str, IconName, &str)] = &[
    (
        "Visit us on GitHub",
        IconName::Github,
        "https://github.com/alvr-org/ALVR",
    ),
    (
        "Join us on Discord",
        IconName::MessageCircle,
        "https://discord.gg/ALVR",
    ),
    (
        "Latest release",
        IconName::Download,
        "https://github.com/alvr-org/ALVR/releases/latest",
    ),
    (
        "Donate to ALVR on Open Collective",
        IconName::Heart,
        "https://opencollective.com/alvr",
    ),
];

/// (lead-in, project, license, homepage)
const CREDITS: &[(&str, &str, &str, &str)] = &[
    ("Built with", "GPUI Kit", "Apache-2.0", "https://gpui-kit.com"),
    ("Icons by", "Lucide", "ISC", "https://lucide.dev"),
];

pub struct AboutPage;

impl AboutPage {
    pub fn new(_models: &Models, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self
    }
}

impl Render for AboutPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let header = widgets::card(cx).child(
            h_flex()
                .gap_4()
                .items_center()
                .child(
                    div()
                        .flex_none()
                        .size(px(56.))
                        .rounded(theme.radius_lg)
                        .bg(theme.secondary)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::Headset).large()),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_2xl()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("ALVR streamer v{}", *ALVR_VERSION)),
                        )
                        .child(widgets::caption(
                            "Stream VR games from your PC to your headset",
                            cx,
                        )),
                ),
        );

        let links = widgets::card(cx)
            .child(widgets::section_title("Links"))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .children(LINKS.iter().map(|&(label, icon, url)| {
                        Button::new(label)
                            .label(label)
                            .icon(icon)
                            .outline()
                            .on_click(move |_, _, cx| cx.open_url(url))
                    })),
            )
            .child(
                v_flex().gap_1().pt_1().children(CREDITS.iter().map(
                    |&(lead_in, name, license, url)| {
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(widgets::caption(lead_in, cx))
                            .child(
                                Button::new(name)
                                    .label(name)
                                    .link()
                                    .xsmall()
                                    .on_click(move |_, _, cx| cx.open_url(url)),
                            )
                            .child(widgets::caption(format!("({license})"), cx))
                    },
                )),
            );

        let license = widgets::card(cx).child(widgets::section_title("License")).child(
            div()
                .h(px(360.))
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(
                    div()
                        .size_full()
                        .p_4()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(LICENSE)
                        .overflow_y_scrollbar()
                        .id("license-text"),
                ),
        );

        widgets::page("about-page", "About", None, cx)
            .child(header)
            .child(links)
            .child(license)
    }
}
