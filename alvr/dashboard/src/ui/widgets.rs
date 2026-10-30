//! Building blocks shared by the pages, so they share spacing, surfaces and type scale.

use gpui_kit::{
    App, Div, FontWeight, Hsla, IntoElement, ParentElement, SharedString, Styled,
    component::{
        ActiveTheme, h_flex,
        scroll::{Scrollable, ScrollableElement},
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};

/// Scrollable page body with a title and an optional one-line description. Add the page
/// sections as children. `id` keeps each page's scroll position apart.
pub fn page(
    id: &'static str,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    cx: &App,
) -> Scrollable<Div> {
    v_flex()
        .size_full()
        .px_8()
        .py_6()
        .gap_5()
        .overflow_y_scrollbar()
        .id(id)
        .child(
            v_flex()
                .gap_1()
                .flex_none()
                .child(
                    div()
                        .text_2xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.into()),
                )
                .when_some(description, |this, description| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(description),
                    )
                }),
        )
}

/// Raised surface grouping related content.
pub fn card(cx: &App) -> Div {
    v_flex()
        .p_5()
        .gap_3()
        .rounded(cx.theme().radius_lg)
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box)
}

/// Heading at the top of a card or section.
pub fn section_title(title: impl Into<SharedString>) -> Div {
    div()
        .text_base()
        .font_weight(FontWeight::SEMIBOLD)
        .child(title.into())
}

/// Small muted text, for captions and secondary values.
pub fn caption(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

/// Round status light.
pub fn status_dot(color: Hsla) -> Div {
    div().flex_none().size(px(8.)).rounded_full().bg(color)
}

/// Large number with a muted unit and a caption above, for live readouts.
pub fn stat(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    unit: impl Into<SharedString>,
    cx: &App,
) -> impl IntoElement {
    v_flex().gap_0p5().child(caption(label, cx)).child(
        h_flex()
            .items_baseline()
            .gap_1()
            .child(
                div()
                    .text_2xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(value.into()),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(unit.into()),
            ),
    )
}

/// Color for a battery gauge between 0 and 1.
pub fn battery_color(gauge: f32, cx: &App) -> Hsla {
    if gauge <= 0.15 {
        cx.theme().danger
    } else if gauge <= 0.3 {
        cx.theme().warning
    } else {
        cx.theme().success
    }
}
