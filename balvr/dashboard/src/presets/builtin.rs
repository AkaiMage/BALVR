use super::schema::{HigherOrderChoiceOption, HigherOrderChoiceSchema, PresetModifier};
use settings_schema::ChoiceControlType;
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

fn string_modifier(target_path: &str, value: &str) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        value: serde_json::Value::String(value.into()),
    }
}
fn num_modifier(target_path: &str, value: &str) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        value: serde_json::Value::Number(serde_json::Number::from_str(value).unwrap()),
    }
}
fn bool_modifier(target_path: &str, value: bool) -> PresetModifier {
    PresetModifier {
        target_path: target_path.into(),
        value: serde_json::Value::Bool(value),
    }
}

pub fn resolution_schema() -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Resolution".into(),
        strings: [(
            "help".into(),
            "Choosing too high resolution (commonly 'Extreme (width: 6016)') may result in high latency or black screen. A headset clamps anything above its maximum view; the Pico 4's is High.".into(),
        )]
        .into_iter()
        .collect(),
        flags: ["steamvr-restart".into()].into_iter().collect(),
        // Each label is the side-by-side encoded width. The value is the per-eye width.
        // Height follows that width. Every size is a multiple of 64, so AMF's encoded
        // frame (both eyes wide, one eye tall) stays on a 64-pixel grid.
        // Medium was 2144/4288, High 2592/5184, Extreme 3040/6080.
        options: [
            ("Very Low (width: 3072)", "1536"),
            ("Low (width: 3712)", "1856"),
            ("Medium (width: 4224)", "2112"),
            ("High (width: 5120)", "2560"),
            ("Ultra (width: 5632)", "2816"),
            ("Extreme (width: 6016)", "3008"),
        ]
        .into_iter()
        .map(|(key, value)| HigherOrderChoiceOption { display_name: key.into(), modifiers: [
            string_modifier(
                "session_settings.video.transcoding_view_resolution.variant",
                "Absolute",
            ),
            num_modifier(
                "session_settings.video.transcoding_view_resolution.Absolute.width",
                value,
            ),
            bool_modifier(
                "session_settings.video.transcoding_view_resolution.Absolute.height.set",
                false,
            ),
            string_modifier(
                "session_settings.video.emulated_headset_view_resolution.variant",
                "Absolute",
            ),
            num_modifier(
                "session_settings.video.emulated_headset_view_resolution.Absolute.width",
                value,
            ),
            bool_modifier(
                "session_settings.video.emulated_headset_view_resolution.Absolute.height.set",
                false,
            ),
        ]
        .into_iter()
        .collect() })
        .collect(),
        default_option_display_name: "High (width: 5120)".into(),
        gui: ChoiceControlType::Dropdown,
    }
}

pub fn desktop_layout_schema() -> HigherOrderChoiceSchema {
    const PREFIX: &str = "desktop_settings.picture.layout";
    let shared = [("1080p", "1920", "1080"), ("1440p", "2560", "1440"), ("4K", "3840", "2160")]
        .into_iter()
        .map(|(name, width, height)| HigherOrderChoiceOption {
            display_name: name.into(),
            modifiers: [
                string_modifier(&format!("{PREFIX}.variant"), "Shared"),
                num_modifier(&format!("{PREFIX}.Shared.width"), width),
                num_modifier(&format!("{PREFIX}.Shared.height"), height),
            ]
            .into_iter()
            .collect(),
        });
    let per_source = HigherOrderChoiceOption {
        display_name: "One per source".into(),
        modifiers: [
            string_modifier(&format!("{PREFIX}.variant"), "PerSource"),
            num_modifier(&format!("{PREFIX}.PerSource.long_side"), "2560"),
        ]
        .into_iter()
        .collect(),
    };
    HigherOrderChoiceSchema {
        name: "Layout".into(),
        strings: [(
            "help".into(),
            "A fixed size fills one picture when a single source is shown. Each further source \
             gets its own picture at that long side. One per source always encodes each source \
             as its own picture, 2560 pixels on its long side, at the source's own shape."
                .into(),
        )]
        .into_iter()
        .collect(),
        flags: ["stream-restart".into()].into_iter().collect(),
        options: shared.chain([per_source]).collect(),
        default_option_display_name: "1440p".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

/// `video` is the settings section holding `preferred_fps`.
pub fn framerate_schema(video: &str) -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Preferred framerate".into(),
        strings: HashMap::new(),
        flags: HashSet::new(),
        options: [60, 72, 80, 90, 100, 120, 144, 180, 200, 240]
            .into_iter()
            .map(|framerate| HigherOrderChoiceOption {
                display_name: format!("{framerate}Hz"),
                modifiers: [num_modifier(
                    &format!("{video}.preferred_fps"),
                    &format!("{:?}", framerate as f32),
                )]
                .into_iter()
                .collect(),
            })
            .collect(),
        default_option_display_name: "90Hz".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

/// `codec_variant_path` is the `variant` of the `CodecType` setting to write.
pub fn codec_preset_schema(codec_variant_path: &str) -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Codec preset".into(),
        strings: [
            (
            "notice".into(),
            "AV1 encoding is only supported on RDNA3, Ada Lovelace, Intel ARC or newer GPUs (AMD RX 7xxx+ , NVIDIA RTX 40xx+, Intel ARC)
and on headsets that have XR2 Gen 2 onboard (Quest 3, Pico 4 Ultra).\n
H264 encoding is currently NOT supported on Intel ARC GPUs on Windows."
                .into(),
            ),
        ]
        .into_iter()
        .collect(),
        flags: ["stream-restart".into()].into_iter().collect(),
        options: [
            ("H264", "H264"),
            ("HEVC", "Hevc"),
            ("AV1", "AV1"),
            ("Pyrowave", "Pyrowave"),
        ]
            .into_iter()
            .map(|(key, val_codec)| HigherOrderChoiceOption { display_name: key.into(), modifiers: [string_modifier(
                codec_variant_path,
                val_codec,
            )]
            .into_iter()
            .collect() })
            .collect(),
        default_option_display_name: "H264".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

/// `video` is the settings section holding `encoder_config`.
pub fn encoder_preset_schema(video: &str) -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Encoder preset".into(),
        strings: [(
            "help".into(),
            "Selecting a quality too high may result in stuttering or still image!".into(),
        )]
        .into_iter()
        .collect(),
        flags: ["stream-restart".into()].into_iter().collect(),
        options: [
            ("Speed", "Speed", "P1"),
            ("Balanced", "Balanced", "P3"),
            ("Quality", "Quality", "P5"),
        ]
        .into_iter()
        .map(|(key, val_amd, val_nv)| HigherOrderChoiceOption {
            display_name: key.into(),
            modifiers: [
                string_modifier(
                    &format!("{video}.encoder_config.nvenc.quality_preset.variant"),
                    val_nv,
                ),
                string_modifier(
                    &format!("{video}.encoder_config.quality_preset.variant"),
                    val_amd,
                ),
            ]
            .into_iter()
            .collect(),
        })
        .collect(),
        default_option_display_name: "Balanced".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

/// `video` is the settings section holding `foveated_encoding`.
pub fn foveation_preset_schema(video: &str) -> HigherOrderChoiceSchema {
    let prefix = format!("{video}.foveated_encoding");
    HigherOrderChoiceSchema {
        name: "Foveation preset".into(),
        strings: [(
            "help".into(),
            "Foveation affects pixelation on the edges of \
            the screen and significantly reduces codec latency. 
It is not recommended to fully disable it, as it may cause \
shutterring and high encode/decode latency!"
                .into(),
        )]
        .into_iter()
        .collect(),
        flags: ["stream-restart".into()].into_iter().collect(),
        options: [
            ("Light", [0.80, 0.80], [8.0, 8.0]),
            ("Medium", [0.66, 0.60], [6.0, 6.0]),
            ("High", [0.45, 0.40], [4.0, 5.0]),
        ]
        .into_iter()
        .map(|(key, center_size, edge_ratio)| {
            let [center_size_x, center_size_y] = center_size;
            let [edge_ratio_x, edge_ratio_y] = edge_ratio;

            HigherOrderChoiceOption {
                display_name: key.into(),
                modifiers: [
                    bool_modifier(&format!("{prefix}.enabled"), true),
                    num_modifier(
                        &format!("{prefix}.content.center_size.content[0]"),
                        &center_size_x.to_string(),
                    ),
                    num_modifier(
                        &format!("{prefix}.content.center_size.content[1]"),
                        &center_size_y.to_string(),
                    ),
                    num_modifier(
                        &format!("{prefix}.content.edge_ratio.content[0]"),
                        &edge_ratio_x.to_string(),
                    ),
                    num_modifier(
                        &format!("{prefix}.content.edge_ratio.content[1]"),
                        &edge_ratio_y.to_string(),
                    ),
                ]
                .into_iter()
                .collect(),
            }
        })
        .collect(),
        default_option_display_name: "High".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

#[cfg(target_os = "linux")]
pub fn game_audio_schema(audio: &str) -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Headset speaker".into(),
        strings: HashMap::new(),
        flags: HashSet::new(),
        options: [
            HigherOrderChoiceOption {
                display_name: "Disabled".into(),
                modifiers: vec![bool_modifier(&format!("{audio}.game_audio.enabled"), false)],
            },
            HigherOrderChoiceOption {
                display_name: "Enabled".into(),
                modifiers: vec![bool_modifier(&format!("{audio}.game_audio.enabled"), true)],
            },
        ]
        .into_iter()
        .collect(),
        default_option_display_name: "Enabled".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

#[cfg(target_os = "linux")]
pub fn microphone_schema(audio: &str) -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Headset microphone".into(),
        strings: HashMap::new(),
        flags: HashSet::new(),
        options: [
            HigherOrderChoiceOption {
                display_name: "Disabled".into(),
                modifiers: vec![bool_modifier(&format!("{audio}.microphone.enabled"), false)],
            },
            HigherOrderChoiceOption {
                display_name: "Enabled".into(),
                modifiers: vec![bool_modifier(&format!("{audio}.microphone.enabled"), true)],
            },
        ]
        .into_iter()
        .collect(),
        default_option_display_name: "Enabled".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn game_audio_schema(audio: &str) -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Headset speaker".into(),
        strings: [(
            "notice".into(),
            "You can change the default audio device from the system taskbar tray (bottom right)"
                .into(),
        )]
        .into_iter()
        .collect(),
        flags: HashSet::new(),
        options: vec![
            HigherOrderChoiceOption {
                display_name: "Disabled".into(),
                modifiers: vec![bool_modifier(&format!("{audio}.game_audio.enabled"), false)],
            },
            HigherOrderChoiceOption {
                display_name: "System Default".to_owned(),
                modifiers: vec![
                    bool_modifier(&format!("{audio}.game_audio.enabled"), true),
                    bool_modifier(&format!("{audio}.game_audio.content.device.set"), false),
                ],
            },
        ]
        .into_iter()
        .collect(),
        default_option_display_name: "System Default".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn microphone_schema(audio: &str) -> HigherOrderChoiceSchema {
    let mut microhone_options = vec![HigherOrderChoiceOption {
        display_name: "Disabled".to_owned(),
        modifiers: vec![bool_modifier(&format!("{audio}.microphone.enabled"), false)],
    }];

    if cfg!(windows) {
        for (key, display_name) in [
            ("Automatic", "Automatic"),
            ("VAC", "Virtual Audio Cable"),
            ("VBCable", "VB Cable"),
            ("VoiceMeeter", "VoiceMeeter"),
            ("VoiceMeeterAux", "VoiceMeeter Aux"),
            ("VoiceMeeterVaio3", "VoiceMeeter VAIO3"),
        ] {
            microhone_options.push(HigherOrderChoiceOption {
                display_name: display_name.into(),
                modifiers: vec![
                    bool_modifier(&format!("{audio}.microphone.enabled"), true),
                    string_modifier(&format!("{audio}.microphone.content.devices.variant"), key),
                ],
            })
        }
    }

    HigherOrderChoiceSchema {
        name: "Headset microphone".into(),
        strings: HashMap::new(),
        flags: HashSet::new(),
        options: microhone_options.into_iter().collect(),
        default_option_display_name: "Automatic".into(),
        gui: ChoiceControlType::Dropdown,
    }
}

pub fn hand_tracking_interaction_schema() -> HigherOrderChoiceSchema {
    const HELP: &str = r"Disabled: hands cannot emulate buttons. Useful for using Joy-Cons or other non-native controllers.
SteamVR Input 2.0: create separate SteamVR devices for hand tracking.
BALVR bindings: use BALVR hand tracking button bindings. Check the wiki for help.
";

    const PREFIX: &str = "session_settings.headset.controllers.content";

    HigherOrderChoiceSchema {
        name: "Hand tracking interaction".into(),
        strings: [("help".into(), HELP.into())].into_iter().collect(),
        flags: ["steamvr-restart".into()].into_iter().collect(),
        options: [
            HigherOrderChoiceOption {
                display_name: "Disabled".into(),
                modifiers: vec![
                    bool_modifier("session_settings.headset.controllers.enabled", true),
                    bool_modifier(
                        &format!("{PREFIX}.hand_skeleton.content.steamvr_input_2_0"),
                        false,
                    ),
                    bool_modifier(
                        &format!("{PREFIX}.hand_tracking_interaction.enabled"),
                        false,
                    ),
                ],
            },
            HigherOrderChoiceOption {
                display_name: "SteamVR Input 2.0".into(),
                modifiers: vec![
                    bool_modifier("session_settings.headset.controllers.enabled", true),
                    bool_modifier(&format!("{PREFIX}.hand_skeleton.enabled"), true),
                    bool_modifier(
                        &format!("{PREFIX}.hand_skeleton.content.steamvr_input_2_0"),
                        true,
                    ),
                    bool_modifier(
                        &format!("{PREFIX}.hand_tracking_interaction.enabled"),
                        false,
                    ),
                ],
            },
            HigherOrderChoiceOption {
                display_name: "BALVR bindings".into(),
                modifiers: vec![
                    bool_modifier("session_settings.headset.controllers.enabled", true),
                    bool_modifier(
                        &format!("{PREFIX}.hand_skeleton.content.steamvr_input_2_0"),
                        false,
                    ),
                    bool_modifier(&format!("{PREFIX}.hand_tracking_interaction.enabled"), true),
                ],
            },
        ]
        .into_iter()
        .collect(),
        default_option_display_name: "SteamVR Input 2.0".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}

pub fn eye_face_tracking_schema() -> HigherOrderChoiceSchema {
    HigherOrderChoiceSchema {
        name: "Eye and face tracking".into(),
        strings: HashMap::new(),
        flags: HashSet::new(),
        options: [
            HigherOrderChoiceOption { display_name: "Disabled".into(), modifiers: vec![bool_modifier(
                "session_settings.headset.face_tracking.enabled",
                false,
            )] },
            HigherOrderChoiceOption { display_name: "VRChat OSC".into(), modifiers: vec![
                bool_modifier("session_settings.headset.face_tracking.enabled", true),
                string_modifier(
                    "session_settings.headset.face_tracking.content.sources.variant",
                    "PreferFullFaceTracking",
                ),
                bool_modifier(
                    "session_settings.headset.face_tracking.content.sink.social_presence.enabled",
                    true,
                ),
                string_modifier(
                    "session_settings.headset.face_tracking.content.sink.social_presence.content.variant",
                    "VrchatOsc",
                ),
            ] },
            HigherOrderChoiceOption { display_name: "VRCFaceTracking".into(), modifiers: vec![
                bool_modifier("session_settings.headset.face_tracking.enabled", true),
                bool_modifier(
                    "session_settings.headset.face_tracking.content.sink.social_presence.enabled",
                    true,
                ),
                string_modifier(
                    "session_settings.headset.face_tracking.content.sink.social_presence.content.variant",
                    "VrcFaceTracking",
                ),
            ] },
        ]
        .into_iter()
        .collect(),
        default_option_display_name: "VRChat OSC".into(),
        gui: ChoiceControlType::ButtonGroup,
    }
}
