//! Building blocks shared by the pages, so they share spacing, surfaces and type scale.

use super::models::{AudioDriverStatus, SessionModel};
use gpui_kit::{
    App, Div, Entity, FontWeight, Hsla, IntoElement, ParentElement, SharedString, Styled,
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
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

/// Preparation is separate from a live stream: a saved pairing never implies a cable is present.
pub fn wired_preparation_text(
    status: &crate::data_sources::WiredPreparationStatus,
) -> (&str, &str) {
    use crate::data_sources::WiredPreparationStatus;
    match status {
        WiredPreparationStatus::Checking => (
            "Checking headset",
            "Leave your headset plugged in. We're checking what it needs.",
        ),
        WiredPreparationStatus::Disabled => (
            "USB is turned off",
            "Turn on USB connection in Headset setup to prepare your headset automatically.",
        ),
        WiredPreparationStatus::StreamerOwned => (
            "Waiting for headset",
            "Your streamer is taking care of the connection. Keep the USB cable plugged in and allow USB debugging if asked.",
        ),
        WiredPreparationStatus::Unplugged => (
            "Plug in your headset",
            "Turn on your headset and connect it to this PC with a USB data cable.",
        ),
        WiredPreparationStatus::AuthorizationNeeded => (
            "Allow connection in headset",
            "Put on your headset and allow USB debugging. On your own PC, choose Always allow.",
        ),
        WiredPreparationStatus::Preparing(detail) => ("Preparing headset", detail),
        WiredPreparationStatus::Ready => (
            "Ready",
            "Your headset app is prepared. Choose desktop or VR to start streaming.",
        ),
        WiredPreparationStatus::Failed(detail) => ("Setup needs attention", detail),
    }
}

/// Windows virtual USB headset audio driver (`usbip-win2`) status and one-click installer.
pub fn audio_driver_card(id_prefix: &'static str, session: Entity<SessionModel>, cx: &App) -> Div {
    let status = session.read(cx).audio_driver.clone();
    let theme = cx.theme();
    let installing = matches!(status, AudioDriverStatus::Installing);
    let installed = matches!(status, AudioDriverStatus::Installed);
    let restart_required = matches!(status, AudioDriverStatus::RestartRequired);

    let mut box_div = card(cx)
        .flex_none()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(section_title("Headset audio driver"))
                .when(installed, |this| {
                    this.child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .text_sm()
                            .text_color(theme.success)
                            .child(Icon::new(IconName::Check).small())
                            .child("Ready"),
                    )
                })
                .when(restart_required, |this| {
                    this.child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .text_sm()
                            .text_color(theme.warning)
                            .child(Icon::new(IconName::RotateCw).small())
                            .child("Restart required"),
                    )
                }),
        )
        .child(caption(
            if installed {
                "BALVR's virtual USB headset (BALVR Headset) is ready. Speakers and microphone \
                 switch automatically when streaming and restore when you stop."
            } else if restart_required {
                "The headset audio driver is installed, but Windows needs a restart to activate \
                 it. Restart your PC before streaming to use BALVR Headset."
            } else {
                "Installs the Microsoft-signed usbip-win2 driver so your headset appears as a \
                 standard Windows speaker and microphone (BALVR Headset) with automatic \
                 switching. A PC restart is usually required after installing."
            },
            cx,
        ));

    if let AudioDriverStatus::Failed(ref err) = status {
        box_div = box_div.child(div().text_sm().text_color(theme.danger).child(err.clone()));
    }

    if !installed {
        let session_install = session.clone();
        let session_recheck = session;
        let failed = matches!(status, AudioDriverStatus::Failed(_));
        box_div = box_div.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .when(!restart_required, |this| {
                    this.child(
                        Button::new((id_prefix, 1usize))
                            .label(if installing {
                                "Installing driver…"
                            } else if failed {
                                "Try again"
                            } else {
                                "Install headset audio driver"
                            })
                            .icon(IconName::Download)
                            .primary()
                            .disabled(installing)
                            .on_click(move |_, _, cx| {
                                session_install
                                    .update(cx, |model, cx| model.install_audio_driver(cx));
                            }),
                    )
                })
                .child(
                    Button::new((id_prefix, 2usize))
                        .label("Recheck")
                        .icon(IconName::RotateCw)
                        .outline()
                        .disabled(installing)
                        .on_click(move |_, _, cx| {
                            session_recheck.update(cx, |model, cx| model.recheck_audio_driver(cx));
                        }),
                )
                .when(failed, |this| {
                    this.child(
                        Button::new((id_prefix, 3usize))
                            .label("Open download page")
                            .ghost()
                            .on_click(|_, _, cx| {
                                cx.open_url(crate::audio_driver::USBIP_RELEASES_URL)
                            }),
                    )
                }),
        );
    }

    box_div
}
