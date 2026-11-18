use crate::{
    BuildPlatform,
    build::{self, Profile},
    command,
    dependencies::{self, OpenXRLoadersSelection},
};
use balvr_filesystem as afs;
use std::{fs, path::Path};
use xshell::{Shell, cmd};

pub enum ReleaseFlavor {
    GitHub,
    MetaStore,
    PicoStore,
}

pub fn generate_licenses(licenses_output: &Path) {
    let sh = Shell::new().unwrap();
    cmd!(sh, "cargo install cargo-about --version 0.8.4 --locked")
        .run()
        .unwrap();
    let licenses_template = afs::crate_dir("xtask").join("licenses_template.hbs");
    cmd!(
        sh,
        "cargo about generate {licenses_template} -o {licenses_output}"
    )
    .run()
    .unwrap();
}

pub fn check_licenses() {
    generate_licenses(&std::env::temp_dir().join("dependencies.html"));
}

pub fn include_base_licenses(root_path: &Path) {
    let sh = Shell::new().unwrap();

    let licenses_dir = root_path.join("licenses");
    sh.create_dir(&licenses_dir).unwrap();
    sh.copy_file(
        afs::workspace_dir().join("LICENSE"),
        licenses_dir.join("BALVR.txt"),
    )
    .unwrap();

    generate_licenses(&licenses_dir.join("dependencies.html"));
}

pub fn include_licenses(root_path: &Path, gpl: bool) {
    let sh = Shell::new().unwrap();

    // Add licenses
    include_base_licenses(root_path);

    let licenses_dir = root_path.join("licenses");
    sh.copy_file(
        afs::crate_dir("server_openvr").join("LICENSE-Valve"),
        licenses_dir.join("Valve.txt"),
    )
    .unwrap();
    if gpl {
        sh.copy_file(
            afs::deps_dir().join("windows/ffmpeg/LICENSE.txt"),
            licenses_dir.join("FFmpeg.txt"),
        )
        .ok();
    }
    if cfg!(windows) {
        sh.copy_file(
            afs::deps_dir().join("windows/libvpl/balvr_build/share/vpl/licensing/license.txt"),
            licenses_dir.join("libvpl.txt"),
        )
        .unwrap();
    }
}

pub fn package_streamer(
    platform: Option<BuildPlatform>,
    skip_admin_priv: bool,
    enable_nvenc: bool,
    gpl: bool,
    root: Option<String>,
) {
    let sh = Shell::new().unwrap();

    dependencies::prepare_server_deps(platform, skip_admin_priv, enable_nvenc);

    build::build_streamer(Profile::Distribution, gpl, root, true, false);

    include_licenses(&afs::streamer_build_dir(), gpl);

    if cfg!(windows) {
        command::zip(&sh, &afs::streamer_build_dir()).unwrap();
    } else {
        command::targz(&sh, &afs::streamer_build_dir()).unwrap();
    }
}

pub fn package_launcher() {
    let sh = Shell::new().unwrap();

    sh.remove_path(afs::launcher_build_dir()).ok();

    build::build_launcher(Profile::Distribution, true);

    include_base_licenses(&afs::launcher_build_dir());

    if cfg!(windows) {
        command::zip(&sh, &afs::launcher_build_dir()).unwrap();

        // todo: installer
    } else {
        command::targz(&sh, &afs::launcher_build_dir()).unwrap();
    }
}

fn replace_manifest_field(manifest: &str, from: &str, to: &str) -> String {
    assert_eq!(
        manifest.matches(from).count(),
        1,
        "client_openxr/Cargo.toml must contain exactly one {from}"
    );
    manifest.replacen(from, to, 1)
}

fn store_manifest(original: &str, meta_store: bool) -> String {
    let manifest = replace_manifest_field(
        original,
        r#"package = "balvr.client.dev""#,
        r#"package = "balvr.client""#,
    );
    if meta_store {
        replace_manifest_field(
            &manifest,
            r#"value = "all""#,
            r#"value = "quest2|questpro|quest3""#,
        )
    } else {
        manifest
    }
}

fn with_store_manifest(path: &Path, meta_store: bool, build: impl FnOnce()) {
    let original = fs::read_to_string(path).expect("Could not read the Android client manifest");
    let manifest = store_manifest(&original, meta_store);
    fs::write(path, manifest).expect("Could not write the store client manifest");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build));
    fs::write(path, original).expect("Could not restore the development client manifest");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

pub fn package_client_openxr(flavor: ReleaseFlavor, skip_admin_priv: bool) {
    fs::remove_dir_all(afs::deps_dir().join("android_openxr")).ok();

    let openxr_selection = match flavor {
        ReleaseFlavor::GitHub => OpenXRLoadersSelection::All,
        ReleaseFlavor::MetaStore => OpenXRLoadersSelection::OnlyGeneric,
        ReleaseFlavor::PicoStore => OpenXRLoadersSelection::OnlyPico,
    };

    dependencies::build_android_deps(skip_admin_priv, false, openxr_selection);

    let build = || build::build_android_client(Profile::Distribution);
    if matches!(flavor, ReleaseFlavor::GitHub) {
        build();
    } else {
        with_store_manifest(
            &afs::crate_dir("client_openxr").join("Cargo.toml"),
            matches!(flavor, ReleaseFlavor::MetaStore),
            build,
        );
    }
}

pub fn package_client_lib(link_stdcpp: bool, all_targets: bool) {
    let sh = Shell::new().unwrap();

    build::build_android_client_core_lib(Profile::Distribution, link_stdcpp, all_targets);

    command::zip(&sh, &afs::build_dir().join("balvr_client_core")).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_variants_have_the_release_package_and_meta_limits_its_devices() {
        let dev = include_str!("../../client_openxr/Cargo.toml");
        let pico = store_manifest(dev, false);
        let meta = store_manifest(dev, true);
        for manifest in [&pico, &meta] {
            assert!(manifest.contains(r#"package = "balvr.client""#));
            assert!(!manifest.contains("balvr.client.dev"));
        }
        assert!(pico.contains(r#"value = "all""#));
        assert!(meta.contains(r#"value = "quest2|questpro|quest3""#));
    }
}
