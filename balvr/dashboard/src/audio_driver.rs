//! Windows virtual USB headset audio driver (`usbip-win2`) detection and one-click installer.

#[cfg(any(windows, test))]
use serde::Deserialize;

pub const USBIP_RELEASES_URL: &str = "https://github.com/vadimgrn/usbip-win2/releases/latest";

#[cfg(windows)]
const USBIP_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/vadimgrn/usbip-win2/releases/latest";
#[cfg(any(windows, test))]
const USBIP_DOWNLOAD_PREFIX: &str = "https://github.com/vadimgrn/usbip-win2/releases/download/";

#[cfg(any(windows, test))]
#[derive(Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[cfg(any(windows, test))]
#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

#[cfg(any(windows, test))]
fn select_release_asset<'a>(assets: &'a [GitHubAsset], arm64: bool) -> Option<&'a GitHubAsset> {
    let suffix = if arm64 { "-arm64.exe" } else { "-x64.exe" };
    assets.iter().find(|asset| {
        let lower = asset.name.to_ascii_lowercase();
        lower.ends_with(suffix)
            && !asset.name.contains('/')
            && !asset.name.contains('\\')
            && asset
                .browser_download_url
                .starts_with(USBIP_DOWNLOAD_PREFIX)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverProbe {
    Installed,
    RestartRequired,
    NotInstalled,
}

/// Checks whether `usbip-win2` is installed and whether its kernel driver is active (or awaiting
/// a PC restart).
pub fn probe_driver() -> DriverProbe {
    #[cfg(windows)]
    {
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
        };

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let Some(usbip_exe) = balvr_audio::usb_headset::find_usbip_exe() else {
            return DriverProbe::NotInstalled;
        };

        // `usbip.exe port` opens the usbip2_ude kernel driver without requiring elevation.
        // If it succeeds, the driver is live; if it fails while usbip.exe is installed, Windows
        // still needs a reboot to load the kernel driver.
        match Command::new(&usbip_exe)
            .arg("port")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            Ok(status) if status.success() => DriverProbe::Installed,
            _ => DriverProbe::RestartRequired,
        }
    }
    #[cfg(not(windows))]
    {
        DriverProbe::NotInstalled
    }
}

/// Returns whether the `usbip-win2` executable is present on Windows.
pub fn is_installed() -> bool {
    #[cfg(windows)]
    {
        balvr_audio::usb_headset::is_usbip_available()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Installs `usbip-win2` on Windows: tries `winget` first, then falls back to downloading and
/// running the latest official GitHub release installer.
#[cfg(windows)]
pub fn install_driver() -> Result<DriverProbe, String> {
    use balvr_common::{info, warn};
    use std::{
        fs::{self, File},
        io,
        os::windows::process::CommandExt,
        process::Command,
        time::Duration,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if is_installed() {
        return Ok(probe_driver());
    }

    // 1. Try winget first (fast, non-interactive aside from UAC).
    info!("Attempting to install usbip-win2 via winget...");
    match Command::new("winget")
        .args([
            "install",
            "-e",
            "--id",
            "vadimgrn.usbip-win2",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "--silent",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
    {
        // Note: winget may exit non-zero (e.g. 3010) when a reboot is required even though the
        // install succeeded, so check `is_installed()` rather than only `status.success()`.
        Ok(_) if is_installed() => {
            let probe = probe_driver();
            info!("usbip-win2 installed via winget (status={probe:?}).");
            return Ok(probe);
        }
        Ok(status) => {
            warn!(
                "winget install exited with {status} and usbip.exe was not found; falling back to direct GitHub installer."
            );
        }
        Err(err) => {
            info!("winget unavailable ({err}); falling back to direct GitHub installer.");
        }
    }

    // 2. Fallback: fetch the latest release installer directly from GitHub and run it.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();

    let release: GitHubRelease = agent
        .get(USBIP_LATEST_RELEASE_API)
        .header("User-Agent", "BALVR")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("Failed to check latest usbip-win2 release: {e}"))?
        .into_body()
        .read_json()
        .map_err(|e| format!("Failed to parse usbip-win2 release info: {e}"))?;

    let arm64 = cfg!(target_arch = "aarch64");
    let asset = select_release_asset(&release.assets, arm64).ok_or_else(|| {
        "No matching Windows installer found in the latest usbip-win2 release.".to_owned()
    })?;

    let installer_path = std::env::temp_dir().join(&asset.name);
    info!(
        "Downloading {} to {}...",
        asset.browser_download_url,
        installer_path.display()
    );

    let mut response = agent
        .get(&asset.browser_download_url)
        .header("User-Agent", "BALVR")
        .call()
        .map_err(|e| format!("Failed to download {}: {e}", asset.name))?;

    {
        let mut reader = response.body_mut().as_reader();
        let mut file = File::create(&installer_path)
            .map_err(|e| format!("Failed to create temporary installer file: {e}"))?;
        io::copy(&mut reader, &mut file)
            .map_err(|e| format!("Failed to save {}: {e}", asset.name))?;
    }

    let run_result = run_installer_and_wait(&installer_path);
    let _ = fs::remove_file(&installer_path);
    run_result?;

    if is_installed() {
        let probe = probe_driver();
        info!("usbip-win2 installed from GitHub release (status={probe:?}).");
        Ok(probe)
    } else {
        Err(
            "Headset audio driver was not detected after installation. If you cancelled the prompt, try again."
                .to_owned(),
        )
    }
}

#[cfg(windows)]
fn run_installer_and_wait(path: &std::path::Path) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{INFINITE, WaitForSingleObject},
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::PCWSTR,
    };

    let verb: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }
        .map_err(|e| format!("Failed to launch installer: {e}"))?;
    if !info.hProcess.is_invalid() {
        unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = CloseHandle(info.hProcess);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn install_driver() -> Result<DriverProbe, String> {
    Err("Virtual USB headset driver installation is only used on Windows.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_matching_arch_asset_and_rejects_untrusted_urls() {
        let assets = vec![
            GitHubAsset {
                name: "USBip-0.9.8.1-arm64.exe".into(),
                browser_download_url:
                    "https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/USBip-0.9.8.1-arm64.exe"
                        .into(),
            },
            GitHubAsset {
                name: "USBip-0.9.8.1-x64.exe".into(),
                browser_download_url:
                    "https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/USBip-0.9.8.1-x64.exe"
                        .into(),
            },
        ];

        assert_eq!(
            select_release_asset(&assets, false).map(|a| a.name.as_str()),
            Some("USBip-0.9.8.1-x64.exe")
        );
        assert_eq!(
            select_release_asset(&assets, true).map(|a| a.name.as_str()),
            Some("USBip-0.9.8.1-arm64.exe")
        );

        let untrusted = vec![GitHubAsset {
            name: "USBip-0.9.8.1-x64.exe".into(),
            browser_download_url: "https://example.com/USBip-0.9.8.1-x64.exe".into(),
        }];
        assert!(select_release_asset(&untrusted, false).is_none());
    }
}
