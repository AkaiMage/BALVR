//! Automatic Linux Proton DXVK patch & restore manager for gaze-driven Dynamic Foveated
//! Rendering (`ReinaS-64892/vrchat-dfr-linux`).
//!
//! When Linux DFR is enabled and SteamVR launches via BALVR, this downloads/caches
//! `dxvk-gaze-vrs.zip` (`d3d11.dll` + `dxgi.dll`), safely backs up each Proton install's
//! original DLLs into `.balvr-dxvk-backup/` (never overwriting an existing pristine backup),
//! and atomically installs the patched DLLs. On SteamVR/BALVR exit (or when toggled off),
//! original DLLs are atomically restored so flat-screen Proton games remain stock.

#![cfg(target_os = "linux")]

use balvr_common::{
    anyhow::{Context, Result, anyhow},
    info, warn,
};
use serde::Deserialize;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
};

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/ReinaS-64892/vrchat-dfr-linux/releases/latest";
const ASSET_NAME: &str = "dxvk-gaze-vrs.zip";
const BACKUP_DIR_NAME: &str = ".balvr-dxvk-backup";
const DXVK_REL_SUBDIR: &str = "files/lib/wine/dxvk/x86_64-windows";
const USER_SETTINGS_FILE: &str = "user_settings.py";
const USER_SETTINGS_BACKUP: &str = "user_settings.py.orig";
const USER_SETTINGS_ABSENT_MARKER: &str = ".user_settings_absent";

const BALVR_USER_SETTINGS_BLOCK: &str = concat!(
    "\n# Added automatically by BALVR Linux DFR (restored on exit)\n",
    "user_settings = {**{\n",
    "    \"DXVK_GAZE_VRS\": \"1\",\n",
    "    \"DXVK_GAZE_FMT\": \"97\",\n",
    "    \"DXVK_GAZE_FLIP_Y\": \"1\",\n",
    "    \"DXVK_GAZE_FULL_AREA\": \"45\",\n",
    "    \"DXVK_GAZE_MID_AREA\": \"65\",\n",
    "    \"DXVK_GAZE_COARSE\": \"auto\",\n",
    "}, **globals().get(\"user_settings\", {})}\n",
);

fn proton_root_from_dxvk_dir(dxvk_dir: &Path) -> Option<PathBuf> {
    // `<proton>/files/lib/wine/dxvk/x86_64-windows` -> 5 levels up is `<proton>`.
    dxvk_dir
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
}

fn apply_user_settings(dxvk_dir: &Path, backup_dir: &Path) {
    let Some(proton_root) = proton_root_from_dxvk_dir(dxvk_dir) else {
        return;
    };
    let settings_path = proton_root.join(USER_SETTINGS_FILE);
    let backup_path = backup_dir.join(USER_SETTINGS_BACKUP);
    let absent_marker = backup_dir.join(USER_SETTINGS_ABSENT_MARKER);

    // Record original user_settings.py state only once per backup.
    if !backup_path.is_file() && !absent_marker.is_file() {
        if settings_path.is_file() {
            if let Err(e) = fs::copy(&settings_path, &backup_path) {
                warn!(
                    "DFR DXVK: failed to back up {}: {e}",
                    settings_path.display()
                );
                return;
            }
        } else if let Err(e) = fs::write(&absent_marker, b"") {
            warn!(
                "DFR DXVK: failed to mark absent {}: {e}",
                settings_path.display()
            );
            return;
        }
    }

    let base = if backup_path.is_file() {
        fs::read_to_string(&backup_path).unwrap_or_default()
    } else {
        String::new()
    };
    let content = format!("{base}{BALVR_USER_SETTINGS_BLOCK}");
    if let Err(e) = fs::write(&settings_path, content) {
        warn!(
            "DFR DXVK: failed to write {}: {e}",
            settings_path.display()
        );
    }
}

fn restore_user_settings(dxvk_dir: &Path, backup_dir: &Path) {
    let Some(proton_root) = proton_root_from_dxvk_dir(dxvk_dir) else {
        return;
    };
    let settings_path = proton_root.join(USER_SETTINGS_FILE);
    let backup_path = backup_dir.join(USER_SETTINGS_BACKUP);
    let absent_marker = backup_dir.join(USER_SETTINGS_ABSENT_MARKER);

    if backup_path.is_file() {
        if let Err(e) = fs::copy(&backup_path, &settings_path) {
            warn!(
                "DFR DXVK: failed to restore {}: {e}",
                settings_path.display()
            );
        }
    } else if absent_marker.is_file() && settings_path.is_file() {
        let _ = fs::remove_file(&settings_path);
    }
}

static PATCH_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default)]
pub struct DfrDxvkStatus {
    pub proton_count: usize,
    pub patched_count: usize,
    pub cached_tag: Option<String>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

fn cache_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("share"))
        })
        .ok_or_else(|| anyhow!("Neither XDG_DATA_HOME nor HOME is set"))?;
    Ok(base.join("balvr").join("dfr-dxvk"))
}

fn is_valid_proton_dxvk_dir(dxvk_dir: &Path) -> bool {
    dxvk_dir.join("d3d11.dll").is_file() && dxvk_dir.join("dxgi.dll").is_file()
}

fn parse_library_folders(vdf_path: &Path) -> Vec<PathBuf> {
    let Ok(contents) = fs::read_to_string(vdf_path) else {
        return Vec::new();
    };
    let mut libs = Vec::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("\"path\"") {
            let rest = rest.trim();
            if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                let unescaped = inner.replace("\\\\", "\\");
                if !unescaped.is_empty() {
                    libs.push(PathBuf::from(unescaped));
                }
            }
        }
    }
    libs
}

/// Discovers all installed Proton `x86_64-windows` DXVK directories on the host.
pub fn discover_proton_dxvk_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    let home = PathBuf::from(home);
    let steam_roots = [
        home.join(".local/share/Steam"),
        home.join(".steam/steam"),
        home.join(".steam/root"),
    ];

    let mut search_parents = Vec::new();
    let mut seen_canonical = std::collections::HashSet::new();

    for root in &steam_roots {
        if !root.is_dir() {
            continue;
        }
        let compat = root.join("compatibilitytools.d");
        if compat.is_dir() {
            search_parents.push((compat, false));
        }
        let common = root.join("steamapps/common");
        if common.is_dir() {
            search_parents.push((common, true));
        }
        for lib in parse_library_folders(&root.join("steamapps/libraryfolders.vdf")) {
            let lib_common = lib.join("steamapps/common");
            if lib_common.is_dir() {
                search_parents.push((lib_common, true));
            }
        }
    }

    let mut results = Vec::new();
    for (parent, proton_prefix_only) in search_parents {
        let Ok(entries) = fs::read_dir(&parent) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if proton_prefix_only {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if !name_str.starts_with("Proton") {
                    continue;
                }
            }
            let dxvk_dir = path.join(DXVK_REL_SUBDIR);
            if !is_valid_proton_dxvk_dir(&dxvk_dir) {
                continue;
            }
            let canonical = fs::canonicalize(&dxvk_dir).unwrap_or_else(|_| dxvk_dir.clone());
            if seen_canonical.insert(canonical.clone()) {
                results.push(canonical);
            }
        }
    }
    results.sort();
    results
}

fn copy_atomic(src: &Path, dst: &Path) -> Result<()> {
    let tmp = dst.with_extension("dll.balvr-tmp");
    fs::copy(src, &tmp).with_context(|| {
        format!(
            "Failed to copy {} to {}",
            src.display(),
            tmp.display()
        )
    })?;
    fs::rename(&tmp, dst).with_context(|| {
        format!(
            "Failed to replace {} from {}",
            dst.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

fn bundled_dlls_dir() -> Option<PathBuf> {
    let dir = crate::get_filesystem_layout()
        .firewall_script_dir
        .join("dfr-dxvk");
    if dir.join("d3d11.dll").is_file() && dir.join("dxgi.dll").is_file() {
        Some(dir)
    } else {
        None
    }
}

fn ensure_cached_dlls() -> Result<PathBuf> {
    if let Some(bundled) = bundled_dlls_dir() {
        return Ok(bundled);
    }

    let dir = cache_dir()?;
    let d3d11 = dir.join("d3d11.dll");
    let dxgi = dir.join("dxgi.dll");
    if d3d11.is_file() && dxgi.is_file() {
        return Ok(dir);
    }

    fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create DFR DXVK cache dir {}", dir.display()))?;

    info!("Downloading dxvk-gaze-vrs release from GitHub...");
    let release: GitHubRelease = ureq::get(LATEST_RELEASE_API)
        .header("User-Agent", "BALVR-Linux-DFR")
        .call()
        .context("Failed to query vrchat-dfr-linux GitHub release API")?
        .into_body()
        .read_json()
        .context("Failed to parse vrchat-dfr-linux GitHub release JSON")?;

    let asset = release
        .assets
        .iter()
        .find(|a| a.name == ASSET_NAME)
        .ok_or_else(|| {
            anyhow!(
                "Release {} does not contain asset {ASSET_NAME}",
                release.tag_name
            )
        })?;

    let mut resp = ureq::get(&asset.browser_download_url)
        .header("User-Agent", "BALVR-Linux-DFR")
        .call()
        .with_context(|| format!("Failed to download {}", asset.browser_download_url))?;
    let mut zip_bytes = Vec::new();
    resp.body_mut()
        .as_reader()
        .read_to_end(&mut zip_bytes)
        .context("Failed to read dxvk-gaze-vrs.zip body")?;

    let zip_path = dir.join("dxvk-gaze-vrs.zip.tmp");
    fs::write(&zip_path, &zip_bytes)
        .with_context(|| format!("Failed to write {}", zip_path.display()))?;

    let extract_dir = dir.join("extract.tmp");
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir)?;

    let status = Command::new("unzip")
        .args(["-o", "-q"])
        .arg(&zip_path)
        .arg("-d")
        .arg(&extract_dir)
        .status()
        .context("Failed to run `unzip` to extract dxvk-gaze-vrs.zip")?;
    let _ = fs::remove_file(&zip_path);
    if !status.success() {
        let _ = fs::remove_dir_all(&extract_dir);
        return Err(anyhow!("`unzip` exited with status {status}"));
    }

    // Locate d3d11.dll and dxgi.dll (either at root or one level deep in the zip).
    let (src_d3d11, src_dxgi) = find_extracted_dlls(&extract_dir).ok_or_else(|| {
        let _ = fs::remove_dir_all(&extract_dir);
        anyhow!("dxvk-gaze-vrs.zip did not contain d3d11.dll and dxgi.dll")
    })?;

    copy_atomic(&src_d3d11, &d3d11)?;
    copy_atomic(&src_dxgi, &dxgi)?;
    fs::write(dir.join("release_tag.txt"), release.tag_name.trim()).ok();
    let _ = fs::remove_dir_all(&extract_dir);

    info!(
        "Cached dxvk-gaze-vrs {} in {}",
        release.tag_name,
        dir.display()
    );
    Ok(dir)
}

fn find_extracted_dlls(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let direct_d3d11 = root.join("d3d11.dll");
    let direct_dxgi = root.join("dxgi.dll");
    if direct_d3d11.is_file() && direct_dxgi.is_file() {
        return Some((direct_d3d11, direct_dxgi));
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_extracted_dlls(&p) {
                return Some(found);
            }
        }
    }
    None
}

pub fn probe() -> DfrDxvkStatus {
    let dirs = discover_proton_dxvk_dirs();
    let patched_count = dirs
        .iter()
        .filter(|d| {
            let b = d.join(BACKUP_DIR_NAME);
            b.join("d3d11.dll").is_file() && b.join("dxgi.dll").is_file()
        })
        .count();
    let cached_tag = if bundled_dlls_dir().is_some() {
        Some("bundled".to_string())
    } else {
        cache_dir()
            .ok()
            .and_then(|d| fs::read_to_string(d.join("release_tag.txt")).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    DfrDxvkStatus {
        proton_count: dirs.len(),
        patched_count,
        cached_tag,
    }
}

/// Applies the `dxvk-gaze-vrs` DLLs to all discovered Proton installs, backing up originals
/// once into `.balvr-dxvk-backup/` so they are never overwritten.
pub fn apply_all() -> Result<usize> {
    let _guard = PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dirs = discover_proton_dxvk_dirs();
    if dirs.is_empty() {
        return Err(anyhow!(
            "No Proton installations with DXVK were found under Steam"
        ));
    }

    let cached = ensure_cached_dlls()?;
    let patched_d3d11 = cached.join("d3d11.dll");
    let patched_dxgi = cached.join("dxgi.dll");

    let mut applied = 0usize;
    for dir in &dirs {
        let backup = dir.join(BACKUP_DIR_NAME);
        let bak_d3d11 = backup.join("d3d11.dll");
        let bak_dxgi = backup.join("dxgi.dll");
        let dst_d3d11 = dir.join("d3d11.dll");
        let dst_dxgi = dir.join("dxgi.dll");

        // Never overwrite an existing pristine backup.
        if !bak_d3d11.is_file() || !bak_dxgi.is_file() {
            if let Err(e) = fs::create_dir_all(&backup)
                .and_then(|_| fs::copy(&dst_d3d11, &bak_d3d11))
                .and_then(|_| fs::copy(&dst_dxgi, &bak_dxgi))
            {
                warn!(
                    "DFR DXVK: failed to back up {}: {e}; skipping",
                    dir.display()
                );
                continue;
            }
        }

        if let Err(e) = copy_atomic(&patched_d3d11, &dst_d3d11)
            .and_then(|_| copy_atomic(&patched_dxgi, &dst_dxgi))
        {
            warn!("DFR DXVK: failed to patch {}: {e:#}", dir.display());
            // Attempt immediate rollback if partial write failed.
            let _ = copy_atomic(&bak_d3d11, &dst_d3d11);
            let _ = copy_atomic(&bak_dxgi, &dst_dxgi);
            continue;
        }
        apply_user_settings(dir, &backup);
        applied += 1;
    }

    info!("DFR DXVK: applied gaze-VRS DLLs to {applied}/{} Proton installs", dirs.len());
    Ok(applied)
}

/// Restores all Proton installs that have a `.balvr-dxvk-backup/` back to their original stock DLLs.
pub fn restore_all() -> Result<usize> {
    let _guard = PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dirs = discover_proton_dxvk_dirs();
    let mut restored = 0usize;

    for dir in &dirs {
        let backup = dir.join(BACKUP_DIR_NAME);
        let bak_d3d11 = backup.join("d3d11.dll");
        let bak_dxgi = backup.join("dxgi.dll");
        if !bak_d3d11.is_file() || !bak_dxgi.is_file() {
            continue;
        }
        let dst_d3d11 = dir.join("d3d11.dll");
        let dst_dxgi = dir.join("dxgi.dll");

        if let Err(e) = copy_atomic(&bak_d3d11, &dst_d3d11)
            .and_then(|_| copy_atomic(&bak_dxgi, &dst_dxgi))
        {
            warn!("DFR DXVK: failed to restore {}: {e:#}", dir.display());
            continue;
        }
        restore_user_settings(dir, &backup);
        let _ = fs::remove_dir_all(&backup);
        restored += 1;
    }

    if restored > 0 {
        info!("DFR DXVK: restored stock DXVK DLLs on {restored} Proton installs");
    }
    Ok(restored)
}
