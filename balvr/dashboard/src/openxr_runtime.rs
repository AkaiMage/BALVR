//! Per-user OpenXR runtime registration and the compositor process.
//!
//! Games discover the runtime through `%LOCALAPPDATA%\openxr\1\active_runtime.json`. An optional
//! elevated install also sets `HKLM\SOFTWARE\Khronos\OpenXR\1` `ActiveRuntime` for older loaders.

#![cfg_attr(not(windows), allow(dead_code))]

use balvr_common::{error, info};
use balvr_filesystem as afs;
use serde_json::json;
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

const RUNTIME_NAME: &str = "BALVR";
const PREVIOUS_SUFFIX: &str = "active_runtime.json.balvr-previous";
const HKLM_KEY: &str = r"HKLM\SOFTWARE\Khronos\OpenXR\1";
const HKLM_KEY_WOW64: &str = r"HKLM\SOFTWARE\WOW6432Node\Khronos\OpenXR\1";

fn active_runtime_path() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local)
            .join("openxr")
            .join("1")
            .join("active_runtime.json"),
    )
}

fn runtime_dll(layout: &afs::Layout) -> PathBuf {
    layout
        .executables_dir
        .join(afs::dynlib_fname("balvr_xr_runtime"))
}

fn manifest_json(dll: &Path) -> String {
    serde_json::to_string_pretty(&json!({
        "file_format_version": "1.0.0",
        "runtime": {
            "library_path": dll,
            "name": RUNTIME_NAME
        }
    }))
    .unwrap_or_else(|_| "{}".to_owned())
}

fn is_balvr_manifest(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("runtime")
                .and_then(|runtime| runtime.get("name"))
                .and_then(|name| name.as_str())
                .map(|name| name == RUNTIME_NAME)
        })
        .unwrap_or(false)
}

/// Writes the per-user active runtime, keeping the previous file so SteamVR can be restored.
pub fn install_user_runtime(layout: &afs::Layout) -> bool {
    let Some(active) = active_runtime_path() else {
        error!("LOCALAPPDATA is unset; the OpenXR runtime was not registered");
        return false;
    };
    if let Some(parent) = active.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        error!("Failed to create {}: {error}", parent.display());
        return false;
    }

    let dll = runtime_dll(layout);
    let manifest = manifest_json(&dll);
    let shared = layout.executables_dir.join("balvr_xr_runtime.json");
    if let Err(error) = fs::write(&shared, &manifest) {
        error!("Failed to write {}: {error}", shared.display());
    }

    if let Ok(existing) = fs::read_to_string(&active)
        && !is_balvr_manifest(&existing)
        && let Some(parent) = active.parent()
    {
        let backup = parent.join(PREVIOUS_SUFFIX);
        if let Err(error) = fs::write(&backup, existing) {
            error!("Failed to save the previous OpenXR runtime: {error}");
        }
    }

    match fs::write(&active, manifest) {
        Ok(()) => {
            info!("Registered BALVR as the per-user OpenXR runtime");
            true
        }
        Err(error) => {
            error!("Failed to write {}: {error}", active.display());
            false
        }
    }
}

/// Puts back the runtime that was active before BALVR, if one was saved.
#[cfg_attr(windows, allow(dead_code))]
pub fn restore_previous_runtime() {
    let Some(active) = active_runtime_path() else {
        return;
    };
    let Some(parent) = active.parent() else {
        return;
    };
    let backup = parent.join(PREVIOUS_SUFFIX);
    if backup.exists() {
        if active.exists() {
            fs::remove_file(&active).ok();
        }
        match fs::rename(&backup, &active) {
            Ok(()) => info!("Restored the previous OpenXR runtime"),
            Err(error) => error!("Failed to restore the previous OpenXR runtime: {error}"),
        }
    } else if fs::read_to_string(&active)
        .ok()
        .is_some_and(|text| is_balvr_manifest(&text))
    {
        fs::remove_file(&active).ok();
    }
}

fn compositor_running_in(system: &System) -> bool {
    system
        .processes_by_name(OsStr::new(&afs::exec_fname("balvr_xr_compositor")))
        .count()
        != 0
}

pub fn compositor_running() -> bool {
    compositor_running_in(&crate::steamvr_launcher::process_snapshot())
}

#[cfg_attr(windows, allow(dead_code))]
pub fn stop_compositor() {
    let mut system = crate::steamvr_launcher::process_snapshot();
    for process in system.processes_by_name(OsStr::new(&afs::exec_fname("balvr_xr_compositor"))) {
        info!("Stopping BALVR OpenXR compositor");
        process.kill();
    }
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        if !compositor_running_in(&system) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn launch_compositor(layout: &afs::Layout) {
    if compositor_running() {
        info!("BALVR OpenXR compositor is already running");
        return;
    }
    let exe = layout
        .executables_dir
        .join(afs::exec_fname("balvr_xr_compositor"));
    match Command::new(&exe).spawn() {
        Ok(mut child) => {
            thread::spawn(move || {
                child.wait().ok();
            });
            info!("Started {}", exe.display());
        }
        Err(error) => error!("Failed to start {}: {error}", exe.display()),
    }
}

/// Registers the per-user runtime and starts the compositor. SteamVR stays running so quitting
/// an OpenXR game hands the headset back to it instead of leaving a black screen.
pub fn launch_openxr(layout: &afs::Layout) {
    #[cfg(not(windows))]
    {
        let _ = layout;
        error!("The BALVR OpenXR runtime is implemented for Windows.");
    }
    #[cfg(windows)]
    {
        ensure_system_runtime(layout);
        launch_compositor(layout);
    }
}

fn reg_query_active_runtime() -> Option<String> {
    let output = Command::new("reg")
        .args(["query", HKLM_KEY, "/v", "ActiveRuntime"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("ActiveRuntime") {
            let mut parts = rest.split_whitespace();
            parts.next(); // REG_SZ
            let path = parts.collect::<Vec<_>>().join(" ");
            if !path.is_empty() {
                return Some(path);
            }
        }
    }
    None
}

fn reg_add(key: &str, value: &str) -> bool {
    Command::new("reg")
        .args([
            "add",
            key,
            "/v",
            "ActiveRuntime",
            "/t",
            "REG_SZ",
            "/d",
            value,
            "/f",
        ])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg_attr(windows, allow(dead_code))]
fn reg_delete_value(key: &str) -> bool {
    Command::new("reg")
        .args(["delete", key, "/v", "ActiveRuntime", "/f"])
        .status()
        .is_ok_and(|status| status.success())
}

fn paths_equal(left: &str, right: &str) -> bool {
    let normalize = |path: &str| {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    normalize(left) == normalize(right)
}

fn system_runtime_is_balvr(layout: &afs::Layout) -> bool {
    let manifest = layout.executables_dir.join("balvr_xr_runtime.json");
    reg_query_active_runtime()
        .is_some_and(|current| paths_equal(&current, &manifest.to_string_lossy()))
}

static INSTALL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Writes the per-user runtime, then the system registry SteamVR's OpenXR page reads.
/// Elevation is requested only when the system value is not already BALVR.
pub fn ensure_system_runtime(layout: &afs::Layout) {
    #[cfg(not(windows))]
    {
        let _ = layout;
    }
    #[cfg(windows)]
    {
        let _guard = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        install_user_runtime(layout);
        if system_runtime_is_balvr(layout) || try_install_system_runtime(layout) {
            return;
        }
        install_system_runtime_elevated(layout);
        if !system_runtime_is_balvr(layout) {
            error!(
                "BALVR is not the system OpenXR runtime. SteamVR's OpenXR page will keep showing SteamVR."
            );
        }
    }
}

fn backup_previous_hklm_runtime(layout: &afs::Layout, target_manifest: &str) {
    let previous_file = layout.config_dir.join("openxr_previous_hklm.txt");
    if let Some(previous) = reg_query_active_runtime()
        && !paths_equal(&previous, target_manifest)
    {
        fs::write(&previous_file, &previous).ok();
    }
}

/// Sets the machine-wide runtime for loaders that ignore LocalAppData. Fails without elevation.
pub fn try_install_system_runtime(layout: &afs::Layout) -> bool {
    let manifest = layout.executables_dir.join("balvr_xr_runtime.json");
    if !manifest.exists() {
        install_user_runtime(layout);
    }
    let path = manifest.to_string_lossy().to_string();
    backup_previous_hklm_runtime(layout, &path);
    let ok = reg_add(HKLM_KEY, &path) && reg_add(HKLM_KEY_WOW64, &path);
    if ok {
        info!("Registered BALVR as the system OpenXR runtime");
    }
    ok
}

/// Prompts for elevation and writes the HKLM ActiveRuntime value. Callers try the unelevated
/// `try_install_system_runtime` first.
pub fn install_system_runtime_elevated(layout: &afs::Layout) {
    #[cfg(not(windows))]
    {
        let _ = layout;
        error!("The system OpenXR registration is implemented for Windows.");
    }
    #[cfg(windows)]
    {
        install_user_runtime(layout);
        let manifest = layout.executables_dir.join("balvr_xr_runtime.json");
        let path = manifest.to_string_lossy().replace('"', "");
        backup_previous_hklm_runtime(layout, &path);
        let command = format!(
            "reg add \"{HKLM_KEY}\" /v ActiveRuntime /t REG_SZ /d \"{path}\" /f & reg add \"{HKLM_KEY_WOW64}\" /v ActiveRuntime /t REG_SZ /d \"{path}\" /f"
        );
        // cmd /c runs both registry writes. Start-Process -Verb RunAs shows the UAC prompt.
        let status = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Start-Process -FilePath cmd.exe -Verb RunAs -Wait -ArgumentList @('/c', $env:BALVR_OPENXR_REG)",
            ])
            .env("BALVR_OPENXR_REG", &command)
            .status();
        if let Err(error) = status {
            error!("Failed to request an elevated OpenXR install: {error}");
        }
    }
}

#[cfg_attr(windows, allow(dead_code))]
pub fn try_restore_system_runtime(layout: &afs::Layout) {
    let previous_file = layout.config_dir.join("openxr_previous_hklm.txt");
    let manifest = layout
        .executables_dir
        .join("balvr_xr_runtime.json")
        .to_string_lossy()
        .to_string();
    let Some(current) = reg_query_active_runtime() else {
        return;
    };
    if current != manifest {
        return;
    }
    if let Ok(previous) = fs::read_to_string(&previous_file) {
        let previous = previous.trim();
        if !previous.is_empty() && reg_add(HKLM_KEY, previous) {
            reg_add(HKLM_KEY_WOW64, previous);
            fs::remove_file(&previous_file).ok();
            return;
        }
    }
    reg_delete_value(HKLM_KEY);
    reg_delete_value(HKLM_KEY_WOW64);
}
