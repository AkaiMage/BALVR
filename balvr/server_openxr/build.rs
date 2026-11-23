use std::{env, path::PathBuf};

fn main() {
    let platform = env::var("CARGO_CFG_TARGET_OS").unwrap();
    if platform != "windows" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let openvr_cpp = balvr_filesystem::crate_dir("server_openvr").join("cpp");

    println!("cargo:rerun-if-changed=cpp/encode_host.cpp");
    println!("cargo:rerun-if-changed=cpp/desktop_encode.cpp");
    println!("cargo:rerun-if-changed=cpp/desktop_encode.h");
    println!("cargo:rerun-if-changed=cpp/window_capture.cpp");
    println!("cargo:rerun-if-changed=cpp/window_capture.h");
    println!("cargo:rerun-if-changed=cpp/video_player.cpp");
    println!("cargo:rerun-if-changed=cpp/video_player.h");

    let mut sources = vec![
        PathBuf::from("cpp/encode_host.cpp"),
        PathBuf::from("cpp/desktop_encode.cpp"),
        PathBuf::from("cpp/window_capture.cpp"),
        PathBuf::from("cpp/video_player.cpp"),
    ];
    for entry in walkdir::WalkDir::new(&openvr_cpp)
        .into_iter()
        .filter_map(|entry| entry.ok())
    {
        let path = entry.into_path();
        if encoder_source(&path) {
            sources.push(path);
        }
    }

    let mut build = cc::Build::new();
    // Ahead of the SDK's C winrt headers, so winrt/Windows.*.h is the C++ projection.
    build.include(windows_sdk_cppwinrt());
    build
        .cpp(true)
        .std("c++17")
        .files(&sources)
        .include(&openvr_cpp)
        .include(openvr_cpp.join("platform/win32"))
        .include(balvr_filesystem::workspace_dir().join("openvr/headers"))
        .debug(false)
        .flag("/EHsc")
        .flag("/bigobj")
        .flag("/permissive-")
        .flag("/Gw")
        .flag("/Gy")
        .define("NOMINMAX", None)
        .define("_WINSOCKAPI_", None)
        .define("_MBCS", None)
        .define("_MT", None)
        .define("ONEVPL_EXPERIMENTAL", None);

    #[cfg(debug_assertions)]
    build.define("BALVR_DEBUG_LOG", None);

    let vulkan_headers = balvr_filesystem::deps_dir().join("windows/vulkan-headers/include");
    build.include(&vulkan_headers);

    let vpl = balvr_filesystem::deps_dir().join("windows/libvpl/balvr_build");
    build.include(vpl.join("include"));
    println!(
        "cargo:rustc-link-search=native={}",
        vpl.join("lib").display()
    );
    println!("cargo:rustc-link-lib=vpl");

    let pyrowave = balvr_filesystem::deps_dir().join("pyrowave/install");
    build.include(pyrowave.join("include"));
    println!(
        "cargo:rustc-link-search=native={}",
        pyrowave.join("lib").display()
    );
    let import_lib = std::fs::read_dir(pyrowave.join("lib"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "lib")
                && path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("pyrowave")
        })
        .expect("PyroWave import library");
    let link_name = import_lib.file_stem().unwrap().to_string_lossy();
    println!("cargo:rustc-link-lib=dylib={link_name}");

    build.compile("balvr_openxr_encode");

    println!("cargo:rustc-link-lib=d3d11");
    println!("cargo:rustc-link-lib=dxgi");
    println!("cargo:rustc-link-lib=d3dcompiler");
    println!("cargo:rustc-link-lib=dxguid");
    println!("cargo:rustc-link-lib=windowscodecs");
    println!("cargo:rustc-link-lib=ole32");
    println!("cargo:rustc-link-lib=rpcrt4");
    println!("cargo:rustc-link-lib=user32");
    println!("cargo:rustc-link-lib=gdi32");
    println!("cargo:rustc-link-lib=windowsapp");
    // Desktop video playback: IMFMediaEngine, its attribute GUIDs, and the BSTR it takes.
    println!("cargo:rustc-link-lib=mfplat");
    println!("cargo:rustc-link-lib=mfuuid");
    println!("cargo:rustc-link-lib=oleaut32");

    bindgen::builder()
        .clang_arg("-xc++")
        .header(openvr_cpp.join("balvr_server/bindings.h").to_string_lossy())
        .derive_default(true)
        .generate()
        .unwrap()
        .write_to_file(out_dir.join("bindings.rs"))
        .unwrap();

    for path in sources {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    for entry in walkdir::WalkDir::new(openvr_cpp.join("shared/vk"))
        .into_iter()
        .filter_map(|entry| entry.ok())
    {
        let path = entry.into_path();
        if path.extension().is_some_and(|ext| ext == "h") {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn windows_sdk_cppwinrt() -> PathBuf {
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    println!("cargo:rerun-if-env-changed=ProgramFiles(x86)");
    let sdk = env::var_os("WindowsSdkDir")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("ProgramFiles(x86)").expect("ProgramFiles(x86) is missing"))
                .join("Windows Kits")
                .join("10")
        });
    std::fs::read_dir(sdk.join("Include"))
        .expect("Windows SDK include directory is missing")
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let version = entry.file_name();
            let parts: [u32; 4] = version
                .to_str()?
                .split('.')
                .map(str::parse)
                .collect::<Result<Vec<_>, _>>()
                .ok()?
                .try_into()
                .ok()?;
            let dir = entry.path().join("cppwinrt");
            dir.join("winrt")
                .join("base.h")
                .is_file()
                .then_some((parts, dir))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, dir)| dir)
        .expect("Windows SDK C++/WinRT headers are missing")
}

fn encoder_source(path: &std::path::Path) -> bool {
    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    if ext != "cpp" && ext != "c" {
        return false;
    }
    let text = path.to_string_lossy().replace('\\', "/");
    if text.contains("/linux/") || text.contains("/macos/") {
        return false;
    }
    const SKIP: &[&str] = &[
        "OvrDirectMode",
        "CrashHandler",
        "backward.cpp",
        "driverlog.cpp",
        "balvr_server.cpp",
        "HMD.cpp",
        "Controller.cpp",
        "TrackedDevice.cpp",
        "FakeVive",
        "ViveTracker",
        "Chaperone",
        "Paths.cpp",
        "PoseHistory",
        "Settings.cpp",
        "VideoEncoderSW",
    ];
    !SKIP.iter().any(|needle| text.contains(needle))
}
