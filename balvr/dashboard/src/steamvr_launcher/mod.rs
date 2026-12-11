#[cfg(target_os = "linux")]
mod linux_steamvr;
#[cfg(windows)]
mod windows_steamvr;

use crate::data_sources;
use balvr_common::{
    anyhow::{Context, Result},
    debug, error,
    glam::bool,
    info,
    parking_lot::Mutex,
    warn,
};
use balvr_filesystem::{self as afs};
use serde_json::{self, json};
use std::{
    ffi::OsStr,
    fs,
    marker::PhantomData,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

// Dropping a Child does not reap it, and a zombie's pid still passes
// kill(pid, 0), which vrmonitor's single-instance check runs on the last holder
// of its semaphore. An unreaped child blocks every later launch until this
// process exits.
pub(super) fn spawn_and_reap(command: &mut Command) -> Result<()> {
    let mut child = command.spawn()?;

    thread::spawn(move || {
        child.wait().ok();
    });

    Ok(())
}
const DRIVER_KEY: &str = "driver_balvr_server";
const BLOCKED_KEY: &str = "blocked_by_safe_mode";

fn refresh_process_list(system: &mut System) {
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
}

/// Process list only (names and pids — skips expensive per-process `QueryFullProcessImageNameW`
/// calls).
pub fn process_snapshot() -> System {
    let mut system = System::new();
    refresh_process_list(&mut system);
    system
}

pub fn is_steamvr_running() -> bool {
    process_snapshot()
        .processes_by_name(OsStr::new(&afs::exec_fname("vrserver")))
        .count()
        != 0
}

pub fn maybe_kill_steamvr() {
    let mut system = process_snapshot();

    #[allow(unused_variables)]
    for process in system.processes_by_name(OsStr::new(&afs::exec_fname("vrmonitor"))) {
        debug!("Killing vrmonitor");

        #[cfg(target_os = "linux")]
        linux_steamvr::terminate_process(process);
        #[cfg(windows)]
        windows_steamvr::kill_process(process.pid().as_u32());

        thread::sleep(Duration::from_secs(1));
    }

    refresh_process_list(&mut system);

    #[allow(unused_variables)]
    for process in system.processes_by_name(OsStr::new(&afs::exec_fname("vrserver"))) {
        debug!("Killing vrserver");

        #[cfg(target_os = "linux")]
        linux_steamvr::terminate_process(process);
        #[cfg(windows)]
        windows_steamvr::kill_process(process.pid().as_u32());

        thread::sleep(Duration::from_secs(1));
    }
}

fn unblock_balvr_driver() -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }

    let path = balvr_server_io::steamvr_settings_file_path()?;
    let text = fs::read_to_string(&path).with_context(|| format!("Failed to read {path:?}"))?;
    let new_text = unblock_balvr_driver_within_vrsettings(text.as_str())
        .with_context(|| "Failed to rewrite .vrsettings.")?;
    fs::write(&path, new_text)
        .with_context(|| "Failed to write .vrsettings back after changing it.")?;
    Ok(())
}

// Reads and writes back steamvr.vrsettings in order to
// ensure the BALVR driver is not blocked (safe mode).
fn unblock_balvr_driver_within_vrsettings(text: &str) -> Result<String> {
    let mut settings = serde_json::from_str::<serde_json::Value>(text)?;
    let values = settings
        .as_object_mut()
        .with_context(|| "Failed to parse .vrsettings.")?;
    let blocked = values
        .get(DRIVER_KEY)
        .and_then(|driver| driver.get(BLOCKED_KEY))
        .and_then(|blocked| blocked.as_bool())
        .unwrap_or(false);

    if blocked {
        debug!("Unblocking BALVR driver in SteamVR.");
        if !values.contains_key(DRIVER_KEY) {
            values.insert(DRIVER_KEY.into(), json!({}));
        }
        let driver = settings[DRIVER_KEY]
            .as_object_mut()
            .with_context(|| "Did not find BALVR key in settings.")?;
        driver.insert(BLOCKED_KEY.into(), json!(false)); // overwrites if present
    } else {
        debug!("BALVR is not blocked in SteamVR.");
    }

    Ok(serde_json::to_string_pretty(&settings)?)
}

const STEAMVR_KEY: &str = "steamvr";
const MANUAL_RESOLUTION_KEY: &str = "supersampleManualOverride";
const RESOLUTION_SCALE_KEY: &str = "supersampleScale";

// SteamVR's Auto render resolution scales games' eye buffers from a GPU benchmark against the
// recommended size, which BALVR sets to the emulated headset view. On an RX 5700 XT it picked 45%
// (1992x1992 for a 3008 view), and the streamer then upscaled that into a 2560 stream. Auto becomes
// Custom 100%, so games render the emulated view. A Custom choice, at any percentage, is the
// user's and stays untouched. Drivers may not write these settings, so this edits the file while
// SteamVR is closed.
fn replace_auto_render_resolution() -> Result<()> {
    let path = balvr_server_io::steamvr_settings_file_path()?;
    let text = fs::read_to_string(&path).with_context(|| format!("Failed to read {path:?}"))?;
    let mut settings = serde_json::from_str::<serde_json::Value>(&text)?;
    let values = settings
        .as_object_mut()
        .with_context(|| "Failed to parse .vrsettings.")?;
    let steamvr = values
        .entry(STEAMVR_KEY)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| "The steamvr section of .vrsettings is not an object.")?;

    let manual = steamvr
        .get(MANUAL_RESOLUTION_KEY)
        .and_then(|manual| manual.as_bool())
        .unwrap_or(false);
    if manual {
        return Ok(());
    }

    // A scale left over from an earlier Custom choice would apply again under Custom.
    steamvr.insert(MANUAL_RESOLUTION_KEY.into(), json!(true));
    steamvr.insert(RESOLUTION_SCALE_KEY.into(), json!(1.0));
    fs::write(&path, serde_json::to_string_pretty(&settings)?)
        .with_context(|| "Failed to write .vrsettings back after changing it.")?;
    info!(
        "SteamVR render resolution was Auto. Set it to Custom 100% so games render the emulated headset view."
    );

    Ok(())
}

fn is_other_streamer_driver(path: &Path, current_driver: &Path) -> bool {
    if path == current_driver {
        return false;
    }

    let Ok(manifest) = fs::read_to_string(path.join("driver.vrdrivermanifest")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&manifest) else {
        return false;
    };

    matches!(
        manifest.get("name").and_then(serde_json::Value::as_str),
        Some("alvr_server" | "balvr_server")
    )
}

pub struct Launcher {
    _phantom: PhantomData<()>,
}

impl Launcher {
    pub fn launch_steamvr(&self) {
        // SteamVR 2.x reports Hmd Not Found unless the BALVR OpenVR driver is registered.
        // It does not render through an external OpenXR runtime. Stop the compositor so the
        // driver is the only BALVR server, and leave BALVR registered as the OpenXR runtime
        // for games that should skip SteamVR.
        let layout = crate::get_filesystem_layout();
        crate::openxr_runtime::stop_compositor();
        #[cfg(windows)]
        crate::openxr_runtime::ensure_system_runtime(&layout);
        #[cfg(not(windows))]
        {
            crate::openxr_runtime::restore_previous_runtime();
            crate::openxr_runtime::try_restore_system_runtime(&layout);
        }

        #[cfg(target_os = "linux")]
        {
            if let Err(e) = linux_steamvr::maybe_unwrap_vrcompositor_launcher() {
                error!("Could not remove a leftover vrcompositor wrapper: {e}");
            }
            linux_steamvr::linux_hardware_checks();

            let local_session = data_sources::get_read_only_local_session();
            let session_settings = local_session.settings();
            if session_settings.headset.eye_tracking.linux_dfr_vrs {
                if let Err(e) = crate::dfr_dxvk_linux::apply_all() {
                    warn!("Failed to apply Linux DFR DXVK patch: {e:#}");
                }
            } else if let Err(e) = crate::dfr_dxvk_linux::restore_all() {
                warn!("Failed to restore stock Proton DXVK DLLs: {e:#}");
            }

            if session_settings.video.linux_amdgpu_high_dpm {
                crate::amdgpu_dpm_linux::apply_high();
            } else {
                crate::amdgpu_dpm_linux::restore();
            }
        }

        let balvr_driver_dir = crate::get_filesystem_layout().openvr_driver_root_dir;

        // ALVR and BALVR cannot share the HMD or server ports. Identify other installs by
        // their manifests: directory names can be arbitrary or belong to unrelated drivers.
        let other_balvr_dirs = balvr_server_io::get_registered_drivers()
            .unwrap_or_default()
            .into_iter()
            .filter(|path| is_other_streamer_driver(path, &balvr_driver_dir))
            .collect::<Vec<_>>();
        balvr_server_io::driver_registration(&other_balvr_dirs, false).ok();

        balvr_server_io::driver_registration(&[balvr_driver_dir], true).ok();

        if let Err(err) = unblock_balvr_driver() {
            warn!("Failed to unblock BALVR driver: {:?}", err);
        }

        if is_steamvr_running() {
            return;
        }

        if let Err(err) = replace_auto_render_resolution() {
            warn!(
                "Failed to replace SteamVR's Auto render resolution: {:?}",
                err
            );
        }

        debug!("SteamVR is dead. Launching...");

        if data_sources::get_read_only_local_session()
            .settings()
            .extra
            .steamvr_launcher
            .direct_launch
        {
            let start_script = crate::get_filesystem_layout().server_start_script();

            if start_script.exists() {
                debug!("Running VR server start script: {}", start_script.display());

                if let Err(e) = spawn_and_reap(&mut Command::new(&start_script)) {
                    error!("Failed to run VR server start script: {e}");
                }
            } else if let Ok(steamvr_root_dir) = balvr_server_io::steamvr_root_dir() {
                let steamvr_bin_dir = steamvr_root_dir.join("bin");
                let steamvr_path = if cfg!(windows) {
                    steamvr_bin_dir.join("win64").join("vrstartup.exe")
                } else {
                    steamvr_bin_dir.join("vrmonitor.sh")
                };

                debug!("Launching SteamVR from path: {}", steamvr_path.display());

                let mut cmd = Command::new(&steamvr_path);
                #[cfg(target_os = "linux")]
                linux_steamvr::configure_vrmonitor_env(&mut cmd, &steamvr_root_dir);

                if let Err(e) = spawn_and_reap(&mut cmd) {
                    error!(
                        "Failed to run SteamVR from automatically detected path {} with error: {e}",
                        steamvr_path.display()
                    );
                }
            } else {
                error!("Failed to find SteamVR files to directly launch SteamVR");
            }
        } else {
            #[cfg(windows)]
            windows_steamvr::launch_steamvr_with_steam();

            #[cfg(target_os = "linux")]
            linux_steamvr::launch_steamvr_with_steam();
        }
    }

    pub fn ensure_steamvr_shutdown(&self) {
        debug!("Waiting for SteamVR to shutdown...");
        let start_time = Instant::now();
        while start_time.elapsed() < SHUTDOWN_TIMEOUT && is_steamvr_running() {
            thread::sleep(Duration::from_millis(500));
        }

        maybe_kill_steamvr();

        #[cfg(target_os = "linux")]
        {
            if let Err(e) = crate::dfr_dxvk_linux::restore_all() {
                warn!("Failed to restore stock Proton DXVK DLLs on SteamVR shutdown: {e:#}");
            }
            crate::amdgpu_dpm_linux::restore();
        }
    }

    pub fn restart_steamvr(&self) {
        self.ensure_steamvr_shutdown();
        self.launch_steamvr();
    }
}

// Singleton with exclusive access
pub static LAUNCHER: Mutex<Launcher> = Mutex::new(Launcher {
    _phantom: PhantomData,
});

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn conflicting_drivers_are_identified_by_manifest_not_directory_name() {
        let root = std::env::temp_dir().join(format!(
            "balvr-driver-registration-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let current = root.join("active");
        let cases = [
            ("previous", Some(r#"{"name":"alvr_server"}"#), true),
            ("another", Some(r#"{"name":"balvr_server"}"#), true),
            ("active", Some(r#"{"name":"balvr_server"}"#), false),
            ("balvr-tracker", Some(r#"{"name":"slimevr"}"#), false),
            ("alvr-broken", Some("{"), false),
            ("balvr-missing", None, false),
        ];
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (directory, manifest, conflict) in cases {
            let path = root.join(directory);
            fs::create_dir_all(&path).unwrap();
            if let Some(manifest) = manifest {
                fs::write(path.join("driver.vrdrivermanifest"), manifest).unwrap();
            }
            actual.push(is_other_streamer_driver(&path, &current));
            expected.push(conflict);
        }
        fs::remove_dir_all(root).unwrap();
        assert_eq!(actual, expected);
    }
}
