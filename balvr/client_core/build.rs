fn main() {
    let platform_name = std::env::var("CARGO_CFG_TARGET_OS").unwrap();

    if platform_name == "android" {
        println!("cargo:rustc-link-lib=log");
        println!("cargo:rustc-link-lib=EGL");
        println!("cargo:rustc-link-lib=GLESv3");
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
    std::fs::write(&header, yuv_shader_header()).expect("write yuv spirv header");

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

fn yuv_shader_header() -> String {
    // Full-range BT.709, chroma midpoint 128/255. Gamma-encoded RGB, matching the encoder scaler.
    // Cb and Cr are 4:2:0 with center siting: each sample sits at the middle of a 2x2 luma
    // block. They are upsampled bilinearly; repeating one sample per block shifts color by
    // half a luma texel and turns colored edges into 2x2 steps.
    let source = r#"
@group(0) @binding(0) var y_plane: texture_2d<f32>;
@group(0) @binding(1) var cb_plane: texture_2d<f32>;
@group(0) @binding(2) var cr_plane: texture_2d<f32>;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var pos = vec2<f32>(-1.0, 3.0);
    if (vertex_index == 0u) {
        pos = vec2<f32>(-1.0, -1.0);
    } else if (vertex_index == 1u) {
        pos = vec2<f32>(3.0, -1.0);
    }
    var output: VertexOutput;
    output.position = vec4<f32>(pos, 0.0, 1.0);
    return output;
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let texel = vec2<i32>(position.xy);
    let y = textureLoad(y_plane, texel, 0).r;
    let chroma_max = vec2<i32>(textureDimensions(cb_plane)) - 1;
    let chroma_pos = (vec2<f32>(texel) + 0.5) * 0.5 - 0.5;
    let chroma_floor = floor(chroma_pos);
    let weight = chroma_pos - chroma_floor;
    let c0 = clamp(vec2<i32>(chroma_floor), vec2<i32>(0), chroma_max);
    let c1 = clamp(vec2<i32>(chroma_floor) + 1, vec2<i32>(0), chroma_max);
    let cb_top = mix(
        textureLoad(cb_plane, c0, 0).r,
        textureLoad(cb_plane, vec2<i32>(c1.x, c0.y), 0).r,
        weight.x,
    );
    let cb_bottom = mix(
        textureLoad(cb_plane, vec2<i32>(c0.x, c1.y), 0).r,
        textureLoad(cb_plane, c1, 0).r,
        weight.x,
    );
    let cr_top = mix(
        textureLoad(cr_plane, c0, 0).r,
        textureLoad(cr_plane, vec2<i32>(c1.x, c0.y), 0).r,
        weight.x,
    );
    let cr_bottom = mix(
        textureLoad(cr_plane, vec2<i32>(c0.x, c1.y), 0).r,
        textureLoad(cr_plane, c1, 0).r,
        weight.x,
    );
    let cb = mix(cb_top, cb_bottom, weight.y) - (128.0 / 255.0);
    let cr = mix(cr_top, cr_bottom, weight.y) - (128.0 / 255.0);
    let kr = 0.2126;
    let kg = 0.7152;
    let kb = 0.0722;
    let red = y + cr * (2.0 * (1.0 - kr));
    let blue = y + cb * (2.0 * (1.0 - kb));
    let green = (y - kr * red - kb * blue) / kg;
    return vec4<f32>(clamp(red, 0.0, 1.0), clamp(green, 0.0, 1.0), clamp(blue, 0.0, 1.0), 1.0);
}
"#;

    let module = naga::front::wgsl::parse_str(source).unwrap_or_else(|error| {
        panic!("yuv wgsl: {error:?}");
    });
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    let info = validator
        .validate(&module)
        .unwrap_or_else(|error| panic!("yuv spirv validate: {error:?}"));
    let mut options = naga::back::spv::Options::default();
    options.lang_version = (1, 0);
    // The triangle is already in Vulkan clip space. Naga's default flips Y for WebGPU.
    options
        .flags
        .remove(naga::back::spv::WriterFlags::ADJUST_COORDINATE_SPACE);
    let words = naga::back::spv::write_vec(&module, &info, &options, None)
        .unwrap_or_else(|error| panic!("yuv spirv: {error:?}"));

    let mut header = String::from("// Generated from the YUV to RGB shaders in build.rs.\n");
    emit_spirv(&mut header, "yuv_shader_spv", &words);
    emit_spirv(
        &mut header,
        "color_compute_spv",
        &spirv_words(color_compute_source()),
    );
    header
}

fn color_compute_source() -> &'static str {
    // Same full-range BT.709 conversion as the fragment shader. The compute
    // iDWT cannot store fused RGBA, so this pass writes the hardware buffer.
    r#"
@group(0) @binding(0) var y_plane: texture_2d<f32>;
@group(0) @binding(1) var cb_plane: texture_2d<f32>;
@group(0) @binding(2) var cr_plane: texture_2d<f32>;
@group(0) @binding(3) var rgba_out: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn cs_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let size = textureDimensions(y_plane);
    if (gid.x >= size.x || gid.y >= size.y) {
        return;
    }
    let texel = vec2<i32>(i32(gid.x), i32(gid.y));
    let y = textureLoad(y_plane, texel, 0).r;
    let cb = textureLoad(cb_plane, texel, 0).r - (128.0 / 255.0);
    let cr = textureLoad(cr_plane, texel, 0).r - (128.0 / 255.0);
    let kr = 0.2126;
    let kg = 0.7152;
    let kb = 0.0722;
    let red = y + cr * (2.0 * (1.0 - kr));
    let blue = y + cb * (2.0 * (1.0 - kb));
    let green = (y - kr * red - kb * blue) / kg;
    textureStore(
        rgba_out,
        texel,
        vec4<f32>(clamp(red, 0.0, 1.0), clamp(green, 0.0, 1.0), clamp(blue, 0.0, 1.0), 1.0),
    );
}
"#
}

fn spirv_words(source: &str) -> Vec<u32> {
    let module = naga::front::wgsl::parse_str(source).unwrap_or_else(|error| {
        panic!("wgsl: {error:?}");
    });
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    let info = validator
        .validate(&module)
        .unwrap_or_else(|error| panic!("spirv validate: {error:?}"));
    let mut options = naga::back::spv::Options::default();
    options.lang_version = (1, 0);
    options
        .flags
        .remove(naga::back::spv::WriterFlags::ADJUST_COORDINATE_SPACE);
    naga::back::spv::write_vec(&module, &info, &options, None)
        .unwrap_or_else(|error| panic!("spirv: {error:?}"))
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
