//! The presets, grouped by topic. Every individual setting lives on the Advanced page.

use super::{
    OpenPage, Page,
    models::{Models, SessionModel},
    preset_control::{PresetApplied, PresetControl, steamvr_restart_callout},
    widgets::{caption, card, page, section_title},
};
use crate::presets::PresetId;
use gpui_kit::{
    AppContext, Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, Sizable,
        button::Button,
        h_flex,
        tab::{Tab, TabBar},
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTarget {
    Vr,
    Desktop,
}

impl SettingsTarget {
    pub const ALL: [Self; 2] = [Self::Vr, Self::Desktop];

    pub fn from_streamer(desktop_streamer: bool) -> Self {
        if desktop_streamer {
            Self::Desktop
        } else {
            Self::Vr
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Vr => "VR",
            Self::Desktop => "Desktop",
        }
    }
}

/// Narrowest a column gets before the groups stack into one column
const COLUMN_MIN_WIDTH: f32 = 360.;

struct PresetGroup {
    title: &'static str,
    description: &'static str,
    icon: IconName,
    controls: Vec<Entity<PresetControl>>,
}

pub struct SettingsPage {
    session: Entity<SessionModel>,
    target: SettingsTarget,
    /// The user picked VR or Desktop. Until then the page follows whichever streamer is running.
    target_pinned: bool,
    video: PresetGroup,
    audio: PresetGroup,
    input: PresetGroup,
    desktop_picture: PresetGroup,
    desktop_audio: PresetGroup,
    /// A setting that applies on SteamVR restart changed while the streamer runs
    restart_pending: bool,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    pub fn new(models: &Models, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = vec![cx.observe(&models.session, |this, session, cx| {
            let session = session.read(cx);
            if session.steamvr_restarting {
                this.restart_pending = false;
            }
            if !this.target_pinned {
                this.target = SettingsTarget::from_streamer(session.desktop_streamer);
            }
            cx.notify();
        })];

        let mut group = |title, description, icon, ids: &[PresetId]| PresetGroup {
            title,
            description,
            icon,
            controls: ids
                .iter()
                .map(|&id| {
                    let control = cx.new(|cx| PresetControl::new(id, models, window, cx));
                    subscriptions.push(cx.subscribe(
                        &control,
                        |this: &mut Self, _, event: &PresetApplied, cx| {
                            if event.requires_steamvr_restart
                                && this.session.read(cx).server_connected
                            {
                                this.restart_pending = true;
                                cx.notify();
                            }
                        },
                    ));

                    control
                })
                .collect(),
        };

        let video = group(
            "Video",
            "Picture quality and smoothness. Higher values need a faster PC and network.",
            IconName::Monitor,
            &[
                PresetId::Resolution,
                PresetId::Framerate,
                PresetId::Codec,
                PresetId::Encoder,
                PresetId::Foveation,
            ],
        );
        let audio = group(
            "Audio",
            "Sound from the PC to the headset, and from the headset microphone to the PC.",
            IconName::Volume2,
            &[PresetId::GameAudio, PresetId::Microphone],
        );
        let input = group(
            "Input",
            "How hands, eyes and face reach SteamVR and social apps.",
            IconName::Gamepad2,
            &[PresetId::HandTrackingInteraction, PresetId::EyeFaceTracking],
        );
        let desktop_picture = group(
            "Picture",
            "Size, frame rate, and encoder for each desktop panel.",
            IconName::Monitor,
            &[
                PresetId::DesktopResolution,
                PresetId::DesktopFramerate,
                PresetId::DesktopCodec,
                PresetId::DesktopEncoder,
            ],
        );
        let desktop_audio = group(
            "Audio",
            "Sound from the PC to the headset, and from the headset microphone to the PC.",
            IconName::Volume2,
            &[PresetId::DesktopGameAudio, PresetId::DesktopMicrophone],
        );

        Self {
            session: models.session.clone(),
            target: SettingsTarget::from_streamer(models.session.read(cx).desktop_streamer),
            target_pinned: false,
            video,
            audio,
            input,
            desktop_picture,
            desktop_audio,
            restart_pending: false,
            _subscriptions: subscriptions,
        }
    }

    fn select_target(&mut self, target: SettingsTarget, cx: &mut Context<Self>) {
        self.target_pinned = true;
        if self.target == target {
            return;
        }
        self.target = target;
        cx.notify();
    }
}

fn render_group(group: &PresetGroup, cx: &Context<SettingsPage>) -> impl IntoElement {
    card(cx)
        .gap_5()
        .child(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(group.icon).text_color(cx.theme().muted_foreground))
                        .child(section_title(group.title)),
                )
                .child(caption(group.description, cx)),
        )
        .children(group.controls.iter().cloned())
}

impl Render for SettingsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_restart = self.target == SettingsTarget::Vr
            && self.restart_pending
            && self.session.read(cx).server_connected;
        let selected = SettingsTarget::ALL
            .iter()
            .position(|target| *target == self.target)
            .unwrap_or(0);

        page(
            "settings-page",
            "Settings",
            Some("Changes are saved as soon as you pick them.".into()),
            cx,
        )
        .child(
            TabBar::new("settings-target")
                .segmented()
                .selected_index(selected)
                .children(SettingsTarget::ALL.map(|target| Tab::new().label(target.label())))
                .on_click(cx.listener(|this, index: &usize, _, cx| {
                    this.select_target(SettingsTarget::ALL[*index], cx)
                })),
        )
        .when(show_restart, |this| {
            this.child(steamvr_restart_callout(
                cx.listener(|this, _, _, cx| {
                    this.restart_pending = false;
                    this.session
                        .update(cx, |session, cx| session.restart_steamvr(cx));
                    cx.notify();
                }),
                cx.listener(|this, _, _, cx| {
                    this.restart_pending = false;
                    cx.notify();
                }),
                cx,
            ))
        })
        .child(match self.target {
            SettingsTarget::Vr => h_flex()
                .w_full()
                .flex_wrap()
                .items_start()
                .gap_5()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(COLUMN_MIN_WIDTH))
                        .gap_5()
                        .child(render_group(&self.video, cx)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(COLUMN_MIN_WIDTH))
                        .gap_5()
                        .child(render_group(&self.audio, cx))
                        .child(render_group(&self.input, cx)),
                )
                .into_any_element(),
            SettingsTarget::Desktop => h_flex()
                .w_full()
                .flex_wrap()
                .items_start()
                .gap_5()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(COLUMN_MIN_WIDTH))
                        .gap_5()
                        .child(render_group(&self.desktop_picture, cx)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(COLUMN_MIN_WIDTH))
                        .gap_5()
                        .child(render_group(&self.desktop_audio, cx)),
                )
                .into_any_element(),
        })
        .child(
            card(cx).child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .child(
                        Icon::new(IconName::Wrench)
                            .text_color(cx.theme().muted_foreground)
                            .flex_none(),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().child("Looking for something specific?"))
                            .child(caption(
                                "The Advanced page lists every setting BALVR has, including \
                                 the ones these presets change.",
                                cx,
                            )),
                    )
                    .child(
                        Button::new("open-advanced")
                            .label("All settings")
                            .icon(Icon::new(IconName::SlidersHorizontal))
                            .outline()
                            .small()
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(OpenPage(Page::Advanced)), cx)
                            }),
                    ),
            ),
        )
    }
}
