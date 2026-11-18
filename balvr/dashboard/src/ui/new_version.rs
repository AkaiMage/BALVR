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
use std::{path::PathBuf, process::Command, rc::Rc};

const RELEASES_URL: &str = "https://github.com/AkaiMage/BALVR/releases";
const LAUNCHER_DOWNLOAD_URL: &str = if cfg!(windows) {
    "https://github.com/AkaiMage/BALVR/releases/latest/download/balvr_launcher_windows.zip"
} else {
    "https://github.com/AkaiMage/BALVR/releases/latest/download/balvr_launcher_linux.tar.gz"
};

/// Opens the "New BALVR version available" dialog with the release notes.
pub fn show(new_version: NewVersion, window: &mut Window, cx: &mut App) {
    let launcher_path: Option<Rc<PathBuf>> = crate::get_filesystem_layout()
        .launcher_exe()
        .filter(|path| path.exists())
        .map(Rc::new);
    let version = SharedString::from(new_version.version);
    let message = SharedString::from(new_version.message);

    window.open_dialog(cx, move |dialog, _, cx| {
        let launcher_button = if let Some(path) = launcher_path.clone() {
            Button::new("open-launcher")
                .label("Open Launcher")
                .icon(IconName::ExternalLink)
                .primary()
                .on_click(move |_, window, cx| {
                    match Command::new(path.as_path()).spawn() {
                        Ok(_) => {
                            super::shutdown_steamvr(cx).detach();
                            window.close_dialog(cx);
                        }
                        Err(error) => {
                            balvr_common::error!("Could not start {}: {error}", path.display());
                        }
                    }
                })
        } else {
            Button::new("download-launcher")
                .label("Download Launcher")
                .icon(IconName::Download)
                .primary()
                .on_click(|_, _, cx| cx.open_url(LAUNCHER_DOWNLOAD_URL))
        };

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
                                    .child("You can download this version using the launcher:"),
                            )
                            .child(launcher_button),
                    )
                    .child(TextView::markdown("new-version-notes", message.clone()))
                    .child(
                        div().child(
                            Button::new("releases-page")
                                .label("Releases page")
                                .link()
                                .on_click(|_, _, cx| cx.open_url(RELEASES_URL)),
                        ),
                    ),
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
