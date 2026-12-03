use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

struct ShaderSpec {
    input: &'static str,
    stage: &'static str,
    output: &'static str,
    defines: &'static [&'static str],
}

const SHADERS: &[ShaderSpec] = &[
    ShaderSpec {
        input: "resources/staging_vertex.glsl",
        stage: "vert",
        output: "staging_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/staging_fragment.glsl",
        stage: "frag",
        output: "staging_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/staging_fragment.glsl",
        stage: "frag",
        output: "staging_foveated_fragment.frag.spv",
        defines: &["DESKTOP_FOVEATION"],
    },
    ShaderSpec {
        input: "resources/staging_inset_fragment.glsl",
        stage: "frag",
        output: "staging_inset_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/desktop_blit_vertex.glsl",
        stage: "vert",
        output: "desktop_blit_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/desktop_blit_vertex.glsl",
        stage: "vert",
        output: "desktop_blit_foveated_vertex.vert.spv",
        defines: &["DESKTOP_FOVEATION"],
    },
    ShaderSpec {
        input: "resources/crt_bake.glsl",
        stage: "vert",
        output: "crt_bake.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/panel_geometry_fragment.glsl",
        stage: "frag",
        output: "crt_bake.frag.spv",
        defines: &["CRT"],
    },
    ShaderSpec {
        input: "resources/panel_geometry.glsl",
        stage: "vert",
        output: "panel_geometry.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/panel_geometry_fragment.glsl",
        stage: "frag",
        output: "panel_geometry_plain.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/panel_geometry_fragment.glsl",
        stage: "frag",
        output: "panel_geometry_cutout.frag.spv",
        defines: &["CUTOUT"],
    },
    ShaderSpec {
        input: "resources/pointer_geometry.glsl",
        stage: "vert",
        output: "pointer_geometry.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/pointer_geometry_fragment.glsl",
        stage: "frag",
        output: "pointer_geometry.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/dark_room_flashlight_vertex.glsl",
        stage: "vert",
        output: "dark_room_flashlight.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/dark_room_flashlight_fragment.glsl",
        stage: "frag",
        output: "dark_room_flashlight.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/passthrough_rect_vertex.glsl",
        stage: "vert",
        output: "passthrough_rect.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/passthrough_rect_fragment.glsl",
        stage: "frag",
        output: "passthrough_rect_cutout.frag.spv",
        defines: &["CUTOUT"],
    },
    ShaderSpec {
        input: "resources/passthrough_rect_fragment.glsl",
        stage: "frag",
        output: "passthrough_rect_glass.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/quad_plane_mask_vertex.glsl",
        stage: "vert",
        output: "quad_plane_mask.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/quad_plane_mask_fragment.glsl",
        stage: "frag",
        output: "quad_plane_mask.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/stream_direct_vertex.glsl",
        stage: "vert",
        output: "stream_direct_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/stream_direct_fragment.glsl",
        stage: "frag",
        output: "stream_direct_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/stream_direct_inset_fragment.glsl",
        stage: "frag",
        output: "stream_direct_inset_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/stream_staged_vertex.glsl",
        stage: "vert",
        output: "stream_staged_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/stream_staged_fragment.glsl",
        stage: "frag",
        output: "stream_staged_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/lobby_quad_vertex.glsl",
        stage: "vert",
        output: "lobby_quad_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/lobby_quad_fragment.glsl",
        stage: "frag",
        output: "lobby_quad_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/lobby_line_vertex.glsl",
        stage: "vert",
        output: "lobby_line_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/lobby_line_fragment.glsl",
        stage: "frag",
        output: "lobby_line_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/lobby_mesh_vertex.glsl",
        stage: "vert",
        output: "lobby_mesh_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/lobby_mesh_fragment.glsl",
        stage: "frag",
        output: "lobby_mesh_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_menu_vertex.glsl",
        stage: "vert",
        output: "overlay_menu_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_menu_fragment.glsl",
        stage: "frag",
        output: "overlay_menu_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_label_vertex.glsl",
        stage: "vert",
        output: "overlay_label_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_label_fragment.glsl",
        stage: "frag",
        output: "overlay_label_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_pointer_vertex.glsl",
        stage: "vert",
        output: "overlay_pointer_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_pointer_fragment.glsl",
        stage: "frag",
        output: "overlay_pointer_fragment.frag.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_resolve_vertex.glsl",
        stage: "vert",
        output: "overlay_resolve_vertex.vert.spv",
        defines: &[],
    },
    ShaderSpec {
        input: "resources/overlay_resolve_fragment.glsl",
        stage: "frag",
        output: "overlay_resolve_fragment.frag.spv",
        defines: &[],
    },
];

fn find_glslc() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "glslc.exe" } else { "glslc" };
    let host_tag = if cfg!(target_os = "windows") {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "darwin-x86_64"
    } else {
        "linux-x86_64"
    };

    for var in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "NDK_HOME"] {
        if let Ok(ndk) = env::var(var) {
            let candidate = Path::new(&ndk)
                .join("shader-tools")
                .join(host_tag)
                .join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Ok(sdk) = env::var("ANDROID_HOME").or_else(|_| env::var("ANDROID_SDK_ROOT")) {
        let ndk_dir = Path::new(&sdk).join("ndk");
        if let Ok(entries) = std::fs::read_dir(ndk_dir) {
            let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            dirs.sort();
            for dir in dirs.into_iter().rev() {
                let candidate = dir.join("shader-tools").join(host_tag).join(exe);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    if let Ok(vk_sdk) = env::var("VULKAN_SDK") {
        for sub in ["Bin", "bin"] {
            let candidate = Path::new(&vk_sdk).join(sub).join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if Command::new(exe).arg("--version").output().is_ok() {
        return Some(PathBuf::from(exe));
    }

    None
}

fn main() {
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_HOME");
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_ROOT");
    println!("cargo:rerun-if-env-changed=ANDROID_HOME");
    println!("cargo:rerun-if-env-changed=VULKAN_SDK");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let glslc = find_glslc().expect(
        "glslc not found (checked ANDROID_NDK_HOME/shader-tools, ANDROID_HOME/ndk, VULKAN_SDK, and PATH)",
    );

    let mut seen_inputs = std::collections::HashSet::new();
    for spec in SHADERS {
        let input_path = manifest_dir.join(spec.input);
        if seen_inputs.insert(spec.input) {
            println!("cargo:rerun-if-changed={}", input_path.display());
        }
        let output_path = out_dir.join(spec.output);
        let mut cmd = Command::new(&glslc);
        cmd.arg("--target-env=vulkan1.1")
            .arg("-O")
            .arg(format!("-fshader-stage={}", spec.stage));
        for define in spec.defines {
            cmd.arg(format!("-D{define}"));
        }
        cmd.arg(&input_path).arg("-o").arg(&output_path);

        let output = cmd
            .output()
            .unwrap_or_else(|e| panic!("failed to invoke {}: {e}", glslc.display()));
        if !output.status.success() {
            panic!(
                "glslc failed for {} ({}):\n{}",
                spec.input,
                spec.output,
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
