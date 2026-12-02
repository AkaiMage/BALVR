//! Rendering of the schema nodes. Each node renders as `Parts`: its control, its reset button
//! and the content nested below it, which the parent lays out.

use super::{
    DropdownKind, SettingsTree, child_path, format,
    graphics_adapters::graphics_adapters,
    lookup,
    schema::{ChoiceItem, Entry, Node, NodeKind, NumberSpec, Variant, display_path},
};
use crate::ui::{advanced::link_label, widgets};
use balvr_packets::PathSegment;
use balvr_session::StreamLink;
use gpui_kit::{
    AnyElement, AnyView, App, Context, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Selectable, Sizable,
        alert::Alert,
        button::{Button, ButtonGroup, ButtonVariants},
        h_flex,
        input::{Input, NumberInput},
        select::Select,
        slider::Slider,
        switch::Switch,
        tag::Tag,
        tooltip::Tooltip,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use serde_json as json;
use settings_schema::{ChoiceControlType, NumericGuiType};
use std::rc::Rc;

// Element id tags, combined with the node key
const LABEL: u64 = 0;
const HELP: u64 = 1;
const NOTICE: u64 = 2;
const RESET: u64 = 3;
const CONTROL: u64 = 4;
const COLLAPSE: u64 = 5;
const STEAMVR_RESTART: u64 = 6;
const STREAM_RESTART: u64 = 7;
const REAL_TIME: u64 = 8;
const REMOVE: u64 = 9;
const MOVE_UP: u64 = 10;
const MOVE_DOWN: u64 = 11;
const ADD: u64 = 12;
const LINK: u64 = 13;
const VARIANTS: u64 = 100;

const STEAMVR_RESTART_HELP: &str =
    "Changing this setting will make SteamVR restart!\nPlease save your in-game progress first";
const STREAM_RESTART_HELP: &str = "SteamVR stays open. The encoder is rebuilt, and the headset \
    reconnects if the picture format changes.";
const REAL_TIME_HELP: &str = "This setting can be changed in real-time during streaming!";
const USB_HELP: &str = "Used while streaming over USB. Wi-Fi has its own value: pick Wi-Fi at the \
    top to edit it.";
const WIFI_HELP: &str = "Used while streaming over Wi-Fi, including the fallback after the cable \
    is unplugged. USB has its own value: pick USB at the top to edit it.";

static NULL: json::Value = json::Value::Null;

fn id(key: &SharedString, tag: u64) -> ElementId {
    ElementId::NamedInteger(key.clone(), tag)
}

fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |window, cx| {
        let text = text.clone();
        Tooltip::element(move |_, _| div().max_w(px(380.)).child(text.clone())).build(window, cx)
    }
}

#[derive(Default)]
pub(super) struct Parts {
    control: Option<AnyElement>,
    reset: Option<AnyElement>,
    nested: Option<AnyElement>,
}

impl Parts {
    fn is_empty(&self) -> bool {
        self.control.is_none() && self.reset.is_none() && self.nested.is_none()
    }
}

/// Keep the editor and its reset together, with a bounded column that can wrap below the label.
fn control_group(control: Option<AnyElement>, reset: Option<AnyElement>) -> Option<AnyElement> {
    if control.is_none() && reset.is_none() {
        return None;
    }

    Some(
        h_flex()
            .flex_none()
            .w(px(344.))
            .max_w_full()
            .min_w_0()
            .ml_auto()
            .gap_2()
            .items_center()
            .child(h_flex().flex_1().min_w_0().justify_end().children(control))
            .when_some(reset, |this, reset| {
                this.child(div().flex_none().child(reset))
            })
            .into_any_element(),
    )
}

/// Content nested below its parent, like a section's entries or a list's elements
fn indent(content: AnyElement, cx: &App) -> AnyElement {
    div()
        .min_w_0()
        .ml_1()
        .pl_4()
        .border_l_1()
        .border_color(cx.theme().border)
        .child(content)
        .into_any_element()
}

/// A row without a label: the control on the right, the nested content below
fn row(leading: Option<AnyElement>, parts: Parts, cx: &App) -> AnyElement {
    v_flex()
        .flex_none()
        .min_w_0()
        .gap_2()
        .child(
            h_flex()
                .min_h(px(32.))
                .flex_wrap()
                .gap_2()
                .items_center()
                .children(leading)
                .children(control_group(parts.control, parts.reset)),
        )
        .when_some(parts.nested, |this, nested| this.child(indent(nested, cx)))
        .into_any_element()
}

/// Content of a choice variant, optional or switch, shown below the parent's control
fn unlabeled(parts: Parts, cx: &App) -> Option<AnyElement> {
    if parts.control.is_none() && parts.reset.is_none() {
        parts.nested
    } else {
        Some(row(None, parts, cx))
    }
}

impl SettingsTree {
    pub(super) fn render_top_level(
        &mut self,
        entry: &Entry,
        value: &json::Value,
        filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filter = filter
            && !self
                .view
                .search()
                .is_some_and(|search| search.matched.contains(&entry.node.key));
        let parts = self.render_node(&entry.node, value, filter, window, cx);

        widgets::card(cx)
            .flex_none()
            .min_w_0()
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .items_center()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(180.))
                            .gap_1()
                            .child(widgets::section_title(entry.display.clone()))
                            .when_some(entry.help.clone(), |this, help| {
                                this.child(widgets::caption(help, cx))
                            }),
                    )
                    .children(control_group(parts.control, parts.reset)),
            )
            .when_some(entry.notice.clone(), |this, notice| {
                this.child(Alert::warning(id(&entry.node.key, NOTICE), notice).small())
            })
            .when_some(parts.nested, |this, nested| this.child(nested))
            .into_any_element()
    }

    fn render_entries(
        &mut self,
        entries: &[Entry],
        value: &json::Value,
        filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(json) = self.view.json().cloned() else {
            return vec![];
        };
        let mut rows = vec![];
        for entry in entries {
            if entry.hidden {
                continue;
            }
            // The Wi-Fi variant sits under the hidden `wireless` section, not beside the entry
            let (entry, value) = match (self.link, entry.link_binding.wifi()) {
                (StreamLink::Wifi, Some(wifi)) => {
                    (wifi, lookup(&json, &wifi.node.path).unwrap_or(&NULL))
                }
                _ => (entry, &value[entry.id.as_str()]),
            };

            let (visible, filter_content) = match self.view.search() {
                Some(search) if filter => (
                    search.visible.contains(&entry.node.key),
                    !search.matched.contains(&entry.node.key),
                ),
                _ => (true, false),
            };
            if visible {
                rows.push(self.render_entry(entry, value, filter_content, window, cx));
            }
        }

        rows
    }

    fn render_entry(
        &mut self,
        entry: &Entry,
        value: &json::Value,
        filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let parts = self.render_node(&entry.node, value, filter, window, cx);
        let key = &entry.node.key;
        let group = matches!(
            entry.node.kind,
            NodeKind::Section { .. }
                | NodeKind::Array(_)
                | NodeKind::Vector { .. }
                | NodeKind::Dictionary { .. }
        );
        let muted = cx.theme().muted_foreground;

        let label = h_flex()
            .flex_1()
            .min_w(px(180.))
            .flex_wrap()
            .gap_2()
            .items_center()
            .child(
                div()
                    .id(id(key, LABEL))
                    .min_w_0()
                    .max_w_full()
                    .text_sm()
                    .when(group, |this| this.font_weight(FontWeight::SEMIBOLD))
                    .child(entry.display.clone())
                    .tooltip(tooltip(display_path(key).to_owned())),
            )
            .when_some(entry.help.clone(), |this, help| {
                this.child(
                    div()
                        .id(id(key, HELP))
                        .flex_none()
                        .text_color(muted)
                        .child(Icon::new(IconName::CircleQuestionMark).small())
                        .tooltip(tooltip(help)),
                )
            })
            .when(entry.link_binding.is_per_link(), |this| {
                let link = self.link;
                this.child(
                    div()
                        .id(id(key, LINK))
                        .flex_none()
                        .child(Tag::secondary().xsmall().child(link_label(link)))
                        .tooltip(tooltip(match link {
                            StreamLink::Usb => USB_HELP,
                            StreamLink::Wifi => WIFI_HELP,
                        })),
                )
            })
            .when(entry.steamvr_restart, |this| {
                this.child(
                    div()
                        .id(id(key, STEAMVR_RESTART))
                        .flex_none()
                        .child(Tag::warning().xsmall().child("SteamVR restart"))
                        .tooltip(tooltip(STEAMVR_RESTART_HELP)),
                )
            })
            .when(entry.stream_restart, |this| {
                this.child(
                    div()
                        .id(id(key, STREAM_RESTART))
                        .flex_none()
                        .child(Tag::secondary().outline().xsmall().child("Stream restart"))
                        .tooltip(tooltip(STREAM_RESTART_HELP)),
                )
            })
            .when(entry.real_time, |this| {
                this.child(
                    div()
                        .id(id(key, REAL_TIME))
                        .flex_none()
                        .child(Tag::success().outline().xsmall().child("Live"))
                        .tooltip(tooltip(REAL_TIME_HELP)),
                )
            });

        v_flex()
            .flex_none()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .min_h(px(32.))
                    .flex_wrap()
                    .gap_3()
                    .items_center()
                    .child(label)
                    .children(control_group(parts.control, parts.reset)),
            )
            .when_some(entry.notice.clone(), |this, notice| {
                this.child(Alert::warning(id(key, NOTICE), notice).small())
            })
            .when_some(parts.nested, |this, nested| this.child(indent(nested, cx)))
            .into_any_element()
    }

    pub(super) fn render_node(
        &mut self,
        node: &Node,
        value: &json::Value,
        filter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Parts {
        let searching = self.view.search().is_some();

        match &node.kind {
            NodeKind::Section {
                entries,
                collapsible,
            } => {
                let collapsible = *collapsible && !searching;
                let collapsed = collapsible && value["gui_collapsed"].as_bool() == Some(true);
                let nested = if collapsed {
                    None
                } else {
                    let rows = self.render_entries(entries, value, filter, window, cx);
                    (!rows.is_empty()).then(|| v_flex().gap_3().children(rows).into_any_element())
                };

                Parts {
                    control: collapsible.then(|| self.collapse_button(node, collapsed, cx)),
                    reset: None,
                    nested,
                }
            }
            NodeKind::Choice {
                default,
                variants,
                gui,
                ..
            } => {
                let current = value["variant"].as_str().unwrap_or_default();
                let control = match gui {
                    ChoiceControlType::ButtonGroup => {
                        self.choice_buttons(node, variants, current, cx)
                    }
                    ChoiceControlType::Dropdown => {
                        let state = self.dropdown_state(
                            node,
                            || {
                                variants
                                    .iter()
                                    .map(|variant| variant.item.clone())
                                    .collect()
                            },
                            current,
                            DropdownKind::Variant,
                            window,
                            cx,
                        );
                        // Select styles size its inner input, not its full-width outer element.
                        div()
                            .w(px(240.))
                            .max_w_full()
                            .h_6()
                            .child(Select::new(&state).small())
                            .into_any_element()
                    }
                };
                let reset = self.reset_button(
                    node,
                    child_path(&node.path, "variant"),
                    current != default.as_ref(),
                    json::Value::String(default.to_string()),
                    cx,
                );
                let nested = variants
                    .iter()
                    .find(|variant| variant.item.value == current)
                    .and_then(|variant| variant.content.as_ref())
                    .and_then(|content| {
                        let parts = self.render_node(content, &value[current], filter, window, cx);
                        unlabeled(parts, cx)
                    });

                Parts {
                    control: Some(control),
                    reset: Some(reset),
                    nested,
                }
            }
            NodeKind::Optional {
                default_set,
                content,
            } if matches!(content.kind, NodeKind::Boolean { .. }) => {
                let NodeKind::Boolean {
                    default: default_val,
                } = content.kind
                else {
                    unreachable!()
                };
                let set = value["set"].as_bool().unwrap_or(false);
                let current_val = value["content"].as_bool().unwrap_or(default_val);
                let active = if !set {
                    0usize
                } else if !current_val {
                    1
                } else {
                    2
                };
                let changed = set != *default_set || (set && current_val != default_val);
                let default_json = json::json!({ "set": *default_set, "content": default_val });
                let path = node.path.clone();

                let control = ButtonGroup::new(id(&node.key, CONTROL))
                    .outline()
                    .small()
                    .children(["Auto", "Off", "On"].into_iter().enumerate().map(
                        |(index, label)| {
                            Button::new(id(&node.key, VARIANTS + index as u64))
                                .label(label)
                                .selected(index == active)
                        },
                    ))
                    .on_click(cx.listener(move |this, clicked: &Vec<usize>, window, cx| {
                        let Some(&choice) = clicked.first() else {
                            return;
                        };
                        let next = match choice {
                            0 => json::json!({ "set": false, "content": default_val }),
                            1 => json::json!({ "set": true, "content": false }),
                            _ => json::json!({ "set": true, "content": true }),
                        };
                        this.commit(path.clone(), next, window, cx);
                    }))
                    .into_any_element();

                Parts {
                    control: Some(control),
                    reset: Some(self.reset_button(
                        node,
                        node.path.clone(),
                        changed,
                        default_json,
                        cx,
                    )),
                    nested: None,
                }
            }
            NodeKind::Optional {
                default_set: default,
                content,
            }
            | NodeKind::Switch {
                default_enabled: default,
                content,
            } => {
                let field = if matches!(node.kind, NodeKind::Optional { .. }) {
                    "set"
                } else {
                    "enabled"
                };
                let path = child_path(&node.path, field);
                let on = value[field].as_bool().unwrap_or(false);

                let nested = if on {
                    let parts = self.render_node(content, &value["content"], filter, window, cx);
                    unlabeled(parts, cx)
                } else {
                    None
                };

                Parts {
                    control: Some(self.switch(node, path.clone(), on, cx)),
                    reset: Some(self.reset_button(
                        node,
                        path,
                        on != *default,
                        json::Value::Bool(*default),
                        cx,
                    )),
                    nested,
                }
            }
            NodeKind::Boolean { default } => {
                let on = value.as_bool().unwrap_or(false);

                Parts {
                    control: Some(self.switch(node, node.path.clone(), on, cx)),
                    reset: Some(self.reset_button(
                        node,
                        node.path.clone(),
                        on != *default,
                        json::Value::Bool(*default),
                        cx,
                    )),
                    nested: None,
                }
            }
            NodeKind::Number(spec) => {
                let control = self.number(node, spec, value, window, cx);
                let changed = value
                    .as_f64()
                    .is_none_or(|value| !format::numbers_eq(value, spec.default));
                let reset = format::to_json(spec.default, spec.ty).map(|default| {
                    self.reset_button(node, node.path.clone(), changed, default, cx)
                });

                Parts {
                    control: Some(control),
                    reset,
                    nested: None,
                }
            }
            NodeKind::Text { default } => {
                let state = self.text_state(&node.key, &node.path, None, value, window, cx);

                Parts {
                    control: Some(
                        Input::new(&state)
                            .small()
                            .w(px(280.))
                            .max_w_full()
                            .into_any_element(),
                    ),
                    reset: Some(self.reset_button(
                        node,
                        node.path.clone(),
                        value.as_str() != Some(default.as_ref()),
                        json::Value::String(default.to_string()),
                        cx,
                    )),
                    nested: None,
                }
            }
            NodeKind::Array(elements) => {
                let collapsed = !searching && value["gui_collapsed"].as_bool() == Some(true);
                let nested = (!collapsed).then(|| {
                    let mut rows = vec![];
                    for (index, element) in elements.iter().enumerate() {
                        let parts =
                            self.render_node(element, &value["content"][index], filter, window, cx);
                        if !parts.is_empty() {
                            let leading =
                                widgets::caption(format!("{}", index + 1), cx).into_any_element();
                            rows.push(row(Some(leading), parts, cx));
                        }
                    }
                    v_flex().gap_2().children(rows).into_any_element()
                });

                Parts {
                    control: (!searching).then(|| self.collapse_button(node, collapsed, cx)),
                    reset: None,
                    nested,
                }
            }
            NodeKind::Vector { default, .. } | NodeKind::Dictionary { default, .. } => {
                self.list(node, default, value, window, cx)
            }
            NodeKind::Unsupported => Parts {
                control: Some(widgets::caption("Unsupported setting type", cx).into_any_element()),
                reset: None,
                nested: None,
            },
        }
    }

    fn collapse_button(&self, node: &Node, collapsed: bool, cx: &mut Context<Self>) -> AnyElement {
        let path = child_path(&node.path, "gui_collapsed");

        Button::new(id(&node.key, COLLAPSE))
            .ghost()
            .xsmall()
            .icon(Icon::new(if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            }))
            .label(if collapsed { "Expand" } else { "Collapse" })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.commit(path.clone(), json::Value::Bool(!collapsed), window, cx)
            }))
            .into_any_element()
    }

    fn reset_button(
        &self,
        node: &Node,
        path: Vec<PathSegment>,
        changed: bool,
        default: json::Value,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = node.default_label().unwrap_or_else(|| "default".into());

        Button::new(id(&node.key, RESET))
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::Undo2))
            .tooltip(format!("Reset to {label}"))
            .disabled(!changed)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.commit(path.clone(), default.clone(), window, cx)
            }))
            .into_any_element()
    }

    fn switch(
        &self,
        node: &Node,
        path: Vec<PathSegment>,
        on: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Switch::new(id(&node.key, CONTROL))
            .checked(on)
            .small()
            .on_click(cx.listener(move |this, on: &bool, window, cx| {
                this.commit(path.clone(), json::Value::Bool(*on), window, cx)
            }))
            .into_any_element()
    }

    fn choice_buttons(
        &self,
        node: &Node,
        variants: &[Variant],
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = child_path(&node.path, "variant");
        let values = variants
            .iter()
            .map(|variant| variant.item.value.clone())
            .collect::<Vec<_>>();

        ButtonGroup::new(id(&node.key, CONTROL))
            .outline()
            .small()
            .max_w_full()
            .flex_wrap()
            .gap_y_1()
            .justify_end()
            .children(variants.iter().enumerate().map(|(index, variant)| {
                Button::new(id(&node.key, VARIANTS + index as u64))
                    .label(variant.item.title.clone())
                    .selected(variant.item.value == current)
            }))
            .on_click(cx.listener(move |this, clicked: &Vec<usize>, window, cx| {
                if let Some(value) = clicked.first().and_then(|index| values.get(*index)) {
                    this.commit(
                        path.clone(),
                        json::Value::String(value.to_string()),
                        window,
                        cx,
                    );
                }
            }))
            .into_any_element()
    }

    fn number(
        &mut self,
        node: &Node,
        spec: &NumberSpec,
        value: &json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = value.as_f64().unwrap_or(spec.default);

        if spec.graphics_adapter
            && let Some(adapters) = graphics_adapters()
        {
            let index = current.max(0.0) as usize;
            let state = self.dropdown_state(
                node,
                || {
                    adapters
                        .iter()
                        .enumerate()
                        .map(|(index, name)| ChoiceItem {
                            value: index.to_string().into(),
                            title: name.clone().into(),
                        })
                        .collect()
                },
                &index.to_string(),
                DropdownKind::Adapter(spec.ty),
                window,
                cx,
            );

            return div()
                .w(px(280.))
                .max_w_full()
                .h_6()
                .child(
                    Select::new(&state)
                        .small()
                        .placeholder(format!("{index}: not present")),
                )
                .into_any_element();
        }

        let muted = cx.theme().muted_foreground;
        let suffix = spec
            .suffix
            .clone()
            .map(|suffix| div().text_xs().text_color(muted).child(suffix));
        let text = self.text_state(
            &node.key,
            &node.path,
            Some((spec.ty, spec.gui.clone())),
            value,
            window,
            cx,
        );

        match &spec.gui {
            NumericGuiType::Slider { .. } => {
                let slider = self.slider_state(node, spec, current, window, cx);

                h_flex()
                    .w(px(302.))
                    .max_w_full()
                    .min_w_0()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(60.))
                            .child(Slider::new(&slider).w_full()),
                    )
                    .child(
                        Input::new(&text)
                            .small()
                            .flex_none()
                            .w(px(110.))
                            .when_some(suffix, |this, suffix| this.suffix(suffix)),
                    )
                    .into_any_element()
            }
            NumericGuiType::TextBox => NumberInput::new(&text)
                .small()
                .w(px(180.))
                .max_w_full()
                .when_some(suffix, |this, suffix| this.suffix(suffix))
                .into_any_element(),
        }
    }

    /// Vector or dictionary: elements that can be added, removed and reordered
    fn list(
        &mut self,
        node: &Node,
        default: &[json::Value],
        value: &json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Parts {
        let default_key = match &node.kind {
            NodeKind::Dictionary { default_key, .. } => Some(default_key.clone()),
            _ => None,
        };
        let dictionary = default_key.is_some();
        let searching = self.view.search().is_some();
        let collapsed = !searching && value["gui_collapsed"].as_bool() == Some(true);
        let content = value["content"].as_array().map_or(&[][..], Vec::as_slice);
        let changed = !json_list_eq(content, default);

        let reset = self.reset_button(
            node,
            child_path(&node.path, "content"),
            changed,
            json::Value::Array(default.to_vec()),
            cx,
        );
        let control = (!searching).then(|| self.collapse_button(node, collapsed, cx));

        let fixed = matches!(node.kind, NodeKind::Vector { fixed: true, .. });
        if fixed {
            let elements = self.element_nodes(node, content.len());
            let mut rows = vec![];
            for (index, element) in elements.iter().enumerate() {
                let parts = self.render_node(element, &content[index], false, window, cx);
                rows.push(row(None, parts, cx));
            }
            return Parts {
                control,
                reset: Some(reset),
                nested: (!collapsed && !rows.is_empty())
                    .then(|| v_flex().gap_2().children(rows).into_any_element()),
            };
        }

        let nested = if collapsed {
            None
        } else {
            let count = content.len();
            let elements = self.element_nodes(node, count);
            let mut rows = vec![];
            for (index, element) in elements.iter().enumerate() {
                let element_value = if dictionary {
                    &content[index][1]
                } else {
                    &content[index]
                };
                let parts = self.render_node(element, element_value, false, window, cx);

                let mut leading = h_flex()
                    .max_w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_1()
                    .items_center()
                    .child(self.list_button(node, element, index, ListEdit::Remove, count, cx))
                    .child(self.list_button(node, element, index, ListEdit::MoveUp, count, cx))
                    .child(self.list_button(node, element, index, ListEdit::MoveDown, count, cx));
                if dictionary {
                    let key_path = [
                        node.path.as_slice(),
                        &["content".into(), index.into(), 0.into()],
                    ]
                    .concat();
                    let key_state = self.text_state(
                        &super::schema::path_key(&key_path),
                        &key_path,
                        None,
                        &content[index][0],
                        window,
                        cx,
                    );
                    leading = leading.child(
                        Input::new(&key_state)
                            .small()
                            .w(px(200.))
                            .max_w_full()
                            .ml_1(),
                    );
                } else {
                    leading = leading.child(
                        div()
                            .ml_1()
                            .child(widgets::caption(format!("{}", index + 1), cx)),
                    );
                }

                rows.push(row(Some(leading.into_any_element()), parts, cx));
            }

            let list_path = node.path.clone();
            let add = Button::new(id(&node.key, ADD))
                .outline()
                .xsmall()
                .icon(Icon::new(IconName::Plus))
                .label(if dictionary {
                    "Add entry"
                } else {
                    "Add element"
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.edit_list(
                        &list_path,
                        |content, list| {
                            content.push(match &default_key {
                                Some(key) => json::json!([key, list["value"].clone()]),
                                None => list["element"].clone(),
                            })
                        },
                        window,
                        cx,
                    )
                }));

            Some(
                v_flex()
                    .gap_2()
                    .children(rows)
                    .child(h_flex().child(add))
                    .into_any_element(),
            )
        };

        Parts {
            control,
            reset: Some(reset),
            nested,
        }
    }

    fn list_button(
        &self,
        list: &Node,
        element: &Rc<Node>,
        index: usize,
        edit: ListEdit,
        count: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (tag, icon, tooltip, enabled) = match edit {
            ListEdit::Remove => (REMOVE, IconName::Trash, "Remove", true),
            ListEdit::MoveUp => (MOVE_UP, IconName::ArrowUp, "Move up", index > 0),
            ListEdit::MoveDown => (
                MOVE_DOWN,
                IconName::ArrowDown,
                "Move down",
                index + 1 < count,
            ),
        };
        let list_path = list.path.clone();

        Button::new(id(&element.key, tag))
            .ghost()
            .xsmall()
            .icon(Icon::new(icon))
            .tooltip(tooltip)
            .disabled(!enabled)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.edit_list(
                    &list_path,
                    |content, _| {
                        if index >= content.len() {
                            return;
                        }
                        match edit {
                            ListEdit::Remove => {
                                content.remove(index);
                            }
                            ListEdit::MoveUp if index > 0 => content.swap(index, index - 1),
                            ListEdit::MoveDown if index + 1 < content.len() => {
                                content.swap(index, index + 1)
                            }
                            _ => (),
                        }
                    },
                    window,
                    cx,
                )
            }))
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
enum ListEdit {
    Remove,
    MoveUp,
    MoveDown,
}

fn json_list_eq(a: &[json::Value], b: &[json::Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| super::json_values_eq(a, b))
}
