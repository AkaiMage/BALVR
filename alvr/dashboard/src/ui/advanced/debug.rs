//! Streamer debugging tools.

use crate::{
    data_sources::ServerRequest,
    ui::{
        models::{self, Models},
        widgets,
    },
};
use gpui_kit::{
    Context, IntoElement, ParentElement, Render, Styled, Subscription, Window,
    prelude::FluentBuilder,
    assets::IconName,
    component::{
        Disableable,
        alert::Alert,
        button::Button,
        h_flex,
        scroll::ScrollableElement,
        v_flex,
    },
};

pub struct DebugTab {
    models: Models,
    _subscription: Subscription,
}

impl DebugTab {
    pub fn new(models: &Models, _: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            models: models.clone(),
            _subscription: cx.observe(&models.session, |_, _, cx| cx.notify()),
        }
    }
}

impl Render for DebugTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let disabled = !self.models.session.read(cx).server_connected;

        let video = widgets::card(cx)
            .child(widgets::section_title("Video stream"))
            .child(widgets::caption(
                "Asks the encoder for a new keyframe (IDR). Clears up a corrupted or frozen \
                 image without restarting the stream.",
                cx,
            ))
            .child(
                h_flex().child(
                    Button::new("insert-idr")
                        .label("Insert IDR")
                        .icon(IconName::RefreshCw)
                        .outline()
                        .disabled(disabled)
                        .on_click(|_, _, cx| models::request(cx, ServerRequest::InsertIdr)),
                ),
            );

        let recording = widgets::card(cx)
            .child(widgets::section_title("Stream recording"))
            .child(widgets::caption(
                "Saves the encoded video stream to a file, to diagnose encoder and network \
                 issues. It is not suitable for capturing gameplay: for that, record the headset \
                 or the desktop VR view instead.",
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("start-recording")
                            .label("Start recording")
                            .icon(IconName::CircleDot)
                            .outline()
                            .disabled(disabled)
                            .on_click(|_, _, cx| {
                                models::request(cx, ServerRequest::StartRecording)
                            }),
                    )
                    .child(
                        Button::new("stop-recording")
                            .label("Stop recording")
                            .icon(IconName::CircleStop)
                            .outline()
                            .disabled(disabled)
                            .on_click(|_, _, cx| {
                                models::request(cx, ServerRequest::StopRecording)
                            }),
                    ),
            );

        v_flex()
            .size_full()
            .px_8()
            .py_5()
            .gap_5()
            .when(disabled, |this| {
                this.child(
                    Alert::info(
                        "debug-streamer-stopped",
                        "These tools act on a running stream. Start SteamVR with ALVR to use them.",
                    )
                    .title("Streamer not running"),
                )
            })
            .child(video)
            .child(recording)
            .overflow_y_scrollbar()
            .id("advanced-debug")
    }
}
