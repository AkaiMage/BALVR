//! Every session setting, rendered from the settings schema. Each top level section is a page of
//! the side list; the search box lists matches from all of them.

mod controls;
mod format;
mod graphics_adapters;
mod schema;

use crate::ui::models::{self, Models, SessionModel};
use balvr_packets::{PathSegment, PathValuePair};
use balvr_session::StreamLink;
use gpui_kit::{
    AnyElement, AppContext, Context, ElementId, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme, Icon, IndexPath, Sizable, h_flex,
        input::{Input, InputEvent, InputState, NumberInputEvent, StepAction},
        scroll::ScrollableElement,
        select::{SelectEvent, SelectState},
        slider::{SliderEvent, SliderScale, SliderState},
        tag::Tag,
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use schema::{ChoiceItem, Entry, Node, NodeKind, NumberSpec, SearchResults};
use serde_json as json;
use settings_schema::{NumberType, NumericGuiType};
use std::{collections::HashMap, rc::Rc};

/// Compares JSON values, treating floats within f32 precision as equal: session settings
/// store f32 values, which may not round-trip exactly through JSON's f64 representation.
fn json_values_eq(a: &json::Value, b: &json::Value) -> bool {
    // is_f64() excludes integers, while as_f64() alone would silently convert them
    if let json::Value::Number(n1) = a
        && let json::Value::Number(n2) = b
        && (n1.is_f64() || n2.is_f64())
        && let Some(f1) = n1.as_f64()
        && let Some(f2) = n2.as_f64()
    {
        (f1 - f2).abs() < f32::EPSILON as f64
    } else {
        a == b
    }
}

type Dropdown = SelectState<Vec<ChoiceItem>>;

/// Text field of a text setting, of a number setting or of a dictionary key
struct TextControl {
    state: Entity<InputState>,
    path: Vec<PathSegment>,
    /// None for text
    number: Option<(NumberType, NumericGuiType)>,
    _subscriptions: Vec<Subscription>,
}

struct SliderControl {
    state: Entity<SliderState>,
    path: Vec<PathSegment>,
    ty: NumberType,
    step: f64,
    live_preview: bool,
    dragging: bool,
    _subscription: Subscription,
}

#[derive(Clone, Copy)]
enum DropdownKind {
    /// Selects `<path>.variant`
    Variant,
    /// Selects the adapter index stored at the path
    Adapter(NumberType),
}

struct DropdownControl {
    state: Entity<Dropdown>,
    path: Vec<PathSegment>,
    kind: DropdownKind,
    _subscription: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsRoot {
    Vr,
    Desktop,
}

impl SettingsRoot {
    fn path_root(self) -> &'static str {
        match self {
            Self::Vr => "session_settings",
            Self::Desktop => "desktop_settings",
        }
    }

    fn json<'a>(self, session: &'a SessionModel) -> Option<&'a Rc<json::Value>> {
        let snapshot = session.loaded()?;
        Some(match self {
            Self::Vr => &snapshot.session_settings_json,
            Self::Desktop => &snapshot.desktop_settings_json,
        })
    }

    fn schema(self) -> settings_schema::SchemaNode {
        match self {
            Self::Vr => balvr_session::Settings::schema(balvr_session::session_settings_default()),
            Self::Desktop => {
                balvr_session::DesktopSettings::schema(balvr_session::desktop_settings_default())
            }
        }
    }
}

enum SettingsView {
    Loading,
    Section {
        json: Rc<json::Value>,
        selected: usize,
    },
    Search {
        json: Rc<json::Value>,
        results: Rc<SearchResults>,
        /// Restored when the search input is cleared.
        previous_section: usize,
    },
}

impl SettingsView {
    fn json(&self) -> Option<&Rc<json::Value>> {
        match self {
            Self::Loading => None,
            Self::Section { json, .. } | Self::Search { json, .. } => Some(json),
        }
    }

    fn json_mut(&mut self) -> Option<&mut Rc<json::Value>> {
        match self {
            Self::Loading => None,
            Self::Section { json, .. } | Self::Search { json, .. } => Some(json),
        }
    }

    fn selected_section(&self) -> usize {
        match self {
            Self::Loading => 0,
            Self::Section { selected, .. } => *selected,
            Self::Search {
                previous_section, ..
            } => *previous_section,
        }
    }

    fn search(&self) -> Option<&Rc<SearchResults>> {
        match self {
            Self::Search { results, .. } => Some(results),
            Self::Loading | Self::Section { .. } => None,
        }
    }
}

pub struct SettingsTree {
    session: Entity<SessionModel>,
    root: SettingsRoot,
    top_level: Rc<Vec<Entry>>,
    /// Per-link entries show and edit this link's values
    link: StreamLink,
    /// Default section index used when the first session arrives.
    default_section: usize,
    view: SettingsView,
    search_input: Entity<InputState>,
    /// Element nodes of vectors and dictionaries, keyed by the list node key
    dynamic_nodes: HashMap<SharedString, Vec<Rc<Node>>>,
    // Component states, keyed by node key and created when first shown
    texts: HashMap<SharedString, TextControl>,
    sliders: HashMap<SharedString, SliderControl>,
    dropdowns: HashMap<SharedString, DropdownControl>,
    _subscriptions: Vec<Subscription>,
}

fn child_path(path: &[PathSegment], segment: impl Into<PathSegment>) -> Vec<PathSegment> {
    let mut path = path.to_vec();
    path.push(segment.into());
    path
}

/// Value at a full session path (starting with `session_settings`) in the `session_settings` JSON
fn lookup<'a>(root: &'a json::Value, path: &[PathSegment]) -> Option<&'a json::Value> {
    path.iter()
        .skip(1)
        .try_fold(root, |value, segment| match segment {
            PathSegment::Name(name) => value.get(name.as_str()),
            PathSegment::Index(index) => value.get(*index),
        })
}

fn lookup_mut<'a>(root: &'a mut json::Value, path: &[PathSegment]) -> Option<&'a mut json::Value> {
    path.iter()
        .skip(1)
        .try_fold(root, |value, segment| match segment {
            PathSegment::Name(name) => value.get_mut(name.as_str()),
            PathSegment::Index(index) => value.get_mut(*index),
        })
}

fn control_text(value: &json::Value, number: Option<NumberType>) -> String {
    match number {
        Some(ty) => format::format_json_number(value, ty),
        None => value.as_str().unwrap_or_default().to_owned(),
    }
}

impl SettingsTree {
    pub fn new(
        models: &Models,
        root_kind: SettingsRoot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let schema = root_kind.schema();
        let root = Node::build(vec![root_kind.path_root().into()], schema);
        let NodeKind::Section { entries, .. } = root.kind else {
            unreachable!("the settings schema root is a section");
        };

        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));

        let subscriptions = vec![
            cx.observe_in(&models.session, window, |this, _, window, cx| {
                this.session_changed(window, cx)
            }),
            cx.observe(&models.link, |this, link, cx| {
                let link = link.read(cx).link();
                if link != this.link {
                    this.link = link;
                    this.update_search(cx);
                }
            }),
            cx.subscribe_in(
                &search_input,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.update_search(cx);
                    }
                },
            ),
        ];

        let default_section = entries.iter().position(|entry| !entry.hidden).unwrap_or(0);
        let view = match root_kind.json(models.session.read(cx)) {
            Some(json) => SettingsView::Section {
                json: Rc::clone(json),
                selected: default_section,
            },
            None => SettingsView::Loading,
        };

        Self {
            session: models.session.clone(),
            root: root_kind,
            top_level: Rc::new(entries),
            link: models.link.read(cx).link(),
            default_section,
            view,
            search_input,
            dynamic_nodes: HashMap::new(),
            texts: HashMap::new(),
            sliders: HashMap::new(),
            dropdowns: HashMap::new(),
            _subscriptions: subscriptions,
        }
    }

    fn session_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_json) = self.root.json(self.session.read(cx)).cloned() else {
            return;
        };
        if let Some(current) = self.view.json()
            && (Rc::ptr_eq(current, &session_json) || **current == *session_json)
        {
            return;
        }
        match &mut self.view {
            SettingsView::Loading => {
                let query = self.search_input.read(cx).value().trim().to_lowercase();
                self.view = if query.is_empty() {
                    SettingsView::Section {
                        json: session_json,
                        selected: self.default_section,
                    }
                } else {
                    SettingsView::Search {
                        json: session_json,
                        results: Rc::new(SearchResults::new(&self.top_level, self.link, &query)),
                        previous_section: self.default_section,
                    }
                };
            }
            SettingsView::Section { json, .. } | SettingsView::Search { json, .. } => {
                *json = session_json;
            }
        }

        self.sync_controls(window, cx);
        cx.notify();
    }

    /// Shows the session values in the component states, except in the field being edited and
    /// the slider being dragged. Drops the states of list elements that no longer exist.
    fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(json) = self.view.json().cloned() else {
            return;
        };

        self.texts
            .retain(|_, control| lookup(&json, &control.path).is_some());
        self.sliders
            .retain(|_, control| lookup(&json, &control.path).is_some());
        self.dropdowns
            .retain(|_, control| lookup(&json, &control.path).is_some());

        for control in self.texts.values() {
            let Some(value) = lookup(&json, &control.path) else {
                continue;
            };
            let text = control_text(value, control.number.as_ref().map(|(ty, _)| *ty));
            let state = control.state.read(cx);
            if state.value().as_ref() != text && !state.focus_handle(cx).is_focused(window) {
                control
                    .state
                    .update(cx, |state, cx| state.set_value(text, window, cx));
            }
        }

        for control in self.sliders.values() {
            if control.dragging {
                continue;
            }
            let Some(value) = lookup(&json, &control.path).and_then(json::Value::as_f64) else {
                continue;
            };
            let value = value as f32;
            if control.state.read(cx).value().end() != value {
                control
                    .state
                    .update(cx, |state, cx| state.set_value(value, window, cx));
            }
        }

        for control in self.dropdowns.values() {
            let Some(value) = lookup(&json, &control.path) else {
                continue;
            };
            let selected: SharedString = match control.kind {
                DropdownKind::Variant => value["variant"].as_str().unwrap_or_default().to_owned(),
                DropdownKind::Adapter(ty) => format::format_json_number(value, ty),
            }
            .into();
            if control.state.read(cx).selected_value() != Some(&selected) {
                control.state.update(cx, |state, cx| {
                    state.set_selected_value(&selected, window, cx)
                });
            }
        }
    }

    /// Writes a value to the session, showing it right away.
    fn commit(
        &mut self,
        path: Vec<PathSegment>,
        value: json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(json) = self.view.json_mut() else {
            return;
        };
        if lookup(json, &path) == Some(&value) {
            return;
        }
        if let Some(slot) = lookup_mut(Rc::make_mut(json), &path) {
            *slot = value.clone();
        }
        models::set_session_values(cx, vec![PathValuePair { path, value }]);

        self.sync_controls(window, cx);
        cx.notify();
    }

    /// Commits a text field, or restores the session value if the text is not valid.
    fn commit_text(&mut self, key: &SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let Some(control) = self.texts.get(key) else {
            return;
        };
        let state = control.state.clone();
        let path = control.path.clone();
        let ty = control.number.as_ref().map(|(ty, _)| *ty);
        let Some(current) = self
            .view
            .json()
            .and_then(|json| lookup(json, &path))
            .cloned()
        else {
            return;
        };

        let text = state.read(cx).value();
        let new_value = match ty {
            Some(ty) => format::parse(&text, ty),
            None => Some(json::Value::String(text.to_string())),
        };
        match new_value {
            Some(new_value) if !json_values_eq(&new_value, &current) => {
                self.commit(path, new_value, window, cx)
            }
            _ => {
                let restored = control_text(&current, ty);
                if restored != text.as_ref() {
                    state.update(cx, |state, cx| state.set_value(restored, window, cx));
                }
            }
        }
    }

    /// Handles the +/- buttons and arrow keys of a number field.
    fn step_number(
        &mut self,
        key: &SharedString,
        action: StepAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(TextControl {
            state,
            path,
            number: Some((ty, gui)),
            ..
        }) = self.texts.get(key)
        else {
            return;
        };
        let (ty, path) = (*ty, path.clone());
        let current = state
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
            .ok()
            .or_else(|| {
                self.view
                    .json()
                    .and_then(|json| lookup(json, &path))
                    .and_then(json::Value::as_f64)
            })
            .unwrap_or(0.0);
        let step = format::step(gui, ty, current);

        let mut value = format::round_significant(match action {
            StepAction::Increment => current + step,
            StepAction::Decrement => current - step,
        });
        if matches!(ty, NumberType::UnsignedInteger) {
            value = value.max(0.0);
        }
        if let Some(value) = format::to_json(value, ty) {
            self.commit(path, value, window, cx);
        }
    }

    fn slider_event(
        &mut self,
        key: &SharedString,
        event: &SliderEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(control) = self.sliders.get_mut(key) else {
            return;
        };
        let (value, released) = match event {
            SliderEvent::Change(value) => (value.end(), false),
            SliderEvent::Release(value) => (value.end(), true),
        };
        let value = format::snap_to_step(value as f64, control.step, control.ty);
        control.dragging = !released;
        let (path, ty) = (control.path.clone(), control.ty);

        if released || control.live_preview {
            if let Some(value) = format::to_json(value, ty) {
                self.commit(path, value, window, cx);
            }
        } else if let Some(text) = self.texts.get(key) {
            // Follow the drag in the value field
            text.state.update(cx, |state, cx| {
                state.set_value(format::format_number(value, ty), window, cx)
            });
        }
    }

    fn dropdown_confirmed(
        &mut self,
        key: &SharedString,
        value: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(value), Some(control)) = (value, self.dropdowns.get(key)) else {
            return;
        };
        let path = control.path.clone();
        match control.kind {
            DropdownKind::Variant => self.commit(
                child_path(&path, "variant"),
                json::Value::String(value.to_string()),
                window,
                cx,
            ),
            DropdownKind::Adapter(ty) => {
                if let Some(value) = format::parse(&value, ty) {
                    self.commit(path, value, window, cx);
                }
            }
        }
    }

    /// Applies an edit to the elements of a vector or dictionary and commits the list.
    fn edit_list(
        &mut self,
        list_path: &[PathSegment],
        edit: impl FnOnce(&mut Vec<json::Value>, &json::Value),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(list) = self.view.json().and_then(|json| lookup(json, list_path)) else {
            return;
        };
        let mut content = list["content"].as_array().cloned().unwrap_or_default();
        edit(&mut content, list);

        self.commit(
            child_path(list_path, "content"),
            json::Value::Array(content),
            window,
            cx,
        );
    }

    fn update_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        if let Some(json) = self.view.json().cloned() {
            let section = self.view.selected_section();
            self.view = if query.is_empty() {
                SettingsView::Section {
                    json,
                    selected: section,
                }
            } else {
                SettingsView::Search {
                    json,
                    results: Rc::new(SearchResults::new(&self.top_level, self.link, &query)),
                    previous_section: section,
                }
            };
        }
        cx.notify();
    }

    fn text_state(
        &mut self,
        key: &SharedString,
        path: &[PathSegment],
        number: Option<(NumberType, NumericGuiType)>,
        value: &json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(control) = self.texts.get(key) {
            return control.state.clone();
        }

        let text = control_text(value, number.as_ref().map(|(ty, _)| *ty));
        let state = cx.new(|cx| InputState::new(window, cx).default_value(text));

        let mut subscriptions = vec![cx.subscribe_in(&state, window, {
            let key = key.clone();
            move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit_text(&key, window, cx);
                }
            }
        })];
        if number.is_some() {
            subscriptions.push(cx.subscribe_in(&state, window, {
                let key = key.clone();
                move |this, _, event: &NumberInputEvent, window, cx| {
                    let NumberInputEvent::Step(action) = event;
                    this.step_number(&key, *action, window, cx);
                }
            }));
        }

        self.texts.insert(
            key.clone(),
            TextControl {
                state: state.clone(),
                path: path.to_vec(),
                number,
                _subscriptions: subscriptions,
            },
        );

        state
    }

    fn slider_state(
        &mut self,
        node: &Node,
        spec: &NumberSpec,
        value: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SliderState> {
        if let Some(control) = self.sliders.get(&node.key) {
            return control.state.clone();
        }

        let NumericGuiType::Slider {
            range, logarithmic, ..
        } = &spec.gui
        else {
            unreachable!("slider state for a text box number");
        };
        let step = format::step(&spec.gui, spec.ty, value);
        let (min, max) = (*range.start() as f32, *range.end() as f32);

        let state = cx.new(|_| {
            let mut state = SliderState::new().max(max).min(min).step(step as f32);
            // The logarithmic scale needs a positive range
            if *logarithmic && min > 0.0 && max > min {
                state = state.scale(SliderScale::Logarithmic);
            }
            state.default_value(value as f32)
        });
        let subscription = cx.subscribe_in(&state, window, {
            let key = node.key.clone();
            move |this, _, event: &SliderEvent, window, cx| {
                this.slider_event(&key, event, window, cx)
            }
        });

        self.sliders.insert(
            node.key.clone(),
            SliderControl {
                state: state.clone(),
                path: node.path.clone(),
                ty: spec.ty,
                step,
                live_preview: spec.live_preview,
                dragging: false,
                _subscription: subscription,
            },
        );

        state
    }

    fn dropdown_state(
        &mut self,
        node: &Node,
        items: impl FnOnce() -> Vec<ChoiceItem>,
        selected: &str,
        kind: DropdownKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Dropdown> {
        if let Some(control) = self.dropdowns.get(&node.key) {
            return control.state.clone();
        }

        let items = items();
        let selected_index = items
            .iter()
            .position(|item| item.value == selected)
            .map(|row| IndexPath::default().row(row));
        let state = cx.new(|cx| SelectState::new(items, selected_index, window, cx));
        let subscription = cx.subscribe_in(&state, window, {
            let key = node.key.clone();
            move |this, _, event: &SelectEvent<Vec<ChoiceItem>>, window, cx| {
                let SelectEvent::Confirm(value) = event;
                this.dropdown_confirmed(&key, value.clone(), window, cx);
            }
        });

        self.dropdowns.insert(
            node.key.clone(),
            DropdownControl {
                state: state.clone(),
                path: node.path.clone(),
                kind,
                _subscription: subscription,
            },
        );

        state
    }

    /// Nodes of the elements of a vector or dictionary, built when the list grows
    fn element_nodes(&mut self, node: &Node, count: usize) -> Vec<Rc<Node>> {
        let elements = self.dynamic_nodes.entry(node.key.clone()).or_default();
        elements.truncate(count);
        while elements.len() < count {
            let index = elements.len();
            let (path, schema) = match &node.kind {
                NodeKind::Vector {
                    default_element, ..
                } => (
                    [node.path.as_slice(), &["content".into(), index.into()]].concat(),
                    default_element.clone(),
                ),
                NodeKind::Dictionary { default_value, .. } => (
                    [
                        node.path.as_slice(),
                        &["content".into(), index.into(), 1.into()],
                    ]
                    .concat(),
                    default_value.clone(),
                ),
                _ => unreachable!("element nodes of a node that is not a list"),
            };
            elements.push(Rc::new(Node::build(path, schema)));
        }

        elements.clone()
    }

    fn select_section(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(json) = self.view.json().cloned() {
            self.view = SettingsView::Section {
                json,
                selected: index,
            };
        } else {
            self.default_section = index;
        }
        self.search_input
            .update(cx, |state, cx| state.set_value("", window, cx));
    }

    fn render_nav(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (radius, secondary, foreground, muted) = (
            theme.radius,
            theme.secondary,
            theme.foreground,
            theme.muted_foreground,
        );

        v_flex()
            .when(compact, |this| this.flex_row().flex_wrap())
            .gap_0p5()
            .children(
                self.top_level
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| !entry.hidden)
                    .map(|(index, entry)| {
                        let count = self.view.search().map(|search| search.counts[index]);
                        let selected = matches!(
                            self.view,
                            SettingsView::Section { selected, .. } if selected == index
                        );

                        h_flex()
                            .id(ElementId::named_usize("settings-tree-nav", index))
                            .flex_none()
                            .h(px(32.))
                            .px_3()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(radius)
                            .text_sm()
                            .cursor_pointer()
                            .when(selected, |this| {
                                this.bg(secondary)
                                    .text_color(foreground)
                                    .font_weight(FontWeight::SEMIBOLD)
                            })
                            .when(!selected, |this| {
                                this.text_color(if count == Some(0) {
                                    muted.opacity(0.5)
                                } else {
                                    muted
                                })
                                .hover(|this| {
                                    this.bg(secondary.opacity(0.5)).text_color(foreground)
                                })
                            })
                            .child(entry.display.clone())
                            .when_some(count.filter(|count| *count > 0), |this, count| {
                                this.child(Tag::secondary().xsmall().child(count.to_string()))
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_section(index, window, cx);
                                cx.notify();
                            }))
                    }),
            )
    }

    fn empty_state(
        icon: IconName,
        text: impl Into<SharedString>,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .py_16()
            .gap_3()
            .items_center()
            .text_color(cx.theme().muted_foreground)
            .child(Icon::new(icon).large())
            .child(div().text_sm().child(text.into()))
            .into_any_element()
    }
}

impl Render for SettingsTree {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let top_level = self.top_level.clone();
        let compact = window.viewport_size().width < px(1100.);

        let (body, scroll_id): (Vec<AnyElement>, ElementId) = match &self.view {
            SettingsView::Loading => (
                vec![Self::empty_state(
                    IconName::Hourglass,
                    "Waiting for the session",
                    cx,
                )],
                ElementId::Name("settings-tree-scroll-loading".into()),
            ),
            SettingsView::Search { json, results, .. } => {
                let json = json.clone();
                let results = results.clone();
                let body = if results.total() == 0 {
                    let query = self.search_input.read(cx).value();
                    vec![Self::empty_state(
                        IconName::Search,
                        format!("No settings match \"{}\"", query.trim()),
                        cx,
                    )]
                } else {
                    top_level
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| results.counts[*index] > 0)
                        .map(|(_, entry)| {
                            self.render_top_level(entry, &json[entry.id.as_str()], true, window, cx)
                        })
                        .collect()
                };
                (body, ElementId::Name("settings-tree-scroll-search".into()))
            }
            SettingsView::Section { json, selected } => {
                let json = json.clone();
                let selected = *selected;
                let body = top_level
                    .get(selected)
                    .map(|entry| {
                        self.render_top_level(entry, &json[entry.id.as_str()], false, window, cx)
                    })
                    .into_iter()
                    .collect();
                (
                    body,
                    ElementId::named_usize("settings-tree-scroll", selected),
                )
            }
        };
        let muted = cx.theme().muted_foreground;

        h_flex()
            .size_full()
            .px_8()
            .py_4()
            .gap_6()
            .items_start()
            .when(compact, |this| this.flex_col().gap_3())
            .child(
                v_flex()
                    .w(px(200.))
                    .flex_none()
                    .gap_3()
                    .when(compact, |this| this.w_full())
                    .child(
                        Input::new(&self.search_input)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small().text_color(muted)),
                    )
                    .child(self.render_nav(compact, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .relative()
                    .when(compact, |this| this.w_full())
                    .when(!compact, |this| this.h_full())
                    .child(
                        div().absolute().inset_0().child(
                            v_flex()
                                .size_full()
                                .gap_4()
                                .pb_4()
                                .children(body)
                                .overflow_y_scrollbar()
                                .id(scroll_id),
                        ),
                    ),
            )
    }
}
