use std::{env, path::PathBuf};

fn get_vulkan_headers_path(platform_name: &str) -> PathBuf {
    balvr_filesystem::deps_dir()
        .join(if platform_name == "linux" {
            "linux"
        } else {
            "windows"
        })
        .join("vulkan-headers/include")
}

fn get_ffmpeg_path(platform_name: &str) -> PathBuf {
    let ffmpeg_path = balvr_filesystem::deps_dir()
        .join(if platform_name == "linux" {
            "linux"
        } else {
            "windows"
        })
        .join("ffmpeg");

    if platform_name == "linux" {
        ffmpeg_path.join("balvr_build")
    } else {
        ffmpeg_path
    }
}

#[cfg(all(target_os = "linux", feature = "gpl"))]
fn get_linux_x264_path() -> PathBuf {
    balvr_filesystem::deps_dir().join("linux/x264/balvr_build")
}

fn main() {
    let platform_name = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    let platform_subpath = match platform_name.as_str() {
        "windows" => "cpp/platform/win32",
        "linux" => "cpp/platform/linux",
        "macos" => "cpp/platform/macos",
        _ => panic!("Unsupported OpenVR driver target OS: {platform_name}"),
    };

    let common_iter = walkdir::WalkDir::new("cpp")
        .into_iter()
        .filter_entry(|entry| {
            entry.file_name() != "tools"
                && entry.file_name() != "platform"
                && (platform_name != "macos" || entry.file_name() != "amf")
                && (platform_name != "linux" || entry.file_name() != "amf")
        });

    let platform_iter = walkdir::WalkDir::new(platform_subpath).into_iter();

    let cpp_paths = common_iter
        .chain(platform_iter)
        .filter_map(|maybe_entry| maybe_entry.ok())
        .map(|entry| entry.into_path())
        .collect::<Vec<_>>();

    let source_files_paths = cpp_paths.iter().filter(|path| {
        path.extension()
            .filter(|ext| {
                let ext_str = ext.to_string_lossy();
                ext_str == "c" || ext_str == "cpp"
            })
            .is_some()
    });

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .files(source_files_paths)
        .flag_if_supported("-std=c++20")
        .flag_if_supported("-fdiagnostics-color=always")
        .include(balvr_filesystem::workspace_dir().join("openvr/headers"))
        .include("cpp");

    if platform_name == "windows" {
        build
            .debug(false) // This is because we cannot link to msvcrtd (see below)
            .flag("/permissive-")
            .flag("/Gw")
            .flag("/Gy")
            .define("NOMINMAX", None)
            .define("_WINSOCKAPI_", None)
            .define("_MBCS", None)
            .define("_MT", None);
    } else if platform_name == "macos" {
        build.define("__APPLE__", None);
    }

    #[cfg(debug_assertions)]
    build.define("BALVR_DEBUG_LOG", None);

    let gpl_or_linux = cfg!(feature = "gpl") || platform_name == "linux";

    if gpl_or_linux {
        let ffmpeg_path = get_ffmpeg_path(&platform_name);

        assert!(ffmpeg_path.join("include").exists());

        let vulkan_headers = get_vulkan_headers_path(&platform_name);
        assert!(vulkan_headers.exists());
        build.include(vulkan_headers);

        build.include(ffmpeg_path.join("include"));
    }

    if platform_name == "linux" {
        #[cfg(all(target_os = "linux", feature = "gpl"))]
        {
            let x264_path = get_linux_x264_path();

            assert!(x264_path.join("include").exists());
            build.include(x264_path.join("include"));
        }

        let pyrowave_root = balvr_filesystem::deps_dir().join("pyrowave/install-linux");
        let pyrowave_include = pyrowave_root.join("include");
        let pyrowave_lib = pyrowave_root.join("lib");
        if pyrowave_include.join("pyrowave/pyrowave.h").exists() && pyrowave_lib.is_dir() {
            build.include(&pyrowave_include);
            build.define("BALVR_HAS_PYROWAVE", None);
            println!(
                "cargo:rustc-link-search=native={}",
                pyrowave_lib.to_string_lossy()
            );
            println!("cargo:rustc-link-lib=dylib=pyrowave-shared");
            println!("cargo:rustc-cdylib-link-arg=-Wl,-rpath,$ORIGIN");
            println!(
                "cargo:rerun-if-changed={}",
                pyrowave_include
                    .join("pyrowave/pyrowave.h")
                    .to_string_lossy()
            );
        }
    }

    #[cfg(feature = "gpl")]
    build.define("BALVR_GPL", None);

    if platform_name == "windows" {
        let vpl_path = balvr_filesystem::deps_dir().join("windows/libvpl/balvr_build");
        let vpl_include_path = vpl_path.join("include");
        let vpl_lib_path = vpl_path.join("lib");

        println!(
            "cargo:rustc-link-search=native={}",
            vpl_lib_path.to_string_lossy()
        );

        build.define("ONEVPL_EXPERIMENTAL", None);
        build.include(vpl_include_path);
        println!("cargo:rustc-link-lib=vpl");

        let vulkan_headers = get_vulkan_headers_path("windows");
        assert!(
            vulkan_headers.exists(),
            "Vulkan headers missing at {}",
            vulkan_headers.display()
        );
        build.include(&vulkan_headers);

        let pyrowave_root = balvr_filesystem::deps_dir().join("pyrowave/install");
        let pyrowave_include = pyrowave_root.join("include");
        let pyrowave_lib = pyrowave_root.join("lib");
        assert!(
            pyrowave_include.join("pyrowave/pyrowave.h").exists(),
            "PyroWave headers missing at {}. Build deps/pyrowave first.",
            pyrowave_include.display()
        );
        build.include(&pyrowave_include);
        println!(
            "cargo:rustc-link-search=native={}",
            pyrowave_lib.to_string_lossy()
        );
        let import_lib = std::fs::read_dir(&pyrowave_lib)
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
            .unwrap_or_else(|| {
                panic!(
                    "PyroWave import library missing in {}",
                    pyrowave_lib.display()
                )
            });
        let link_name = import_lib.file_stem().unwrap().to_string_lossy();
        println!("cargo:rustc-link-lib=dylib={link_name}");
        println!(
            "cargo:rerun-if-changed={}",
            pyrowave_include
                .join("pyrowave/pyrowave.h")
                .to_string_lossy()
        );
    }

    build.compile("bindings");

    if platform_name == "linux" {
        #[cfg(all(target_os = "linux", feature = "gpl"))]
        {
            let x264_path = get_linux_x264_path();
            let x264_lib_path = x264_path.join("lib");

            println!(
                "cargo:rustc-link-search=native={}",
                x264_lib_path.to_string_lossy()
            );

            let x264_pkg_path = x264_lib_path.join("pkgconfig");
            assert!(x264_pkg_path.exists());

            let x264_pkg_path = x264_pkg_path.to_string_lossy().to_string();
            unsafe {
                env::set_var(
                    "PKG_CONFIG_PATH",
                    env::var("PKG_CONFIG_PATH").map_or(x264_pkg_path.clone(), |old| {
                        format!("{x264_pkg_path}:{old}")
                    }),
                )
            };
            println!("cargo:rustc-link-lib=static=x264");

            #[cfg(target_os = "linux")]
            pkg_config::Config::new()
                .statik(true)
                .probe("x264")
                .unwrap();
        }
    }

    // ffmpeg
    if gpl_or_linux {
        let ffmpeg_path = get_ffmpeg_path(&platform_name);
        let ffmpeg_lib_path = ffmpeg_path.join("lib");

        assert!(ffmpeg_lib_path.exists());

        println!(
            "cargo:rustc-link-search=native={}",
            ffmpeg_lib_path.to_string_lossy()
        );

        if platform_name == "linux" {
            let ffmpeg_pkg_path = ffmpeg_lib_path.join("pkgconfig");
            assert!(ffmpeg_pkg_path.exists());

            let ffmpeg_pkg_path = ffmpeg_pkg_path.to_string_lossy().to_string();
            unsafe {
                env::set_var(
                    "PKG_CONFIG_PATH",
                    env::var("PKG_CONFIG_PATH").map_or(ffmpeg_pkg_path.clone(), |old| {
                        format!("{ffmpeg_pkg_path}:{old}")
                    }),
                )
            };

            #[cfg(target_os = "linux")]
            {
                let pkg = pkg_config::Config::new().statik(true).to_owned();

                for lib in ["libavutil", "libavfilter", "libavcodec"] {
                    pkg.probe(lib).unwrap();
                }
            }
        } else if platform_name == "windows" {
            for lib in ["avutil", "avfilter", "avcodec", "swscale"] {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
    }

    bindgen::builder()
        .clang_arg("-xc++")
        .header("cpp/balvr_server/bindings.h")
        .derive_default(true)
        .generate()
        .unwrap()
        .write_to_file(out_dir.join("bindings.rs"))
        .unwrap();

    if platform_name == "linux" {
        println!(
            "cargo:rustc-link-search=native={}",
            balvr_filesystem::workspace_dir()
                .join("openvr/lib/linux64")
                .to_string_lossy()
        );
        println!("cargo:rustc-link-lib=openvr_api");
    } else if platform_name == "windows" {
        println!(
            "cargo:rustc-link-search=native={}",
            balvr_filesystem::workspace_dir()
                .join("openvr/lib/win64")
                .to_string_lossy()
        );
        println!("cargo:rustc-link-lib=openvr_api");
    }

    if platform_name == "linux" {
        #[cfg(target_os = "linux")]
        {
            pkg_config::Config::new().probe("vulkan").unwrap();

            #[cfg(not(feature = "gpl"))]
            pkg_config::Config::new().probe("x264").unwrap();
        }

        // fail build if there are undefined symbols in final library
        println!("cargo:rustc-cdylib-link-arg=-Wl,--no-undefined");
    }

    for path in cpp_paths {
        println!("cargo:rerun-if-changed={}", path.to_string_lossy());
    }

    for path in walkdir::WalkDir::new(balvr_filesystem::workspace_dir().join("openvr/headers"))
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
    {
        println!("cargo:rerun-if-changed={}", path.to_string_lossy());
    }
}
