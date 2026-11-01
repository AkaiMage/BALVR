//! The settings schema compiled once into a tree the view renders, with each node's session path
//! precomputed.

use super::format;
use balvr_packets::PathSegment;
use gpui_kit::{SharedString, component::select::SelectItem};
use serde_json as json;
use settings_schema::{ChoiceControlType, NumberType, NumericGuiType, SchemaEntry, SchemaNode};
use std::collections::{HashMap, HashSet};

pub struct Node {
    /// Full session path, starting with `session_settings`
    pub path: Vec<PathSegment>,
    /// `path` as text. Unique per node: keys the element ids and the retained control states.
    pub key: SharedString,
    pub kind: NodeKind,
}

pub enum NodeKind {
    Section {
        entries: Vec<Entry>,
        collapsible: bool,
    },
    Choice {
        default: SharedString,
        default_display: SharedString,
        variants: Vec<Variant>,
        gui: ChoiceControlType,
    },
    Optional {
        default_set: bool,
        content: Box<Node>,
    },
    Switch {
        default_enabled: bool,
        content: Box<Node>,
    },
    Boolean {
        default: bool,
    },
    Number(NumberSpec),
    Text {
        default: SharedString,
    },
    Array(Vec<Node>),
    Vector {
        default_element: SchemaNode,
        default: Vec<json::Value>,
        /// The list stays at its saved length. Add, remove, and reorder stay hidden.
        fixed: bool,
    },
    Dictionary {
        default_key: String,
        default_value: SchemaNode,
        default: Vec<json::Value>,
    },
    Unsupported,
}

pub struct NumberSpec {
    pub default: f64,
    pub ty: NumberType,
    pub gui: NumericGuiType,
    pub suffix: Option<SharedString>,
    /// Commit while the slider is dragged, so the effect shows before release
    pub live_preview: bool,
    /// `adapter_index`: picked from the system's graphics adapters when they can be listed
    pub graphics_adapter: bool,
}

pub struct Variant {
    pub item: ChoiceItem,
    pub content: Option<Node>,
}

/// Dropdown row: a choice variant or a graphics adapter.
#[derive(Clone)]
pub struct ChoiceItem {
    /// Variant name, or adapter index as text
    pub value: SharedString,
    pub title: SharedString,
}

impl SelectItem for ChoiceItem {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &SharedString {
        &self.value
    }
}

pub struct Entry {
    /// Field name, the key in the parent section's JSON object
    pub id: String,
    pub display: SharedString,
    pub help: Option<SharedString>,
    pub notice: Option<SharedString>,
    pub hidden: bool,
    pub steamvr_restart: bool,
    pub stream_restart: bool,
    pub real_time: bool,
    /// Lowercase display name, path, help and choice variants, matched by the search box
    pub haystack: String,
    pub node: Node,
}

pub fn path_key(path: &[PathSegment]) -> SharedString {
    let mut key = String::new();
    for segment in path {
        match segment {
            PathSegment::Name(name) => {
                if !key.is_empty() {
                    key.push('.');
                }
                key.push_str(name);
            }
            PathSegment::Index(index) => key.push_str(&format!("[{index}]")),
        }
    }

    key.into()
}

/// Path shown to users, without the implicit `session_settings.` root
pub fn display_path(key: &str) -> &str {
    key.strip_prefix("session_settings.").unwrap_or(key)
}

fn child_path(path: &[PathSegment], segments: &[PathSegment]) -> Vec<PathSegment> {
    let mut path = path.to_vec();
    path.extend_from_slice(segments);
    path
}

fn entry_display_name(id: &str, strings: &HashMap<String, String>) -> String {
    strings.get("display_name").cloned().unwrap_or_else(|| {
        let mut chars = id.chars();
        chars
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_default()
            + &chars.as_str().replace('_', " ")
    })
}

fn variant_display_name(id: &str, strings: &HashMap<String, String>) -> String {
    strings.get("display_name").cloned().unwrap_or_else(|| {
        let mut chars = id.chars();
        let mut name = chars.next().map(String::from).unwrap_or_default();
        for c in chars {
            let lower = c.to_ascii_lowercase();
            if lower != c {
                name.push(' ');
            }
            name.push(lower);
        }
        name
    })
}

impl Node {
    pub fn build(path: Vec<PathSegment>, schema: SchemaNode) -> Self {
        let key = path_key(&path);
        let kind = match schema {
            SchemaNode::Section {
                entries,
                gui_collapsible,
            } => NodeKind::Section {
                entries: entries
                    .into_iter()
                    .map(|entry| Entry::build(&path, entry))
                    .collect(),
                collapsible: gui_collapsible,
            },
            SchemaNode::Choice {
                default,
                variants,
                gui,
            } => {
                let variants = variants
                    .into_iter()
                    .map(|variant| Variant {
                        item: ChoiceItem {
                            value: variant.name.clone().into(),
                            title: variant_display_name(&variant.name, &variant.strings).into(),
                        },
                        content: variant.content.map(|content| {
                            Node::build(child_path(&path, &[variant.name.into()]), content)
                        }),
                    })
                    .collect::<Vec<_>>();
                let default_display = variants
                    .iter()
                    .find(|variant| variant.item.value == default)
                    .map_or_else(|| default.clone(), |variant| variant.item.title.to_string());

                NodeKind::Choice {
                    default: default.into(),
                    default_display: format!("\"{default_display}\"").into(),
                    variants,
                    gui: gui.unwrap_or(ChoiceControlType::Dropdown),
                }
            }
            SchemaNode::Optional {
                default_set,
                content,
            } => NodeKind::Optional {
                default_set,
                content: Box::new(Node::build(
                    child_path(&path, &["content".into()]),
                    *content,
                )),
            },
            SchemaNode::Switch {
                default_enabled,
                content,
            } => NodeKind::Switch {
                default_enabled,
                content: Box::new(Node::build(
                    child_path(&path, &["content".into()]),
                    *content,
                )),
            },
            SchemaNode::Boolean { default } => NodeKind::Boolean { default },
            SchemaNode::Number {
                default,
                ty,
                gui,
                suffix,
            } => NodeKind::Number(NumberSpec {
                default,
                ty,
                gui,
                suffix: suffix.map(Into::into),
                live_preview: false,
                graphics_adapter: matches!(
                    path.last(),
                    Some(PathSegment::Name(name)) if name == "adapter_index"
                ),
            }),
            SchemaNode::Text { default } => NodeKind::Text {
                default: default.into(),
            },
            SchemaNode::Array(elements) => NodeKind::Array(
                elements
                    .into_iter()
                    .enumerate()
                    .map(|(index, schema)| {
                        Node::build(child_path(&path, &["content".into(), index.into()]), schema)
                    })
                    .collect(),
            ),
            SchemaNode::Vector {
                default_element,
                default,
            } => NodeKind::Vector {
                default_element: *default_element,
                default,
                fixed: false,
            },
            SchemaNode::Dictionary {
                default_key,
                default_value,
                default,
            } => NodeKind::Dictionary {
                default_key,
                default_value: *default_value,
                default: default
                    .into_iter()
                    .map(|(key, value)| json::json!([key, value]))
                    .collect(),
            },
            _ => NodeKind::Unsupported,
        };

        Self { path, key, kind }
    }

    /// Text the reset button's tooltip shows as the default value
    pub fn default_label(&self) -> Option<SharedString> {
        Some(match &self.kind {
            NodeKind::Choice {
                default_display, ..
            } => default_display.clone(),
            NodeKind::Optional { default_set, .. } => {
                if *default_set { "Set" } else { "Default" }.into()
            }
            NodeKind::Switch {
                default_enabled: on,
                ..
            }
            | NodeKind::Boolean { default: on } => if *on { "ON" } else { "OFF" }.into(),
            NodeKind::Number(spec) => format!(
                "{}{}",
                format::format_number(spec.default, spec.ty),
                spec.suffix.as_deref().unwrap_or_default()
            )
            .into(),
            NodeKind::Text { default } => format!("\"{default}\"").into(),
            NodeKind::Vector { .. } | NodeKind::Dictionary { .. } => "default list".into(),
            NodeKind::Section { .. } | NodeKind::Array(_) | NodeKind::Unsupported => return None,
        })
    }
}

impl Entry {
    fn build(parent_path: &[PathSegment], entry: SchemaEntry<SchemaNode>) -> Self {
        let display = entry_display_name(&entry.name, &entry.strings);
        let help = entry.strings.get("help").cloned();
        let notice = entry.strings.get("notice").cloned();

        let mut node = Node::build(
            child_path(parent_path, &[entry.name.clone().into()]),
            entry.content,
        );
        if entry.flags.contains("live-preview")
            && let NodeKind::Number(spec) = &mut node.kind
        {
            spec.live_preview = true;
        }
        if entry.flags.contains("fixed-list")
            && let NodeKind::Vector { fixed, .. } = &mut node.kind
        {
            *fixed = true;
        }

        let mut haystack = format!(
            "{display}\n{}\n{}",
            display_path(&node.key),
            help.as_deref().unwrap_or_default()
        );
        if let NodeKind::Choice { variants, .. } = &node.kind {
            for variant in variants {
                haystack.push('\n');
                haystack.push_str(&variant.item.title);
                haystack.push('\n');
                haystack.push_str(&variant.item.value);
            }
        }

        Self {
            id: entry.name,
            display: display.into(),
            help: help.map(Into::into),
            notice: notice.map(Into::into),
            hidden: entry.flags.contains("hidden"),
            steamvr_restart: entry.flags.contains("steamvr-restart"),
            stream_restart: entry.flags.contains("stream-restart"),
            real_time: entry.flags.contains("real-time"),
            haystack: haystack.to_lowercase(),
            node,
        }
    }
}

/// Entries matching the search query, plus their ancestors.
pub struct SearchResults {
    /// Keys of the entries to show
    pub visible: HashSet<SharedString>,
    /// Keys of the entries that match themselves: their content is shown unfiltered
    pub matched: HashSet<SharedString>,
    /// Matching entries under each top level entry
    pub counts: Vec<usize>,
}

impl SearchResults {
    pub fn new(top_level: &[Entry], query: &str) -> Self {
        let mut results = Self {
            visible: HashSet::new(),
            matched: HashSet::new(),
            counts: vec![],
        };
        for entry in top_level {
            let mut count = 0;
            results.search_entry(entry, query, &mut count);
            results.counts.push(count);
        }

        results
    }

    pub fn total(&self) -> usize {
        self.counts.iter().sum()
    }

    fn search_entry(&mut self, entry: &Entry, query: &str, count: &mut usize) -> bool {
        if entry.hidden {
            return false;
        }

        let found = if entry.haystack.contains(query) {
            self.matched.insert(entry.node.key.clone());
            *count += 1;
            // Descendants still count, for the per-section totals
            self.search_node(&entry.node, query, count);
            true
        } else {
            self.search_node(&entry.node, query, count)
        };
        if found {
            self.visible.insert(entry.node.key.clone());
        }

        found
    }

    fn search_node(&mut self, node: &Node, query: &str, count: &mut usize) -> bool {
        let mut found = false;
        match &node.kind {
            NodeKind::Section { entries, .. } => {
                for entry in entries {
                    found |= self.search_entry(entry, query, count);
                }
            }
            NodeKind::Choice { variants, .. } => {
                for content in variants.iter().filter_map(|v| v.content.as_ref()) {
                    found |= self.search_node(content, query, count);
                }
            }
            NodeKind::Optional { content, .. } | NodeKind::Switch { content, .. } => {
                found |= self.search_node(content, query, count);
            }
            NodeKind::Array(elements) => {
                for element in elements {
                    found |= self.search_node(element, query, count);
                }
            }
            _ => (),
        }

        found
    }
}
