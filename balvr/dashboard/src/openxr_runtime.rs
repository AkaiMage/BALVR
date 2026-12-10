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
const HKLM_SUBKEY: &str = r"SOFTWARE\Khronos\OpenXR\1";
const HKLM_KEY: &str = r"HKLM\SOFTWARE\Khronos\OpenXR\1";
const ACTIVE_RUNTIME_VALUE: &str = "ActiveRuntime";

fn active_runtime_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")?;
        Some(
            PathBuf::from(local)
                .join("openxr")
                .join("1")
                .join("active_runtime.json"),
        )
    }
    #[cfg(not(windows))]
    {
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })?;
        Some(
            config_dir
                .join("openxr")
                .join("1")
                .join("active_runtime.json"),
        )
    }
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
        error!("OpenXR config directory is unset; the OpenXR runtime was not registered");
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
        let compositor = layout
            .executables_dir
            .join(afs::exec_fname("balvr_xr_compositor"));
        if !compositor.exists() {
            error!(
                "BALVR OpenXR compositor ({}) is not present in this Linux build.",
                compositor.display()
            );
            return;
        }
        ensure_system_runtime(layout);
        launch_compositor(layout);
    }
    #[cfg(windows)]
    {
        ensure_system_runtime(layout);
        launch_compositor(layout);
    }
}

#[cfg(windows)]
fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Quotes one argument according to Win32 `CommandLineToArgvW` rules so `reg.exe` receives the
/// exact string even when the install path contains spaces, `&`, `|`, or `%`.
fn quote_win32_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(windows)]
fn reg_query_active_runtime() -> Option<String> {
    use windows::{
        Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        core::PCWSTR,
    };
    let subkey = to_wide(HKLM_SUBKEY);
    let value_name = to_wide(ACTIVE_RUNTIME_VALUE);
    let mut byte_len = 0u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if status.is_err() || byte_len < 2 {
        return None;
    }
    let mut wide = vec![0u16; (byte_len as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(wide.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    let path = String::from_utf16_lossy(&wide[..len]);
    (!path.is_empty()).then_some(path)
}

#[cfg(not(windows))]
fn reg_query_active_runtime() -> Option<String> {
    None
}

#[cfg(windows)]
fn reg_set_active_runtime(value: &str) -> bool {
    use windows::{
        Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE,
            REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW,
        },
        core::PCWSTR,
    };
    let subkey = to_wide(HKLM_SUBKEY);
    let value_name = to_wide(ACTIVE_RUNTIME_VALUE);
    let data_wide = to_wide(value);
    let data_bytes = unsafe {
        std::slice::from_raw_parts(
            data_wide.as_ptr().cast::<u8>(),
            std::mem::size_of_val(data_wide.as_slice()),
        )
    };
    let mut key = HKEY::default();
    let open = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &mut key,
            None,
        )
    };
    if open.is_err() {
        return false;
    }
    let write = unsafe {
        RegSetValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            REG_SZ,
            Some(data_bytes),
        )
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    write.is_ok()
}

#[cfg(not(windows))]
fn reg_set_active_runtime(_value: &str) -> bool {
    false
}

#[cfg(windows)]
#[allow(dead_code)]
fn reg_delete_active_runtime() -> bool {
    use windows::{
        Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, RegCloseKey, RegDeleteValueW,
            RegOpenKeyExW,
        },
        core::PCWSTR,
    };
    let subkey = to_wide(HKLM_SUBKEY);
    let value_name = to_wide(ACTIVE_RUNTIME_VALUE);
    let mut key = HKEY::default();
    let open = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            &mut key,
        )
    };
    if open.is_err() {
        return false;
    }
    let deleted = unsafe { RegDeleteValueW(key, PCWSTR(value_name.as_ptr())) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    deleted.is_ok()
}

#[cfg(not(windows))]
fn reg_delete_active_runtime() -> bool {
    false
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
        let _guard = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dll = runtime_dll(layout);
        if dll.exists() {
            install_user_runtime(layout);
        }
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

/// Sets the machine-wide 64-bit runtime for loaders that ignore LocalAppData. Fails without
/// elevation.
pub fn try_install_system_runtime(layout: &afs::Layout) -> bool {
    let manifest = layout.executables_dir.join("balvr_xr_runtime.json");
    if !manifest.exists() {
        install_user_runtime(layout);
    }
    let path = manifest.to_string_lossy().to_string();
    backup_previous_hklm_runtime(layout, &path);
    let ok = reg_set_active_runtime(&path);
    if ok {
        info!("Registered BALVR as the system OpenXR runtime");
    }
    ok
}

/// Prompts for elevation and writes the 64-bit HKLM ActiveRuntime value directly via `reg.exe`
/// (no `cmd.exe` shell interpolation). Callers try the unelevated `try_install_system_runtime`
/// first.
pub fn install_system_runtime_elevated(layout: &afs::Layout) {
    #[cfg(not(windows))]
    {
        let _ = layout;
        error!("The system OpenXR registration is implemented for Windows.");
    }
    #[cfg(windows)]
    {
        use windows::{
            Win32::{
                Foundation::CloseHandle,
                System::Threading::{INFINITE, WaitForSingleObject},
                UI::{
                    Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                    WindowsAndMessaging::SW_HIDE,
                },
            },
            core::PCWSTR,
        };
        install_user_runtime(layout);
        let manifest = layout.executables_dir.join("balvr_xr_runtime.json");
        let path = manifest.to_string_lossy().to_string();
        backup_previous_hklm_runtime(layout, &path);
        let verb = to_wide("runas");
        let file = to_wide("reg.exe");
        let params = to_wide(&format!(
            "add {} /v {ACTIVE_RUNTIME_VALUE} /t REG_SZ /d {} /f /reg:64",
            quote_win32_arg(HKLM_KEY),
            quote_win32_arg(&path),
        ));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
            error!("Failed to request an elevated OpenXR install: {error}");
            return;
        }
        if !info.hProcess.is_invalid() {
            unsafe {
                WaitForSingleObject(info.hProcess, INFINITE);
                let _ = CloseHandle(info.hProcess);
            }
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
    if !paths_equal(&current, &manifest) {
        return;
    }
    if let Ok(previous) = fs::read_to_string(&previous_file) {
        let previous = previous.trim();
        if !previous.is_empty() && reg_set_active_runtime(previous) {
            fs::remove_file(&previous_file).ok();
            return;
        }
    }
    reg_delete_active_runtime();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_equal_is_case_and_separator_insensitive_while_preserving_spaces() {
        assert!(paths_equal(
            r"C:\Program Files\BALVR\balvr_xr_runtime.json",
            r"c:/program files/balvr/balvr_xr_runtime.json\"
        ));
        assert!(!paths_equal(
            r"C:\My  Games\BALVR\balvr_xr_runtime.json",
            r"C:\My Games\BALVR\balvr_xr_runtime.json"
        ));
    }

    #[test]
    fn quote_win32_arg_handles_metacharacters_spaces_and_backslashes() {
        assert_eq!(
            quote_win32_arg(r"C:\My  Games & VR %TEMP% | Test\balvr_xr_runtime.json"),
            r#""C:\My  Games & VR %TEMP% | Test\balvr_xr_runtime.json""#
        );
        assert_eq!(quote_win32_arg(r"C:\trailing\"), r#""C:\trailing\\""#);
    }
}
