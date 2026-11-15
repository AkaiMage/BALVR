//! One preset as a choice control: a segmented button row when its few options are short, a
//! dropdown otherwise. The highlighted option follows the session; a session edited past every
//! option reads as "Custom".

use super::models::{self, Models, SessionModel};
use crate::presets::{Preset, PresetId};
use balvr_session::StreamLink;
use gpui_kit::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window,
    component::{
        ActiveTheme, Disableable, Icon, IndexPath, Selectable, Sizable,
        alert::Alert,
        button::{Button, ButtonGroup, ButtonVariants},
        h_flex,
        select::{Select, SelectEvent, SelectState},
        tag::Tag,
        tooltip::Tooltip,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use serde_json as json;
use settings_schema::ChoiceControlType;

/// A button row stays readable up to this many options...
const MAX_SEGMENTS: usize = 4;
/// ...and this many characters over all labels, so the row fits a 360 px column.
const MAX_SEGMENT_CHARS: usize = 34;

const STEAMVR_RESTART_HELP: &str =
    "Changing this setting will make SteamVR restart!\nPlease save your in-game progress first";
const STREAM_RESTART_HELP: &str = "SteamVR stays open. The encoder is rebuilt, and the headset \
    reconnects if the picture format changes.";
const CUSTOM_HELP: &str = "The current values match none of these options. They were set on the \
    Advanced page; picking an option here replaces them.";

fn preset_json<'a>(preset: &Preset, session: &'a SessionModel) -> &'a json::Value {
    if preset.id.desktop() {
        &session.desktop_settings_json
    } else {
        &session.session_settings_json
    }
}

/// Emitted after the user picks another option.
pub struct PresetApplied {
    pub requires_steamvr_restart: bool,
}

type Dropdown = SelectState<Vec<SharedString>>;

pub struct PresetControl {
    preset: Preset,
    /// The link whose values the options write, for presets for which `PresetId::per_link` holds
    link: StreamLink,
    key: SharedString,
    /// None when the session matches no option
    selected: Option<usize>,
    /// False until the first session arrives
    enabled: bool,
    /// Present when the options render as a dropdown
    dropdown: Option<Entity<Dropdown>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PresetApplied> for PresetControl {}

impl PresetControl {
    pub fn new(
        id: PresetId,
        link: StreamLink,
        models: &Models,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let preset = Preset::new(id, link);
        let key = SharedString::from(format!("preset-{id:?}"));

        let session = models.session.read(cx);
        let json = preset_json(&preset, &session);
        let selected = preset.selected(json);
        let enabled = !json.is_null();

        let label_chars = preset
            .options
            .iter()
            .map(|option| option.display_name.chars().count())
            .sum::<usize>();
        let segmented = matches!(preset.gui, ChoiceControlType::ButtonGroup)
            && preset.options.len() <= MAX_SEGMENTS
            && label_chars <= MAX_SEGMENT_CHARS;

        let mut subscriptions =
            vec![
                cx.observe_in(&models.session, window, |this, session, window, cx| {
                    this.sync(&session, window, cx)
                }),
            ];

        let dropdown = (!segmented).then(|| {
            let items = preset
                .options
                .iter()
                .map(|option| SharedString::from(option.display_name.clone()))
                .collect::<Vec<_>>();
            let dropdown = cx.new(|cx| {
                SelectState::new(
                    items,
                    selected.map(|index| IndexPath::default().row(index)),
                    window,
                    cx,
                )
            });
            subscriptions.push(cx.subscribe_in(
                &dropdown,
                window,
                |this, _, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                    let SelectEvent::Confirm(Some(name)) = event else {
                        return;
                    };
                    if let Some(index) = this
                        .preset
                        .options
                        .iter()
                        .position(|option| option.display_name == name.as_ref())
                    {
                        this.apply(index, cx);
                    }
                },
            ));

            dropdown
        });

        Self {
            preset,
            link,
            key,
            selected,
            enabled,
            dropdown,
            _subscriptions: subscriptions,
        }
    }

    fn sync(
        &mut self,
        session: &Entity<SessionModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = session.read(cx);
        let json = preset_json(&self.preset, &session);
        let selected = self.preset.selected(json);
        let enabled = !json.is_null();
        if selected == self.selected && enabled == self.enabled {
            return;
        }
        self.selected = selected;
        self.enabled = enabled;

        if let Some(dropdown) = &self.dropdown {
            dropdown.update(cx, |dropdown, cx| {
                dropdown.set_selected_index(
                    selected.map(|index| IndexPath::default().row(index)),
                    window,
                    cx,
                )
            });
        }
        cx.notify();
    }

    /// Points a per-link preset at the values of `link`. Other presets ignore it.
    pub fn set_link(
        &mut self,
        link: StreamLink,
        session: &Entity<SessionModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.preset.id.per_link() || self.link == link {
            return;
        }
        self.link = link;
        self.preset = Preset::new(self.preset.id, link);
        self.sync(session, window, cx);
    }

    fn apply(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.selected == Some(index) {
            return;
        }
        models::set_session_values(cx, self.preset.apply(index));

        // Shown right away; the session echo confirms or corrects it
        self.selected = Some(index);
        cx.emit(PresetApplied {
            requires_steamvr_restart: self.preset.requires_steamvr_restart,
        });
        cx.notify();
    }

    fn render_header(&self) -> impl IntoElement {
        let preset = &self.preset;
        let customized = self.enabled && self.selected.is_none();

        h_flex()
            .gap_2()
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(preset.name.clone()),
            )
            .when_some(preset.help.clone(), |this, help| {
                this.child(
                    Button::new(SharedString::from(format!("{}-help", self.key)))
                        .icon(Icon::new(gpui_kit::assets::IconName::CircleQuestionMark))
                        .ghost()
                        .xsmall()
                        .tooltip(help),
                )
            })
            .when(preset.requires_steamvr_restart, |this| {
                this.child(hint_tag(
                    format!("{}-steamvr-restart", self.key),
                    Tag::warning().outline(),
                    "Restarts SteamVR",
                    STEAMVR_RESTART_HELP,
                ))
            })
            .when(preset.requires_stream_restart, |this| {
                this.child(hint_tag(
                    format!("{}-stream-restart", self.key),
                    Tag::info().outline(),
                    "Restarts stream",
                    STREAM_RESTART_HELP,
                ))
            })
            .when(customized, |this| {
                this.child(hint_tag(
                    format!("{}-custom", self.key),
                    Tag::secondary(),
                    "Custom",
                    CUSTOM_HELP,
                ))
            })
    }

    fn render_choice(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(dropdown) = &self.dropdown {
            return div()
                .w_full()
                .max_w(px(320.))
                .child(
                    Select::new(dropdown)
                        .placeholder("Custom")
                        .accessibility_label(self.preset.name.clone())
                        .disabled(!self.enabled),
                )
                .into_any_element();
        }

        ButtonGroup::new(SharedString::from(format!("{}-options", self.key)))
            .outline()
            .disabled(!self.enabled)
            .children(
                self.preset
                    .options
                    .iter()
                    .enumerate()
                    .map(|(index, option)| {
                        Button::new(index)
                            .label(option.display_name.clone())
                            .selected(self.selected == Some(index))
                            .disabled(!self.enabled)
                    }),
            )
            .on_click(cx.listener(|this, clicked: &Vec<usize>, _, cx| {
                if let Some(&index) = clicked.first() {
                    this.apply(index, cx);
                }
            }))
            .into_any_element()
    }
}

impl Render for PresetControl {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_2()
            .child(self.render_header())
            .child(self.render_choice(cx))
            .when_some(self.preset.notice.clone(), |this, notice| {
                this.child(
                    Alert::warning(SharedString::from(format!("{}-notice", self.key)), notice)
                        .small(),
                )
            })
    }
}

/// Small tag explaining itself on hover.
fn hint_tag(id: String, tag: Tag, label: &'static str, help: &'static str) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .child(tag.small().child(label))
        .tooltip(move |window, cx| Tooltip::new(help).build(window, cx))
}

/// Offers to restart SteamVR now, after a setting that only applies on restart changed.
pub fn steamvr_restart_callout(
    on_restart: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();

    h_flex()
        .gap_3()
        .items_center()
        .px_4()
        .py_3()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.warning.opacity(0.4))
        .bg(theme.warning.opacity(0.08))
        .child(
            Icon::new(gpui_kit::assets::IconName::TriangleAlert)
                .text_color(theme.warning)
                .flex_none(),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Restart SteamVR to apply"),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    "Otherwise the change applies the next time the headset connects, \
                             which restarts SteamVR then. Save your in-game progress first.",
                )),
        )
        .child(
            Button::new("steamvr-restart-later")
                .label("Later")
                .ghost()
                .small()
                .on_click(on_dismiss),
        )
        .child(
            Button::new("steamvr-restart-now")
                .label("Restart SteamVR")
                .icon(Icon::new(gpui_kit::assets::IconName::RotateCw))
                .warning()
                .small()
                .on_click(on_restart),
        )
}
