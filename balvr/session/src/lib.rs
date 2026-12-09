mod settings;

pub use settings::*;
pub use settings_schema;

use balvr_common::{
    BALVR_VERSION, ConnectionState, ToAny,
    anyhow::{Result, bail},
    semver::Version,
};
use serde::{Deserialize, Serialize};
use serde_json as json;
use settings_schema::{NumberType, SchemaNode};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

// SessionSettings is similar to Settings but it contains every branch, even unused ones. This is
// the settings representation that the UI uses.
pub type SessionSettings = settings::SettingsDefault;

// Stores client-negotiated streaming parameters that are needed by C++ before
// InitializeStreaming() is called (HMD device registration). Settings-derived fields are read
// directly from the settings section of session.json and do not need to be duplicated here.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct SteamvrHmdInitConfig {
    pub eye_resolution_width: u32,
    pub eye_resolution_height: u32,
    pub target_eye_resolution_width: u32,
    pub target_eye_resolution_height: u32,
    pub refresh_rate: u32,
    /// The refresh rates the last connected client supports, for the SteamVR refresh rate picker
    /// before any client connects. Empty until a client has connected.
    #[serde(default)]
    pub refresh_rates: Vec<f32>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClientConnectionConfig {
    pub display_name: String,
    pub current_ip: Option<IpAddr>,
    pub manual_ips: HashSet<IpAddr>,
    pub trusted: bool,
    pub connection_state: ConnectionState,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SessionConfig {
    pub server_version: Version,
    // The hashmap key is the hostname
    pub client_connections: HashMap<String, ClientConnectionConfig>,
    pub session_settings: SessionSettings,
    pub restart_settings_hash: u64,
    /// Encoder and picture settings. A change rebuilds the encoder and may reconnect the headset.
    /// It does not restart SteamVR. Missing from older session files, which then apply the current
    /// settings on the next connection.
    #[serde(default)]
    pub stream_settings_hash: u64,
    /// The part of the stream settings the decoder was set up for. A change reconnects the headset
    /// so it can negotiate the new picture. Missing from older session files.
    #[serde(default)]
    pub bitstream_contract_hash: u64,
    /// mDNS hostname used when the cable is unplugged. `client.wireless` until the headset
    /// announces itself. Missing from older session files.
    #[serde(default)]
    pub wired_fallback_hostname: Option<String>,
    pub steamvr_hmd_init_config: SteamvrHmdInitConfig,
    /// Picture and audio for the desktop streamer. Missing from older session files, which get
    /// the desktop defaults.
    #[serde(default = "settings::desktop_settings_default")]
    pub desktop_settings: settings::DesktopSettingsDefault,
    /// Whether body tracking was turned on once. It used to default to off, so Pico motion
    /// trackers needed setup. Missing from those session files. Turning it off later sticks.
    #[serde(default)]
    pub body_tracking_turned_on: bool,
}

pub const WIRED_CLIENT_HOSTNAME: &str = "client.wired";

pub fn default_client_connections() -> HashMap<String, ClientConnectionConfig> {
    HashMap::from([(
        WIRED_CLIENT_HOSTNAME.to_owned(),
        ClientConnectionConfig {
            display_name: "Unknown".into(),
            current_ip: None,
            manual_ips: HashSet::new(),
            trusted: true,
            connection_state: ConnectionState::Disconnected,
        },
    )])
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            server_version: BALVR_VERSION.clone(),
            client_connections: default_client_connections(),
            session_settings: settings::session_settings_default(),
            restart_settings_hash: 0,
            stream_settings_hash: 0,
            bitstream_contract_hash: 0,
            wired_fallback_hostname: None,
            steamvr_hmd_init_config: SteamvrHmdInitConfig {
                // avoid realistic resolutions, as on first start, on Linux, it
                // could trigger direct mode on an existing monitor
                eye_resolution_width: 800,
                eye_resolution_height: 900,
                target_eye_resolution_width: 800,
                target_eye_resolution_height: 900,
                refresh_rate: 60,
                refresh_rates: Vec::new(),
            },
            desktop_settings: settings::desktop_settings_default(),
            body_tracking_turned_on: false,
        }
    }
}

impl SessionConfig {
    /// Turns body tracking on the first time this session is loaded, so motion trackers paired in
    /// the headset work without setup. Returns whether the session changed.
    pub fn turn_on_body_tracking_once(&mut self) -> bool {
        if self.body_tracking_turned_on {
            return false;
        }

        self.session_settings.headset.body_tracking.enabled = true;
        self.body_tracking_turned_on = true;

        true
    }

    // If json_value is not a valid representation of SessionConfig (because of version upgrade),
    // use some fuzzy logic to extrapolate as much information as possible.
    // Since SessionConfig cannot have a schema (because SessionSettings would need to also have a
    // schema, but it is generated out of our control), we only do basic name checking on fields and
    // deserialization will fail if the type of values does not match. Because of this,
    // `session_settings` must be handled separately to do a better job of retrieving data using the
    // settings schema.
    pub fn merge_from_json(&mut self, json_value: &json::Value) -> Result<()> {
        const SESSION_SETTINGS_STR: &str = "session_settings";
        const DESKTOP_SETTINGS_STR: &str = "desktop_settings";

        if let Ok(session_desc) = json::from_value::<SessionConfig>(json_value.clone()) {
            *self = session_desc;
            return Ok(());
        }

        // Note: unwrap is safe because current session is expected to serialize correctly
        let old_session_json = json::to_value(self.clone()).unwrap();
        let old_session_fields = old_session_json.as_object().unwrap();

        let maybe_session_settings_json =
            json_value
                .get(SESSION_SETTINGS_STR)
                .map(|new_session_settings_json| {
                    let mut settings_json = extrapolate_session_settings_from_session_settings(
                        &old_session_fields[SESSION_SETTINGS_STR],
                        new_session_settings_json,
                        &Settings::schema(settings::session_settings_default()),
                    );
                    carry_moved_eye_tracking_settings(
                        new_session_settings_json,
                        &mut settings_json,
                    );
                    carry_moved_social_presence_settings(
                        new_session_settings_json,
                        &mut settings_json,
                    );
                    settings_json
                });
        let maybe_desktop_settings = json_value
            .get(DESKTOP_SETTINGS_STR)
            .map(|new_desktop_settings_json| {
                extrapolate_session_settings_from_session_settings(
                    &old_session_fields[DESKTOP_SETTINGS_STR],
                    new_desktop_settings_json,
                    &DesktopSettings::schema(settings::desktop_settings_default()),
                )
            })
            .and_then(|json| json::from_value::<settings::DesktopSettingsDefault>(json).ok());

        let new_fields = old_session_fields
            .iter()
            .map(|(name, json_field_value)| {
                let new_json_field_value = if name == SESSION_SETTINGS_STR {
                    json::to_value(settings::session_settings_default()).unwrap()
                } else if name == DESKTOP_SETTINGS_STR {
                    json_field_value.clone()
                } else {
                    json_value.get(name).unwrap_or(json_field_value).clone()
                };
                (name.clone(), new_json_field_value)
            })
            .collect();
        // Failure to extrapolate other session_desc fields is not notified.
        let mut session_desc_mut =
            json::from_value::<SessionConfig>(json::Value::Object(new_fields)).unwrap_or_default();
        if let Some(desktop_settings) = maybe_desktop_settings {
            session_desc_mut.desktop_settings = desktop_settings;
        }

        match maybe_session_settings_json
            .to_any()
            .and_then(|s| serde_json::from_value::<SessionSettings>(s).map_err(|e| e.into()))
        {
            Ok(session_settings) => {
                session_desc_mut.session_settings = session_settings;
                *self = session_desc_mut;
                Ok(())
            }
            Err(e) => {
                *self = session_desc_mut;

                bail!("Error while deserializing extrapolated session settings: {e}")
            }
        }
    }

    pub fn to_settings(&self) -> Settings {
        let session_settings_json = json::to_value(&self.session_settings).unwrap();
        let schema = Settings::schema(settings::session_settings_default());

        json::from_value::<Settings>(json_session_settings_to_settings(
            &session_settings_json,
            &schema,
        ))
        // Both sides derive from the same schema, so this only fails on a schema bug
        .expect("Session settings must convert to settings")
    }

    pub fn to_desktop_settings(&self) -> DesktopSettings {
        let json = json::to_value(&self.desktop_settings).unwrap();
        let schema = DesktopSettings::schema(settings::desktop_settings_default());

        json::from_value::<DesktopSettings>(json_session_settings_to_settings(&json, &schema))
            .expect("Desktop session settings must convert to desktop settings")
    }
}

// Eye tracking settings used to live under face tracking, so turning face tracking off turned
// them off too. "SteamVR eye gaze" became "Eye gaze for games" when BALVR's OpenXR runtime got
// the gaze as well. A session saved before either change keeps its choices.
fn carry_moved_eye_tracking_settings(saved: &json::Value, settings: &mut json::Value) {
    let headset = &saved["headset"];
    let eye_tracking = &mut settings["headset"]["eye_tracking"];
    let saved_eye_tracking = &headset["eye_tracking"];
    if !saved_eye_tracking.is_null() {
        let renamed = &saved_eye_tracking["steamvr_eye_gaze"];
        if saved_eye_tracking["game_eye_gaze"].is_null() && renamed.is_boolean() {
            eye_tracking["game_eye_gaze"] = renamed.clone();
        }
        return;
    }
    let face_tracking = &headset["face_tracking"]["content"];
    for (saved_value, name) in [
        (
            &face_tracking["sink"]["eye_tracked_foveated_encoding"],
            "foveated_encoding",
        ),
        (&face_tracking["sink"]["steamvr_eye_gaze"], "game_eye_gaze"),
    ] {
        if saved_value.is_boolean() {
            eye_tracking[name] = saved_value.clone();
        }
    }
    let osc_override = &face_tracking["eye_tracking_osc_override"];
    if osc_override["enabled"].is_boolean() && osc_override["content"]["port"].is_u64() {
        eye_tracking["osc_override"] = osc_override.clone();
    }
}

// Social presence moved out of face tracking, where face tracking off also turned it off. A
// session from before the move keeps sending exactly when it did.
fn carry_moved_social_presence_settings(saved: &json::Value, settings: &mut json::Value) {
    let headset = &saved["headset"];
    if !headset["social_presence"].is_null() {
        return;
    }
    let face_tracking = &headset["face_tracking"];
    let saved_sink = &face_tracking["content"]["sink"]["social_presence"];
    let content = &saved_sink["content"];
    let (Some(face_enabled), Some(sink_enabled)) = (
        face_tracking["enabled"].as_bool(),
        saved_sink["enabled"].as_bool(),
    ) else {
        return;
    };
    if !matches!(
        content["variant"].as_str(),
        Some("VrchatOsc" | "VrcFaceTracking")
    ) || content["VrchatOsc"]["port"]
        .as_u64()
        .is_none_or(|port| port > u16::MAX as u64)
    {
        return;
    }
    settings["headset"]["social_presence"] = json::json!({
        "enabled": face_enabled && sink_enabled,
        "content": content,
    });
}

// Current data extrapolation strategy: match both field name and value type exactly.
// Integer bounds are not validated, if they do not match the schema, deserialization will fail and
// all data is lost.
// Future strategies: check if value respects schema constraints, fuzzy field name matching, accept
// integer to float and float to integer, tree traversal.
fn extrapolate_session_settings_from_session_settings(
    old_session_settings: &json::Value,
    new_session_settings: &json::Value,
    schema: &SchemaNode,
) -> json::Value {
    match schema {
        SchemaNode::Section {
            entries,
            gui_collapsible,
        } => json::Value::Object({
            let mut entries: json::Map<String, json::Value> = entries
                .iter()
                .map(|named_entry| {
                    let value_json = extrapolate_session_settings_from_session_settings(
                        &old_session_settings[&named_entry.name],
                        &new_session_settings[&named_entry.name],
                        &named_entry.content,
                    );
                    (named_entry.name.clone(), value_json)
                })
                .collect();

            if *gui_collapsible {
                let collapsed_json = if new_session_settings["gui_collapsed"].is_boolean() {
                    new_session_settings["gui_collapsed"].clone()
                } else {
                    old_session_settings["gui_collapsed"].clone()
                };
                entries.insert("gui_collapsed".into(), collapsed_json);
            }

            entries
        }),

        SchemaNode::Choice { variants, .. } => {
            let variant_json = json::from_value(new_session_settings["variant"].clone())
                .ok()
                .filter(|variant_str| {
                    variants
                        .iter()
                        .any(|named_entry| *variant_str == named_entry.name)
                })
                .map_or_else(
                    || old_session_settings["variant"].clone(),
                    json::Value::String,
                );

            let mut fields: json::Map<_, _> = variants
                .iter()
                .filter_map(|named_entry| {
                    named_entry.content.as_ref().map(|data_schema| {
                        let value_json = extrapolate_session_settings_from_session_settings(
                            &old_session_settings[&named_entry.name],
                            &new_session_settings[&named_entry.name],
                            data_schema,
                        );
                        (named_entry.name.clone(), value_json)
                    })
                })
                .collect();
            fields.insert("variant".into(), variant_json);

            json::Value::Object(fields)
        }

        SchemaNode::Optional { content, .. } => {
            let set_value = new_session_settings["set"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["set"].as_bool().unwrap());

            let content_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["content"],
                &new_session_settings["content"],
                content,
            );

            json::json!({
                "set": set_value,
                "content": content_json
            })
        }

        SchemaNode::Switch { content, .. } => {
            let enabled = new_session_settings["enabled"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["enabled"].as_bool().unwrap());

            let content_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["content"],
                &new_session_settings["content"],
                content,
            );

            json::json!({
                "enabled": enabled,
                "content": content_json
            })
        }

        SchemaNode::Boolean { .. } => {
            if new_session_settings.is_boolean() {
                new_session_settings.clone()
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Number { ty, .. } => {
            if let Some(value) = new_session_settings.as_f64() {
                match ty {
                    NumberType::UnsignedInteger if value >= 0.0 => json::Value::from(value as u64),
                    NumberType::UnsignedInteger => old_session_settings.clone(),
                    NumberType::SignedInteger => json::Value::from(value as i64),
                    NumberType::Float => new_session_settings.clone(),
                }
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Text { .. } => {
            if new_session_settings.is_string() {
                new_session_settings.clone()
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Array(array_schema) => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let array_vec = array_schema
                .iter()
                .enumerate()
                .map(|(idx, schema)| {
                    extrapolate_session_settings_from_session_settings(
                        &old_session_settings["content"][idx],
                        &new_session_settings["content"][idx],
                        schema,
                    )
                })
                .collect::<Vec<_>>();

            json::json!({
                "gui_collapsed": gui_collapsed,
                "content": array_vec
            })
        }

        SchemaNode::Vector {
            default_element, ..
        } => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let element_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["element"],
                &new_session_settings["element"],
                default_element,
            );

            let content_json =
                json::from_value::<Vec<json::Value>>(new_session_settings["content"].clone())
                    .ok()
                    .map(|vec| {
                        vec.iter()
                            .enumerate()
                            .map(|(idx, new_element)| {
                                extrapolate_session_settings_from_session_settings(
                                    &old_session_settings["content"]
                                        .get(idx)
                                        .cloned()
                                        .unwrap_or_else(|| element_json.clone()),
                                    new_element,
                                    default_element,
                                )
                            })
                            .collect()
                    })
                    .map_or_else(
                        || old_session_settings["content"].clone(),
                        json::Value::Array,
                    );

            json::json!({
                "gui_collapsed": gui_collapsed,
                "element": element_json,
                "content": content_json
            })
        }

        SchemaNode::Dictionary { default_value, .. } => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let key_str = new_session_settings["key"]
                .as_str()
                .unwrap_or_else(|| old_session_settings["key"].as_str().unwrap());

            let value_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["value"],
                &new_session_settings["value"],
                default_value,
            );

            let content_json = json::from_value::<HashMap<String, json::Value>>(
                new_session_settings["content"].clone(),
            )
            .ok()
            .map(|map| {
                map.iter()
                    .map(|(key, new_value)| {
                        let value = extrapolate_session_settings_from_session_settings(
                            &old_session_settings["content"]
                                .get(key)
                                .cloned()
                                .unwrap_or_else(|| value_json.clone()),
                            new_value,
                            default_value,
                        );
                        (key, value)
                    })
                    .map(|(key, value)| {
                        json::Value::Array(vec![json::Value::String(key.clone()), value])
                    })
                    .collect()
            })
            .map_or_else(
                || old_session_settings["content"].clone(),
                json::Value::Array,
            );

            json::json!({
                "gui_collapsed": gui_collapsed,
                "key": key_str,
                "value": value_json,
                "content": content_json
            })
        }
        _ => unreachable!(),
    }
}

// session_settings does not get validated here, it must be already valid
fn json_session_settings_to_settings(
    session_settings: &json::Value,
    schema: &SchemaNode,
) -> json::Value {
    match schema {
        SchemaNode::Section { entries, .. } => json::Value::Object(
            entries
                .iter()
                .map(|named_entry| {
                    (
                        named_entry.name.clone(),
                        json_session_settings_to_settings(
                            &session_settings[&named_entry.name],
                            &named_entry.content,
                        ),
                    )
                })
                .collect(),
        ),

        SchemaNode::Choice { variants, .. } => {
            let variant = session_settings["variant"].as_str().unwrap();
            let maybe_content = variants
                .iter()
                .find(|named_entry| named_entry.name == variant)
                .and_then(|named_entry| named_entry.content.as_ref())
                .map(|data_schema| {
                    json_session_settings_to_settings(&session_settings[variant], data_schema)
                });
            if let Some(content) = maybe_content {
                json::json!({ variant: content })
            } else {
                json::Value::String(variant.to_owned())
            }
        }

        SchemaNode::Optional { content, .. } => {
            if session_settings["set"].as_bool().unwrap() {
                json_session_settings_to_settings(&session_settings["content"], content)
            } else {
                json::Value::Null
            }
        }

        SchemaNode::Switch { content, .. } => {
            if session_settings["enabled"].as_bool().unwrap() {
                let content =
                    json_session_settings_to_settings(&session_settings["content"], content);

                json::json!({ "Enabled": content })
            } else {
                json::Value::String("Disabled".into())
            }
        }

        SchemaNode::Boolean { .. } | SchemaNode::Number { .. } | SchemaNode::Text { .. } => {
            session_settings.clone()
        }

        SchemaNode::Array(array_schema) => json::Value::Array(
            array_schema
                .iter()
                .enumerate()
                .map(|(idx, element_schema)| {
                    json_session_settings_to_settings(
                        &session_settings["content"][idx],
                        element_schema,
                    )
                })
                .collect(),
        ),

        SchemaNode::Vector {
            default_element, ..
        } => json::to_value(
            session_settings["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|element_json| {
                    json_session_settings_to_settings(element_json, default_element)
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),

        SchemaNode::Dictionary { default_value, .. } => json::to_value(
            json::from_value::<Vec<(String, json::Value)>>(session_settings["content"].clone())
                .unwrap()
                .into_iter()
                .map(|(key, value_json)| {
                    (
                        key,
                        json_session_settings_to_settings(&value_json, default_value),
                    )
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema_help(schema: &SchemaNode, path: &[&str]) -> String {
        let mut node = schema;
        for (index, name) in path.iter().enumerate() {
            let SchemaNode::Section { entries, .. } = node else {
                panic!("expected a section while looking for {name}");
            };
            let entry = entries
                .iter()
                .find(|entry| entry.name == *name)
                .unwrap_or_else(|| panic!("schema has no entry {name}"));
            if index + 1 == path.len() {
                return entry.strings.get("help").cloned().unwrap_or_default();
            }
            node = &entry.content;
        }
        unreachable!("performance switch path is not empty")
    }

    #[test]
    fn performance_switch_help_does_not_require_client_restart() {
        let schema = Settings::schema(session_settings_default());
        for switch in ["cpu", "gpu"] {
            let help = schema_help(&schema, &["headset", "performance_level", switch]);
            assert!(
                !help.contains("client needs to be restarted"),
                "{switch} help still tells the user to restart the client: {help}"
            );
            assert!(!help.is_empty(), "{switch} help is missing");
        }
    }

    #[test]
    fn test_manual_session_to_settings() {
        let default = session_settings_default();
        let settings_schema = json::to_value(&default).unwrap();
        let schema = Settings::schema(default);

        let _settings = json::from_value::<Settings>(json_session_settings_to_settings(
            &settings_schema,
            &schema,
        ))
        .err();
    }

    #[test]
    fn test_session_to_settings() {
        let _settings = SessionConfig::default().to_settings();
    }

    #[test]
    fn test_session_extrapolation_trivial() {
        SessionConfig::default()
            .merge_from_json(&json::to_value(SessionConfig::default()).unwrap())
            .unwrap();
    }

    #[test]
    fn body_tracking_turns_on_once_for_old_sessions() {
        let mut old = json::to_value(SessionConfig::default()).unwrap();
        old.as_object_mut()
            .unwrap()
            .remove("body_tracking_turned_on");
        old["session_settings"]["headset"]["body_tracking"]["enabled"] = false.into();

        let mut session = json::from_value::<SessionConfig>(old).unwrap();
        assert!(session.turn_on_body_tracking_once());
        assert!(session.session_settings.headset.body_tracking.enabled);

        // Turned off after that, it stays off across saves.
        session.session_settings.headset.body_tracking.enabled = false;
        let mut saved =
            json::from_value::<SessionConfig>(json::to_value(&session).unwrap()).unwrap();
        assert!(!saved.turn_on_body_tracking_once());
        assert!(!saved.session_settings.headset.body_tracking.enabled);
    }

    #[test]
    fn eye_tracking_settings_move_out_of_face_tracking() {
        let mut old = json::to_value(SessionConfig::default()).unwrap();
        let headset = &mut old["session_settings"]["headset"];
        headset.as_object_mut().unwrap().remove("eye_tracking");
        let face_tracking = &mut headset["face_tracking"]["content"];
        face_tracking["sink"]["eye_tracked_foveated_encoding"] = false.into();
        face_tracking["sink"]["steamvr_eye_gaze"] = false.into();
        face_tracking["eye_tracking_osc_override"] =
            json::json!({ "enabled": true, "content": { "port": 1234 } });

        let mut session = SessionConfig::default();
        session.merge_from_json(&old).unwrap();
        let eye_tracking = session.to_settings().headset.eye_tracking;
        assert!(!eye_tracking.foveated_encoding);
        assert!(!eye_tracking.game_eye_gaze);
        assert_eq!(
            eye_tracking.osc_override.as_option().map(|osc| osc.port),
            Some(1234)
        );
    }

    #[test]
    fn steamvr_eye_gaze_becomes_eye_gaze_for_games() {
        let mut old = json::to_value(SessionConfig::default()).unwrap();
        let eye_tracking = &mut old["session_settings"]["headset"]["eye_tracking"];
        let eye_tracking = eye_tracking.as_object_mut().unwrap();
        eye_tracking.remove("game_eye_gaze");
        eye_tracking.insert("steamvr_eye_gaze".into(), false.into());

        let mut session = SessionConfig::default();
        session.merge_from_json(&old).unwrap();
        assert!(!session.to_settings().headset.eye_tracking.game_eye_gaze);
    }

    #[test]
    fn social_presence_moves_out_of_face_tracking() {
        let saved = |face_enabled: bool| {
            let mut old = json::to_value(SessionConfig::default()).unwrap();
            let headset = &mut old["session_settings"]["headset"];
            headset.as_object_mut().unwrap().remove("social_presence");
            headset["face_tracking"]["enabled"] = face_enabled.into();
            headset["face_tracking"]["content"]["sink"] = json::json!({
                "social_presence": {
                    "enabled": true,
                    "content": { "VrchatOsc": { "port": 9001 }, "variant": "VrcFaceTracking" },
                },
            });
            let mut session = SessionConfig::default();
            session.merge_from_json(&old).unwrap();
            session.to_settings().headset.social_presence
        };

        assert!(matches!(
            saved(true).into_option(),
            Some(settings::SocialPresenceSinkConfig::VrcFaceTracking)
        ));
        // Face tracking off used to stop the output too.
        assert!(!saved(false).enabled());
    }

    #[test]
    fn test_session_extrapolation_diff() {
        let input_json_string = r#"{
            "session_settings": {
              "fjdshfks": false,
              "video": {
                "preferred_fps": 60.0
              },
              "headset": {
                "gui_collapsed": false,
                "controllers": {
                  "enabled": false
                }
              }
            }
          }"#;

        let mut session = SessionConfig::default();
        session
            .merge_from_json(&json::from_str(input_json_string).unwrap())
            .unwrap();

        let settings = session.to_settings();

        assert_eq!(settings.video.preferred_fps, 60.0);
        assert!(settings.headset.controllers.as_option().is_none());

        // VR edits never reach the desktop session.
        let desktop = session.to_desktop_settings();
        assert_eq!(desktop.picture.preferred_fps, 90.0);
        assert_eq!(
            desktop.picture.layout,
            DesktopStreamLayout::Shared {
                width: 2560,
                height: 1440
            }
        );
    }

    #[test]
    fn desktop_settings_extrapolate_from_older_shape() {
        let input_json_string = r#"{
            "session_settings": {},
            "desktop_settings": {
              "picture": { "preferred_fps": 72.0 },
              "panels": { "content": [] }
            }
          }"#;

        let mut session = SessionConfig::default();
        session
            .merge_from_json(&json::from_str(input_json_string).unwrap())
            .unwrap();

        let desktop = session.to_desktop_settings();
        assert_eq!(desktop.picture.preferred_fps, 72.0);
        assert!(desktop.picture.antialiasing);
    }

    #[test]
    fn session_without_wifi_values_keeps_usb_values_and_gets_wifi_defaults() {
        // A session saved before the Wi-Fi section existed: its values stay the USB ones.
        let input_json_string = r#"{
            "session_settings": {
              "video": {
                "preferred_fps": 72.0,
                "bitrate": { "mode": { "ConstantMbps": 800, "variant": "ConstantMbps" } }
              }
            },
            "desktop_settings": {
              "picture": { "preferred_fps": 60.0 }
            }
          }"#;

        let mut session = SessionConfig::default();
        session
            .merge_from_json(&json::from_str(input_json_string).unwrap())
            .unwrap();

        let usb = session.to_settings().for_link(StreamLink::Usb);
        assert_eq!(usb.video.preferred_fps, 72.0);
        assert!(matches!(
            usb.video.bitrate.mode,
            BitrateMode::ConstantMbps(800)
        ));
        assert!(usb.video.foveal_chroma_inset.enabled());

        let wifi = session.to_settings().for_link(StreamLink::Wifi);
        assert_eq!(wifi.video.preferred_fps, 90.0);
        assert!(matches!(
            wifi.video.bitrate.mode,
            BitrateMode::Adaptive { .. }
        ));
        assert!(!wifi.video.foveal_chroma_inset.enabled());

        let desktop_usb = session.to_desktop_settings().for_link(StreamLink::Usb);
        let desktop_wifi = session.to_desktop_settings().for_link(StreamLink::Wifi);
        assert_eq!(desktop_usb.picture.preferred_fps, 60.0);
        assert_eq!(desktop_wifi.picture.preferred_fps, 90.0);

        let default_usb = SessionConfig::default()
            .to_settings()
            .for_link(StreamLink::Usb);
        let default_wifi = SessionConfig::default()
            .to_settings()
            .for_link(StreamLink::Wifi);
        let settings_schema::Switch::Enabled(usb_audio) = default_usb.audio.game_audio else {
            panic!("expected USB game audio enabled by default");
        };
        let settings_schema::Switch::Enabled(wifi_audio) = default_wifi.audio.game_audio else {
            panic!("expected Wi-Fi game audio enabled by default");
        };
        assert_eq!(usb_audio.buffering.average_buffering_ms, 20);
        assert_eq!(usb_audio.buffering.batch_ms, 5);
        assert_eq!(wifi_audio.buffering.average_buffering_ms, 50);
        assert_eq!(wifi_audio.buffering.batch_ms, 10);
    }

    #[test]
    fn default_session_enables_wired_connection() {
        let default = SessionConfig::default();
        let wired = default
            .client_connections
            .get(WIRED_CLIENT_HOSTNAME)
            .expect("wired client should be present by default");
        assert!(wired.trusted);
        assert_eq!(wired.connection_state, ConnectionState::Disconnected);

        let mut disabled = SessionConfig::default();
        disabled.client_connections.clear();
        let disabled_json = json::to_value(&disabled).unwrap();
        let mut loaded = SessionConfig::default();
        loaded.merge_from_json(&disabled_json).unwrap();
        assert!(
            !loaded
                .client_connections
                .contains_key(WIRED_CLIENT_HOSTNAME)
        );
    }
}
