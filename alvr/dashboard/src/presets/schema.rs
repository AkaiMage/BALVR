use settings_schema::ChoiceControlType;
use std::collections::{HashMap, HashSet};

pub struct PresetModifier {
    /// Session-style path, starting with `session_settings`
    pub target_path: String,
    pub value: serde_json::Value,
}

pub struct HigherOrderChoiceOption {
    pub display_name: String,
    pub modifiers: Vec<PresetModifier>,
}

pub struct HigherOrderChoiceSchema {
    pub name: String,
    /// `help` and `notice`, like settings schema strings
    pub strings: HashMap<String, String>,
    /// `steamvr-restart` and `stream-restart`, like settings schema flags
    pub flags: HashSet<String>,
    pub options: Vec<HigherOrderChoiceOption>,
    pub default_option_display_name: String,
    pub gui: ChoiceControlType,
}
