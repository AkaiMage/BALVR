fn main() {
    let platform_name = std::env::var("CARGO_CFG_TARGET_OS").unwrap();

    if platform_name == "android" {
        println!("cargo:rustc-link-lib=log");
        println!("cargo:rustc-link-lib=android");
        println!("cargo:rustc-link-lib=vulkan");

        #[cfg(feature = "link-stdcpp-shared")]
        println!("cargo:rustc-link-lib=c++_shared");

        link_pyrowave();
        compile_pyrowave_gpu();
    }
}

fn compile_pyrowave_gpu() {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let header = out_dir.join("pyrowave_yuv_spv.h");
    std::fs::write(&header, yuv_shader_header(&out_dir)).expect("write yuv spirv header");

    let pyrowave_include = manifest_dir.join("../../deps/pyrowave/install-android/include");
    // Same headers the Android PyroWave library was built with. The NDK 26
    // headers only have the KHR alias of VkQueueGlobalPriority.
    let vulkan_include =
        manifest_dir.join("../../deps/pyrowave/Granite/third_party/khronos/vulkan-headers/include");
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .file(manifest_dir.join("cpp/pyrowave_gpu.cpp"))
        .include(&out_dir)
        .include(&vulkan_include)
        .include(&pyrowave_include)
        .define("VK_USE_PLATFORM_ANDROID_KHR", None)
        .flag_if_supported("-Wno-unused-parameter")
        .compile("pyrowave_gpu");

    println!("cargo:rerun-if-changed=cpp/pyrowave_gpu.cpp");
    println!("cargo:rerun-if-changed=build.rs");
}

fn find_glslc() -> Option<std::path::PathBuf> {
    use std::{env, path::Path, process::Command};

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
        return Some(std::path::PathBuf::from(exe));
    }

    None
}

fn compile_glsl_to_words(
    glslc: &std::path::Path,
    out_dir: &std::path::Path,
    name: &str,
    stage: &str,
    source: &str,
) -> Vec<u32> {
    let src_path = out_dir.join(format!("{name}.{stage}.glsl"));
    let spv_path = out_dir.join(format!("{name}.{stage}.spv"));
    std::fs::write(&src_path, source).expect("write glsl source");
    let output = std::process::Command::new(glslc)
        .arg("--target-env=vulkan1.0")
        .arg("-O")
        .arg(format!("-fshader-stage={stage}"))
        .arg(&src_path)
        .arg("-o")
        .arg(&spv_path)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke {}: {e}", glslc.display()));
    if !output.status.success() {
        panic!(
            "glslc failed for {name} ({stage}):\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let bytes = std::fs::read(&spv_path).expect("read compiled spirv");
    assert_eq!(
        bytes.len() % 4,
        0,
        "SPIR-V byte length must be 4-byte aligned"
    );
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn yuv_shader_header(out_dir: &std::path::Path) -> String {
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_HOME");
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_ROOT");
    println!("cargo:rerun-if-env-changed=ANDROID_HOME");
    println!("cargo:rerun-if-env-changed=VULKAN_SDK");
    let glslc = find_glslc().expect(
        "glslc not found (checked ANDROID_NDK_HOME/shader-tools, ANDROID_HOME/ndk, VULKAN_SDK, and PATH)",
    );

    let yuv_vert_glsl = r#"#version 450
void main() {
    vec2 pos = vec2(-1.0, 3.0);
    if (gl_VertexIndex == 0) {
        pos = vec2(-1.0, -1.0);
    } else if (gl_VertexIndex == 1) {
        pos = vec2(3.0, -1.0);
    }
    gl_Position = vec4(pos, 0.0, 1.0);
}
"#;

    // Full-range BT.709, chroma midpoint 128/255. Gamma-encoded RGB, matching the encoder scaler.
    // Cb and Cr are 4:2:0 with center siting: each sample sits at the middle of a 2x2 luma
    // block. They are upsampled bilinearly; repeating one sample per block shifts color by
    // half a luma texel and turns colored edges into 2x2 steps.
    let yuv_frag_glsl = r#"#version 450
#extension GL_EXT_samplerless_texture_functions : require

layout(set = 0, binding = 0) uniform texture2D y_plane;
layout(set = 0, binding = 1) uniform texture2D cb_plane;
layout(set = 0, binding = 2) uniform texture2D cr_plane;

layout(location = 0) out vec4 out_color;

void main() {
    ivec2 texel = ivec2(gl_FragCoord.xy);
    float y = texelFetch(y_plane, texel, 0).r;
    ivec2 chroma_max = textureSize(cb_plane, 0) - ivec2(1);
    vec2 chroma_pos = (vec2(texel) + 0.5) * 0.5 - 0.5;
    vec2 chroma_floor = floor(chroma_pos);
    vec2 weight = chroma_pos - chroma_floor;
    ivec2 c0 = clamp(ivec2(chroma_floor), ivec2(0), chroma_max);
    ivec2 c1 = clamp(ivec2(chroma_floor) + ivec2(1), ivec2(0), chroma_max);
    float cb_top = mix(
        texelFetch(cb_plane, c0, 0).r,
        texelFetch(cb_plane, ivec2(c1.x, c0.y), 0).r,
        weight.x
    );
    float cb_bottom = mix(
        texelFetch(cb_plane, ivec2(c0.x, c1.y), 0).r,
        texelFetch(cb_plane, c1, 0).r,
        weight.x
    );
    float cr_top = mix(
        texelFetch(cr_plane, c0, 0).r,
        texelFetch(cr_plane, ivec2(c1.x, c0.y), 0).r,
        weight.x
    );
    float cr_bottom = mix(
        texelFetch(cr_plane, ivec2(c0.x, c1.y), 0).r,
        texelFetch(cr_plane, c1, 0).r,
        weight.x
    );
    float cb = mix(cb_top, cb_bottom, weight.y) - (128.0 / 255.0);
    float cr = mix(cr_top, cr_bottom, weight.y) - (128.0 / 255.0);
    const float kr = 0.2126;
    const float kg = 0.7152;
    const float kb = 0.0722;
    float red = y + cr * (2.0 * (1.0 - kr));
    float blue = y + cb * (2.0 * (1.0 - kb));
    float green = (y - kr * red - kb * blue) / kg;
    out_color = vec4(clamp(red, 0.0, 1.0), clamp(green, 0.0, 1.0), clamp(blue, 0.0, 1.0), 1.0);
}
"#;

    // Same full-range BT.709 conversion as the fragment shader. The compute
    // iDWT cannot store fused RGBA, so this pass writes the hardware buffer.
    let color_compute_glsl = r#"#version 450
#extension GL_EXT_samplerless_texture_functions : require

layout(local_size_x = 8, local_size_y = 8) in;

layout(set = 0, binding = 0) uniform texture2D y_plane;
layout(set = 0, binding = 1) uniform texture2D cb_plane;
layout(set = 0, binding = 2) uniform texture2D cr_plane;
layout(set = 0, binding = 3, rgba8) uniform writeonly image2D rgba_out;

void main() {
    ivec2 size = textureSize(y_plane, 0);
    ivec2 texel = ivec2(gl_GlobalInvocationID.xy);
    if (texel.x >= size.x || texel.y >= size.y) {
        return;
    }
    float y = texelFetch(y_plane, texel, 0).r;
    float cb = texelFetch(cb_plane, texel, 0).r - (128.0 / 255.0);
    float cr = texelFetch(cr_plane, texel, 0).r - (128.0 / 255.0);
    const float kr = 0.2126;
    const float kg = 0.7152;
    const float kb = 0.0722;
    float red = y + cr * (2.0 * (1.0 - kr));
    float blue = y + cb * (2.0 * (1.0 - kb));
    float green = (y - kr * red - kb * blue) / kg;
    imageStore(
        rgba_out,
        texel,
        vec4(clamp(red, 0.0, 1.0), clamp(green, 0.0, 1.0), clamp(blue, 0.0, 1.0), 1.0)
    );
}
"#;

    let mut header = String::from("// Generated from the YUV to RGB shaders in build.rs.\n");
    emit_spirv(
        &mut header,
        "yuv_vert_spv",
        &compile_glsl_to_words(&glslc, out_dir, "pyrowave_yuv", "vert", yuv_vert_glsl),
    );
    emit_spirv(
        &mut header,
        "yuv_frag_spv",
        &compile_glsl_to_words(&glslc, out_dir, "pyrowave_yuv", "frag", yuv_frag_glsl),
    );
    emit_spirv(
        &mut header,
        "color_compute_spv",
        &compile_glsl_to_words(
            &glslc,
            out_dir,
            "pyrowave_color",
            "comp",
            color_compute_glsl,
        ),
    );
    header
}

fn emit_spirv(header: &mut String, name: &str, words: &[u32]) {
    header.push_str(&format!("static const uint32_t {name}[] = {{\n"));
    for word in words {
        header.push_str(&format!("    {word:#010x},\n"));
    }
    header.push_str("};\n");
    header.push_str(&format!(
        "static const uint32_t {name}_words = {};\n",
        words.len()
    ));
}

fn link_pyrowave() {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let lib_dir = manifest_dir.join("../../deps/pyrowave/install-android/lib");
    assert!(
        lib_dir.is_dir(),
        "PyroWave Android library missing at {}. Build deps/pyrowave for arm64 first.",
        lib_dir.display()
    );

    let versioned = std::fs::read_dir(&lib_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with("libpyrowave-shared.so")
        });
    let Some(versioned) = versioned else {
        panic!("libpyrowave-shared.so not found in {}", lib_dir.display());
    };

    let linker_name = lib_dir.join("libpyrowave-shared.so");
    if !linker_name.exists() {
        std::fs::copy(&versioned, &linker_name).unwrap();
    }

    println!(
        "cargo:rustc-link-search=native={}",
        lib_dir.to_string_lossy()
    );
    println!("cargo:rustc-link-lib=dylib=pyrowave-shared");
    println!("cargo:rerun-if-changed={}", versioned.to_string_lossy());

    // cargo-apk packages this directory. The loader looks up the SONAME, which
    // may be the versioned filename, so copy every PyroWave shared object.
    let dest_dir = manifest_dir.join("../../deps/android_openxr/arm64-v8a");
    std::fs::create_dir_all(&dest_dir).unwrap();
    for entry in std::fs::read_dir(&lib_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
    {
        let path = entry.path();
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with("libpyrowave") && name.contains(".so") {
            std::fs::copy(&path, dest_dir.join(path.file_name().unwrap())).unwrap();
        }
    }
}
