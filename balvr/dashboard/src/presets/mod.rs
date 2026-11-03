//! Presets are named bundles of setting values. A preset is "selected" when the session holds
//! every value of one of its options.

mod builtin;
mod schema;

use balvr_common::debug;
use balvr_packets::{PathSegment, PathValuePair};
use schema::HigherOrderChoiceSchema;
use serde_json as json;
use settings_schema::ChoiceControlType;

const VR_VIDEO: &str = "session_settings.video";
const VR_AUDIO: &str = "session_settings.audio";
const DESKTOP_PICTURE: &str = "desktop_settings.picture";
const DESKTOP_AUDIO: &str = "desktop_settings.audio";

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PresetId {
    Resolution,
    Framerate,
    Encoder,
    Foveation,
    Codec,
    GameAudio,
    Microphone,
    HandTrackingInteraction,
    EyeFaceTracking,
    DesktopLayout,
    DesktopFramerate,
    DesktopCodec,
    DesktopEncoder,
    DesktopGameAudio,
    DesktopMicrophone,
}

impl PresetId {
    const ALL: [Self; 9] = [
        Self::Resolution,
        Self::Framerate,
        Self::Encoder,
        Self::Foveation,
        Self::Codec,
        Self::GameAudio,
        Self::Microphone,
        Self::HandTrackingInteraction,
        Self::EyeFaceTracking,
    ];

    pub const DESKTOP: [Self; 6] = [
        Self::DesktopLayout,
        Self::DesktopFramerate,
        Self::DesktopCodec,
        Self::DesktopEncoder,
        Self::DesktopGameAudio,
        Self::DesktopMicrophone,
    ];

    fn schema(self) -> HigherOrderChoiceSchema {
        match self {
            PresetId::Resolution => builtin::resolution_schema(),
            PresetId::Framerate => builtin::framerate_schema(VR_VIDEO),
            PresetId::Encoder => builtin::encoder_preset_schema(VR_VIDEO),
            PresetId::Foveation => builtin::foveation_preset_schema(),
            PresetId::Codec => {
                builtin::codec_preset_schema("session_settings.video.preferred_codec.variant")
            }
            PresetId::GameAudio => builtin::game_audio_schema(VR_AUDIO),
            PresetId::Microphone => builtin::microphone_schema(VR_AUDIO),
            PresetId::HandTrackingInteraction => builtin::hand_tracking_interaction_schema(),
            PresetId::EyeFaceTracking => builtin::eye_face_tracking_schema(),
            PresetId::DesktopLayout => builtin::desktop_layout_schema(),
            PresetId::DesktopFramerate => builtin::framerate_schema(DESKTOP_PICTURE),
            PresetId::DesktopCodec => {
                builtin::codec_preset_schema("desktop_settings.picture.codec.variant")
            }
            PresetId::DesktopEncoder => builtin::encoder_preset_schema(DESKTOP_PICTURE),
            PresetId::DesktopGameAudio => builtin::game_audio_schema(DESKTOP_AUDIO),
            PresetId::DesktopMicrophone => builtin::microphone_schema(DESKTOP_AUDIO),
        }
    }

    pub fn desktop(self) -> bool {
        Self::DESKTOP.contains(&self)
    }
}

pub struct PresetOption {
    pub display_name: String,
    modifiers: Vec<PathValuePair>,
}

pub struct Preset {
    pub id: PresetId,
    pub name: String,
    pub help: Option<String>,
    pub notice: Option<String>,
    pub requires_steamvr_restart: bool,
    pub requires_stream_restart: bool,
    /// Whether the options read best as a segmented button row or a dropdown
    pub gui: ChoiceControlType,
    pub options: Vec<PresetOption>,
    #[allow(dead_code)]
    pub default_option: usize,
}

impl Preset {
    pub fn new(id: PresetId) -> Self {
        let schema = id.schema();

        let options = schema
            .options
            .into_iter()
            .map(|option| PresetOption {
                display_name: option.display_name,
                modifiers: option
                    .modifiers
                    .into_iter()
                    .map(|modifier| PathValuePair {
                        path: balvr_packets::parse_path(&modifier.target_path)
                            .unwrap_or_else(|e| panic!("{}: {e}", modifier.target_path)),
                        value: modifier.value,
                    })
                    .collect(),
            })
            .collect::<Vec<_>>();

        let default_option = options
            .iter()
            .position(|option| option.display_name == schema.default_option_display_name)
            .expect("preset default must be one of its options");

        Self {
            id,
            name: schema.name,
            help: schema.strings.get("help").cloned(),
            notice: schema.strings.get("notice").cloned(),
            requires_steamvr_restart: schema.flags.contains("steamvr-restart"),
            requires_stream_restart: schema.flags.contains("stream-restart"),
            gui: schema.gui,
            options,
            default_option,
        }
    }

    /// Index of the first option whose values all match `session_settings`, the JSON of
    /// `SessionConfig::session_settings`. None when the session was customized past the presets.
    pub fn selected(&self, session_settings: &json::Value) -> Option<usize> {
        self.options.iter().position(|option| {
            option.modifiers.iter().all(|modifier| {
                // The first segment is "session_settings", which `session_settings` already is
                let mut value = session_settings;
                for segment in modifier.path.get(1..).unwrap_or_default() {
                    let next = match segment {
                        PathSegment::Name(name) => value.get(name),
                        PathSegment::Index(index) => value.get(index),
                    };
                    let Some(next) = next else {
                        debug!(
                            "Preset modifier targets \"{}\", which is not in the current session",
                            balvr_packets::path_to_string(&modifier.path)
                        );
                        return false;
                    };
                    value = next;
                }

                json_values_eq(value, &modifier.value)
            })
        })
    }

    /// Session values to send with `ServerRequest::SetSessionValues` to select `option`.
    pub fn apply(&self, option: usize) -> Vec<PathValuePair> {
        self.options[option].modifiers.clone()
    }
}

/// Compares JSON values, treating floats within f32 precision as equal: the session stores f32
/// settings, so a preset's f64 literal rarely round-trips exactly.
pub fn json_values_eq(a: &json::Value, b: &json::Value) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    // Presets address settings by string path, so a renamed setting breaks them silently. Every
    // option must target existing settings and read back as selected once applied.
    #[test]
    fn every_preset_option_targets_existing_settings_and_reads_back_selected() {
        check_presets(
            &PresetId::ALL,
            &json::to_value(balvr_session::session_settings_default()).unwrap(),
        );
        check_presets(
            &PresetId::DESKTOP,
            &json::to_value(balvr_session::desktop_settings_default()).unwrap(),
        );
    }

    fn check_presets(ids: &[PresetId], default_json: &json::Value) {
        for id in ids {
            let preset = Preset::new(*id);
            for (index, option) in preset.options.iter().enumerate() {
                let mut session_json = default_json.clone();
                for modifier in &option.modifiers {
                    let mut value = &mut session_json;
                    for segment in &modifier.path[1..] {
                        value = match segment {
                            PathSegment::Name(name) => value.get_mut(name),
                            PathSegment::Index(index) => value.get_mut(index),
                        }
                        .unwrap_or_else(|| {
                            panic!(
                                "{}/{}: {} is not a setting",
                                preset.name,
                                option.display_name,
                                balvr_packets::path_to_string(&modifier.path)
                            )
                        });
                    }
                    *value = modifier.value.clone();
                }

                assert_eq!(
                    preset.selected(&session_json),
                    Some(index),
                    "{}/{}",
                    preset.name,
                    option.display_name
                );
            }
        }
    }
}
