use super::models::{self, NewVersion};
use balvr_packets::PathValuePair;
use gpui_kit::{
    App, FontWeight, ParentElement, SharedString, Styled, Window,
    assets::IconName,
    component::{
        ActiveTheme, WindowExt,
        button::{Button, ButtonVariants},
        dialog::DialogFooter,
        h_flex,
        text::TextView,
        v_flex,
    },
    div, px,
};

const RELEASES_URL: &str = "https://github.com/AkaiMage/BALVR/releases/latest";

/// Opens the "New BALVR version available" dialog with the release notes.
pub fn show(new_version: NewVersion, window: &mut Window, cx: &mut App) {
    let version = SharedString::from(new_version.version);
    let message = SharedString::from(new_version.message);

    window.open_dialog(cx, move |dialog, _, cx| {
        let hide_version = version.clone();

        dialog
            .title("New BALVR version available")
            .w(px(560.))
            .child(
                v_flex()
                    .gap_4()
                    .pb_1()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("BALVR v{version}")),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .p_3()
                            .rounded(cx.theme().radius_lg)
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().group_box)
                            .child(
                                div()
                                    .text_sm()
                                    .child("Download the latest release from GitHub:"),
                            )
                            .child(
                                Button::new("download-release")
                                    .label("Open releases")
                                    .icon(IconName::ExternalLink)
                                    .primary()
                                    .on_click(|_, _, cx| cx.open_url(RELEASES_URL)),
                            ),
                    )
                    .child(TextView::markdown("new-version-notes", message.clone())),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("no-remind")
                            .label("Don't remind me again for this version")
                            .ghost()
                            .on_click(move |_, window, cx| {
                                models::set_session_values(
                                    cx,
                                    vec![PathValuePair {
                                        path: balvr_packets::parse_path(
                                            "session_settings.extra.new_version_popup.content.hide_while_version",
                                        )
                                        .unwrap(),
                                        value: serde_json::Value::String(hide_version.to_string()),
                                    }],
                                );
                                window.close_dialog(cx);
                            }),
                    )
                    .child(
                        Button::new("close-new-version")
                            .label("Close")
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
    });
}
