//! Automatic Linux AMDGPU high-performance DPM manager while SteamVR is running.
//!
//! Under light/moderate GPU load (such as when Dynamic Foveated Rendering reduces GPU
//! utilization to ~45-65%), AMDGPU's `auto` / `BOOTUP_DEFAULT` profile can downclock SCLK
//! and VCN between VR frames, spiking VA-API encode latency and causing 60/45 fps dips.
//! On distros where `/sys/class/drm/card*/device/power_dpm_force_performance_level` is
//! user-writable (e.g. Bazzite/SteamOS), this sets it to `high` on SteamVR launch and
//! restores each card's original setting on SteamVR shutdown / dashboard exit.

#![cfg(target_os = "linux")]

use balvr_common::{debug, info};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

static SAVED_LEVELS: LazyLock<Mutex<HashMap<PathBuf, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn discover_dpm_paths() -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(rest) = name.strip_prefix("card")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            let dpm = entry
                .path()
                .join("device/power_dpm_force_performance_level");
            if dpm.is_file() {
                paths.push(dpm);
            }
        }
    }
    paths.sort();
    paths
}

fn apply_high_to_path(path: &Path, saved: &mut HashMap<PathBuf, String>) {
    let current = match fs::read_to_string(path) {
        Ok(s) => s.trim().to_string(),
        Err(e) => {
            debug!("AMDGPU DPM: could not read {}: {e}", path.display());
            return;
        }
    };
    if current == "high" {
        return;
    }
    match fs::write(path, "high\n") {
        Ok(()) => {
            saved.entry(path.to_path_buf()).or_insert_with(|| current.clone());
            info!(
                "AMDGPU DPM: set {} to high (was {current})",
                path.display()
            );
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            debug!(
                "AMDGPU DPM: {} is not writable by current user, skipping",
                path.display()
            );
        }
        Err(e) => {
            debug!("AMDGPU DPM: failed to write {}: {e}", path.display());
        }
    }
}

fn restore_saved_map(saved: &mut HashMap<PathBuf, String>) {
    for (path, orig) in saved.drain() {
        if let Err(e) = fs::write(&path, format!("{orig}\n")) {
            debug!(
                "AMDGPU DPM: failed to restore {} to {orig}: {e}",
                path.display()
            );
        } else {
            info!("AMDGPU DPM: restored {} to {orig}", path.display());
        }
    }
}

pub fn apply_high() {
    let paths = discover_dpm_paths();
    if paths.is_empty() {
        return;
    }
    let mut saved = SAVED_LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    for path in paths {
        apply_high_to_path(&path, &mut saved);
    }
}

pub fn restore() {
    let mut saved = SAVED_LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    restore_saved_map(&mut saved);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_and_restore_preserves_original_level() {
        let path = std::env::temp_dir().join(format!("balvr_test_dpm_{}", std::process::id()));
        fs::write(&path, "auto\n").unwrap();

        let mut saved = HashMap::new();
        apply_high_to_path(&path, &mut saved);
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "high");
        assert_eq!(saved.get(&path).map(String::as_str), Some("auto"));

        // Second apply should be a no-op and preserve "auto".
        apply_high_to_path(&path, &mut saved);
        assert_eq!(saved.get(&path).map(String::as_str), Some("auto"));

        restore_saved_map(&mut saved);
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "auto");
        assert!(saved.is_empty());

        let _ = fs::remove_file(&path);
    }
}
