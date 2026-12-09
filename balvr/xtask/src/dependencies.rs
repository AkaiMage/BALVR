use crate::{BuildPlatform, command};
use balvr_filesystem as afs;
use std::{
    env, fs,
    path::{Path, PathBuf},
};
use xshell::{Shell, cmd};

const PYROWAVE_REPO: &str = "https://github.com/AkaiMage/pyrowave";
// Branch alvr: upstream PyroWave with BALVR's fixes, plus granite-alvr.patch for its Granite.
const PYROWAVE_COMMIT: &str = "7b535d43a1f272ca8ee6fdc91d28d7d6ca1685c1";
const GRANITE_REPO: &str = "https://github.com/Themaister/Granite";

pub fn choco_install(sh: &Shell, packages: &[&str]) -> Result<(), xshell::Error> {
    cmd!(
        sh,
        "powershell Start-Process choco -ArgumentList \"install {packages...} -y\" -Verb runAs -Wait"
    )
    .run()
}

pub fn prepare_x264_windows(deps_path: &Path) {
    const VERSION: &str = "0.164";
    const REVISION: usize = 3086;

    let destination = deps_path.join("x264");

    command::download_and_extract_zip(
        &format!(
            "{}/{VERSION}.r{REVISION}/libx264_{VERSION}.r{REVISION}_msvc16.zip",
            "https://github.com/ShiftMediaProject/x264/releases/download",
        ),
        &destination,
    )
    .unwrap();

    fs::write(
        afs::deps_dir().join("x264.pc"),
        format!(
            r#"
prefix={}
exec_prefix=${{prefix}}/bin/x64
libdir=${{prefix}}/lib/x64
includedir=${{prefix}}/include

Name: x264
Description: x264 library
Version: {VERSION}
Libs: -L${{libdir}} -lx264
Cflags: -I${{includedir}}
"#,
            destination.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
}

pub fn prepare_ffmpeg_windows(deps_path: &Path) {
    command::download_and_extract_zip(
        &format!(
            "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/{}",
            "ffmpeg-n8.1-latest-win64-gpl-shared-8.1.zip"
        ),
        deps_path,
    )
    .unwrap();

    fs::rename(
        deps_path.join("ffmpeg-n8.1-latest-win64-gpl-shared-8.1"),
        deps_path.join("ffmpeg"),
    )
    .unwrap();
}

fn prepare_libvpl_windows(deps_path: &Path) {
    let sh = Shell::new().unwrap();

    const VERSION: &str = "2.15.0";

    command::download_and_extract_zip(
        &format!("https://github.com/intel/libvpl/archive/refs/tags/v{VERSION}.zip"),
        deps_path,
    )
    .unwrap();

    let final_path = deps_path.join("libvpl");

    fs::rename(deps_path.join(format!("libvpl-{VERSION}")), &final_path).unwrap();

    let install_prefix = final_path.join("balvr_build");
    let _push_guard = sh.push_dir(final_path);

    cmd!(
        sh,
        "cmake -B build -DUSE_MSVC_STATIC_RUNTIME=ON -DCMAKE_INSTALL_PREFIX={install_prefix}"
    )
    .run()
    .unwrap();
    cmd!(sh, "cmake --build build --config Release")
        .run()
        .unwrap();
    cmd!(sh, "cmake --install build --config Release")
        .run()
        .unwrap();
}

// Checks out the pinned PyroWave into deps/pyrowave, with the Granite commit named in its
// checkout_granite.sh plus granite-alvr.patch. An existing PyroWave clone is reused, so local
// work there survives; git refuses the checkout if that work conflicts.
fn checkout_pyrowave() -> PathBuf {
    let sh = Shell::new().unwrap();
    let source = afs::deps_dir().join("pyrowave");

    if !source.join(".git").exists() {
        cmd!(sh, "git clone {PYROWAVE_REPO} {source}")
            .run()
            .unwrap();
    }
    let head = cmd!(sh, "git -C {source} rev-parse HEAD").read().unwrap();
    if head.trim() != PYROWAVE_COMMIT {
        cmd!(
            sh,
            "git -C {source} fetch {PYROWAVE_REPO} {PYROWAVE_COMMIT}"
        )
        .run()
        .unwrap();
        cmd!(sh, "git -C {source} checkout --detach {PYROWAVE_COMMIT}")
            .run()
            .unwrap();
    }

    let script = fs::read_to_string(source.join("checkout_granite.sh")).unwrap();
    let granite_commit = script
        .lines()
        .find_map(|line| line.trim().strip_prefix("GRANITE_COMMIT="))
        .expect("GRANITE_COMMIT missing from checkout_granite.sh")
        .trim()
        .to_owned();

    let granite = source.join("Granite");
    let patch = source.join("granite-alvr.patch");
    let granite_ready = granite.join(".git").exists()
        && cmd!(sh, "git -C {granite} rev-parse HEAD")
            .read()
            .is_ok_and(|head| head.trim() == granite_commit)
        && cmd!(sh, "git -C {granite} apply --reverse --check {patch}")
            .quiet()
            .ignore_stderr()
            .run()
            .is_ok();
    if !granite_ready {
        sh.remove_path(&granite).unwrap();
        // The patch has LF line endings, so check out without CRLF conversion.
        cmd!(
            sh,
            "git clone --no-checkout --filter=blob:none -c core.autocrlf=false {GRANITE_REPO} {granite}"
        )
        .run()
        .unwrap();
        cmd!(sh, "git -C {granite} checkout --detach {granite_commit}")
            .run()
            .unwrap();
        cmd!(
            sh,
            "git -C {granite} submodule update --init third_party/volk third_party/khronos/vulkan-headers"
        )
        .run()
        .unwrap();
        cmd!(sh, "git -C {granite} apply {patch}").run().unwrap();
    }

    source
}

fn build_pyrowave(source: &Path, build_name: &str, install_name: &str, extra_args: &[String]) {
    let sh = Shell::new().unwrap();

    let build_dir = source.join(build_name);
    let install_dir = source.join(install_name);
    sh.remove_path(&build_dir).unwrap();
    sh.remove_path(&install_dir).unwrap();

    let install_prefix = format!(
        "-DCMAKE_INSTALL_PREFIX={}",
        install_dir.to_string_lossy().replace('\\', "/")
    );
    cmd!(
        sh,
        "cmake -S {source} -B {build_dir} -DCMAKE_BUILD_TYPE=Release {install_prefix} {extra_args...}"
    )
    .run()
    .unwrap();
    cmd!(sh, "cmake --build {build_dir} --config Release")
        .run()
        .unwrap();
    cmd!(sh, "cmake --install {build_dir} --config Release")
        .run()
        .unwrap();
}

fn prepare_pyrowave_windows() {
    let source = checkout_pyrowave();
    build_pyrowave(&source, "build-windows", "install", &[]);
}

fn prepare_pyrowave_linux() {
    let source = checkout_pyrowave();
    build_pyrowave(&source, "build-linux", "install-linux", &[]);
}

fn prepare_pyrowave_android() {
    let ndk = env::var("ANDROID_NDK_HOME")
        .or_else(|_| env::var("ANDROID_NDK_ROOT"))
        .expect("Set ANDROID_NDK_HOME to build PyroWave for Android");
    let toolchain = Path::new(&ndk).join("build/cmake/android.toolchain.cmake");

    let mut args = vec![
        format!(
            "-DCMAKE_TOOLCHAIN_FILE={}",
            toolchain.to_string_lossy().replace('\\', "/")
        ),
        "-DANDROID_ABI=arm64-v8a".to_owned(),
        "-DANDROID_PLATFORM=android-28".to_owned(),
        "-DANDROID_STL=c++_static".to_owned(),
    ];
    // The default Windows generator is Visual Studio, which cannot use the NDK toolchain.
    if cfg!(windows) {
        args.extend(["-G".to_owned(), "Ninja".to_owned()]);
    }

    let source = checkout_pyrowave();
    build_pyrowave(&source, "build-android", "install-android", &args);
}

pub fn platform_tools_dir_for_host() -> PathBuf {
    let platform = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        panic!("Unsupported platform for Android platform-tools");
    };
    afs::deps_dir().join(platform).join("platform-tools")
}

pub fn prepare_platform_tools(deps_path: &Path, archive_os: &str) {
    let sh = Shell::new().unwrap();
    let dest = deps_path.join("platform-tools");
    sh.remove_path(&dest).ok();
    sh.create_dir(deps_path).unwrap();

    let url =
        format!("https://dl.google.com/android/repository/platform-tools-latest-{archive_os}.zip");
    command::download_and_extract_zip(&url, deps_path).unwrap();

    let adb_name = if archive_os == "windows" {
        "adb.exe"
    } else {
        "adb"
    };
    let adb_path = dest.join(adb_name);
    assert!(
        adb_path.exists(),
        "Android platform-tools archive did not contain {}",
        adb_path.display()
    );
}

pub fn ensure_platform_tools_for_host() -> PathBuf {
    let dir = platform_tools_dir_for_host();
    if !dir.join(afs::exec_fname("adb")).exists() {
        let archive_os = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            panic!("Unsupported platform for Android platform-tools");
        };
        prepare_platform_tools(dir.parent().unwrap(), archive_os);
    }
    dir
}

pub fn prepare_windows_deps(skip_admin_priv: bool) {
    let sh = Shell::new().unwrap();

    let deps_path = afs::deps_dir().join("windows");
    sh.remove_path(&deps_path).ok();
    sh.create_dir(&deps_path).unwrap();

    if !skip_admin_priv {
        choco_install(&sh, &["zip", "unzip", "llvm", "pkgconfiglite", "cmake"]).unwrap();
    }

    prepare_x264_windows(&deps_path);
    prepare_vulkan_headers(&deps_path);
    prepare_ffmpeg_windows(&deps_path);
    prepare_libvpl_windows(&deps_path);
    prepare_pyrowave_windows();
    prepare_platform_tools(&deps_path, "windows");
}

pub fn prepare_linux_deps(enable_nvenc: bool) {
    let sh = Shell::new().unwrap();

    let deps_path = afs::deps_dir().join("linux");
    sh.remove_path(&deps_path).ok();
    sh.create_dir(&deps_path).unwrap();

    build_x264_linux(&deps_path);
    prepare_vulkan_headers(&deps_path);
    build_ffmpeg_linux(enable_nvenc, &deps_path);
    prepare_pyrowave_linux();
    prepare_platform_tools(&deps_path, "linux");
}

pub fn build_x264_linux(deps_path: &Path) {
    let sh = Shell::new().unwrap();

    // x264 0.164
    command::download_and_extract_tar(
        "https://code.videolan.org/videolan/x264/-/archive/c196240409e4d7c01b47448d93b1f9683aaa7cf7/x264-c196240409e4d7c01b47448d93b1f9683aaa7cf7.tar.bz2",
        deps_path,
    )
    .unwrap();

    let final_path = deps_path.join("x264");

    fs::rename(
        deps_path.join("x264-c196240409e4d7c01b47448d93b1f9683aaa7cf7"),
        &final_path,
    )
    .unwrap();

    let flags = ["--enable-static", "--disable-cli", "--enable-pic"];

    let install_prefix = format!("--prefix={}", final_path.join("balvr_build").display());

    let _push_guard = sh.push_dir(final_path);

    cmd!(sh, "./configure {install_prefix} {flags...}")
        .run()
        .unwrap();

    let nproc = cmd!(sh, "nproc").read().unwrap();
    cmd!(sh, "make -j{nproc}").run().unwrap();
    cmd!(sh, "make install").run().unwrap();
}

pub fn prepare_vulkan_headers(deps_path: &Path) {
    const VERSION: &str = "1.4.338";

    let dest = deps_path.join("vulkan-headers");
    let include_dir = dest.join("include");

    command::download_and_extract_zip(
        &format!("https://github.com/KhronosGroup/Vulkan-Headers/archive/refs/tags/v{VERSION}.zip"),
        &dest,
    )
    .unwrap();

    fs::rename(
        dest.join(format!("Vulkan-Headers-{VERSION}")),
        dest.join("src"),
    )
    .unwrap();

    // Move the include dir up so it's at vulkan-headers/include/vulkan/vulkan.h
    fs::rename(dest.join("src/include"), &include_dir).unwrap();

    // Write a vulkan.pc so pkg-config finds it at the right version
    let pc_dir = dest.join("lib/pkgconfig");
    fs::create_dir_all(&pc_dir).unwrap();
    fs::write(
        pc_dir.join("vulkan.pc"),
        format!(
            r#"prefix={dest}
includedir=${{prefix}}/include

Name: Vulkan-Headers
Description: Vulkan Header files
Version: {VERSION}
Cflags: -I${{includedir}}
"#,
            dest = dest.to_string_lossy()
        ),
    )
    .unwrap();
}

pub fn build_ffmpeg_linux(enable_nvenc: bool, deps_path: &Path) {
    let vulkan_pc_path = deps_path.join("vulkan-headers/lib/pkgconfig");

    let sh = Shell::new().unwrap();

    command::download_and_extract_zip(
        "https://codeload.github.com/FFmpeg/FFmpeg/zip/n8.1",
        deps_path,
    )
    .unwrap();

    let final_path = deps_path.join("ffmpeg");

    fs::rename(deps_path.join("FFmpeg-n8.1"), &final_path).unwrap();

    let flags = [
        "--enable-gpl",
        "--enable-version3",
        "--enable-static",
        "--disable-programs",
        "--disable-doc",
        "--disable-avdevice",
        "--disable-avformat",
        "--disable-swresample",
        "--disable-swscale",
        "--disable-network",
        "--disable-everything",
        "--enable-encoder=h264_vaapi",
        "--enable-encoder=hevc_vaapi",
        "--enable-encoder=av1_vaapi",
        "--enable-hwaccel=h264_vaapi",
        "--enable-hwaccel=hevc_vaapi",
        "--enable-hwaccel=av1_vaapi",
        "--enable-filter=scale_vaapi",
        "--enable-vulkan",
        "--enable-libdrm",
        "--enable-pic",
        "--enable-rpath",
        "--fatal-warnings",
    ];
    let install_prefix = format!("--prefix={}", final_path.join("balvr_build").display());
    // The reason for 4x$ in LDSOFLAGS var refer to https://stackoverflow.com/a/71429999
    // all varients of --extra-ldsoflags='-Wl,-rpath,$ORIGIN' do not work! don't waste your time trying!
    //
    let config_vars = r#"-Wl,-rpath,'$$$$ORIGIN'"#;

    let _push_guard = sh.push_dir(final_path);
    let _env_vars = sh.push_env("LDSOFLAGS", config_vars);

    // Patches ffmpeg for workarounds and patches that have yet to be unstreamed
    let ffmpeg_command = "for p in ../../../balvr/xtask/patches/*; do patch -p1 < $p; done";
    cmd!(sh, "bash -c {ffmpeg_command}").run().unwrap();

    if enable_nvenc {
        #[cfg(target_os = "linux")]
        {
            let codec_header_version = "12.1.14.0";
            let temp_download_dir = deps_path.join("dl_temp");
            command::download_and_extract_zip(
                &format!("https://github.com/FFmpeg/nv-codec-headers/archive/refs/tags/n{codec_header_version}.zip"),
                &temp_download_dir
            )
            .unwrap();

            let header_dir = deps_path.join("nv-codec-headers");
            let header_build_dir = header_dir.join("build");
            fs::rename(
                temp_download_dir.join(format!("nv-codec-headers-n{codec_header_version}")),
                &header_dir,
            )
            .unwrap();
            fs::remove_dir_all(temp_download_dir).unwrap();
            {
                let make_header_cmd =
                    format!("make install PREFIX='{}'", header_build_dir.display());
                let _header_push_guard = sh.push_dir(&header_dir);
                cmd!(sh, "bash -c {make_header_cmd}").run().unwrap();
            }

            let nvenc_flags = &[
                "--enable-encoder=h264_nvenc",
                "--enable-encoder=hevc_nvenc",
                "--enable-encoder=av1_nvenc",
            ];

            let env_vars = format!(
                "PKG_CONFIG_PATH='{}' ",
                pkg_config_path_with(&[&vulkan_pc_path, &header_build_dir.join("lib/pkgconfig")])
            );
            let flags_combined = flags.join(" ");
            let nvenc_flags_combined = nvenc_flags.join(" ");

            let command = format!(
                "{env_vars} ./configure {install_prefix} {flags_combined} {nvenc_flags_combined}"
            );

            cmd!(sh, "bash -c {command}").run().unwrap();
        }
    } else {
        let _vulkan_env = sh.push_env("PKG_CONFIG_PATH", pkg_config_path_with(&[&vulkan_pc_path]));
        cmd!(sh, "./configure {install_prefix} {flags...}")
            .run()
            .unwrap();
    }

    let nproc = cmd!(sh, "nproc").read().unwrap();
    cmd!(sh, "make -j{nproc}").run().unwrap();
    cmd!(sh, "make install").run().unwrap();
}

/// `paths` prepended to the inherited PKG_CONFIG_PATH (process environments don't expand `$VAR`).
fn pkg_config_path_with(paths: &[&Path]) -> String {
    let mut entries = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    if let Ok(inherited) = std::env::var("PKG_CONFIG_PATH")
        && !inherited.is_empty()
    {
        entries.push(inherited);
    }
    entries.join(":")
}

pub fn prepare_macos_deps() {
    let sh = Shell::new().unwrap();
    let deps_path = afs::deps_dir().join("macos");
    sh.remove_path(&deps_path).ok();
    sh.create_dir(&deps_path).unwrap();

    prepare_platform_tools(&deps_path, "darwin");
}

pub fn prepare_server_deps(
    platform: Option<BuildPlatform>,
    skip_admin_priv: bool,
    enable_nvenc: bool,
) {
    match platform {
        Some(BuildPlatform::Windows) => prepare_windows_deps(skip_admin_priv),
        Some(BuildPlatform::Linux) => prepare_linux_deps(enable_nvenc),
        Some(BuildPlatform::Macos) => prepare_macos_deps(),
        Some(BuildPlatform::Android) => panic!("Android is not supported"),
        None => {
            if cfg!(windows) {
                prepare_windows_deps(skip_admin_priv);
            } else if cfg!(target_os = "linux") {
                prepare_linux_deps(enable_nvenc);
            } else if cfg!(target_os = "macos") {
                prepare_macos_deps();
            } else {
                panic!("Unsupported platform");
            }
        }
    }
}

fn get_android_openxr_loaders() {
    fn get_openxr_loader(name: &str, url: &str, source_dir: &str) {
        let sh = Shell::new().unwrap();
        let temp_dir = afs::build_dir().join("temp_download");
        sh.remove_path(&temp_dir).ok();
        sh.create_dir(&temp_dir).unwrap();
        let destination_dir = afs::deps_dir().join("android_openxr/arm64-v8a");
        fs::create_dir_all(&destination_dir).unwrap();

        command::download_and_extract_zip(url, &temp_dir).unwrap();
        fs::copy(
            temp_dir.join(source_dir).join("libopenxr_loader.so"),
            destination_dir.join(format!("libopenxr_loader{name}.so")),
        )
        .unwrap();
        fs::remove_dir_all(&temp_dir).ok();
    }

    const OPENXR_VERSION: &str = "1.1.36";
    get_openxr_loader(
        "",
        &format!(
            "https://github.com/KhronosGroup/OpenXR-SDK-Source/releases/download/\
            release-{OPENXR_VERSION}/openxr_loader_for_android-{OPENXR_VERSION}.aar",
        ),
        "prefab/modules/openxr_loader/libs/android.arm64-v8a",
    );

    get_openxr_loader(
        "_pico_old",
        "https://sdk.picovr.com/developer-platform/sdk/PICO_OpenXR_SDK_220.zip",
        "libs/android.arm64-v8a",
    );

    get_openxr_loader(
        "_quest1",
        "https://securecdn.oculus.com/binaries/download/?id=7577210995650755", // Version 64
        "OpenXR/Libs/Android/arm64-v8a/Release",
    );

    get_openxr_loader(
        "_yvr",
        "https://developer.yvrdream.com/yvrdoc/sdk/openxr/yvr_openxr_mobile_sdk_2.0.0.zip",
        "yvr_openxr_mobile_sdk_2.0.0/OpenXR/Libs/Android/arm64-v8a",
    );
}

pub fn build_android_deps(skip_admin_priv: bool) {
    let sh = Shell::new().unwrap();

    if cfg!(windows) && !skip_admin_priv {
        choco_install(&sh, &["unzip", "llvm", "cmake", "ninja"]).unwrap();
    }

    cmd!(sh, "rustup target add aarch64-linux-android")
        .run()
        .unwrap();
    cmd!(sh, "cargo install cbindgen").run().unwrap();
    cmd!(sh, "cargo install cargo-ndk --version 3.5.4")
        .run()
        .unwrap();
    cmd!(
        sh,
        "cargo install --git https://github.com/zarik5/cargo-apk cargo-apk"
    )
    .run()
    .unwrap();

    get_android_openxr_loaders();
    prepare_pyrowave_android();
}
