// hide console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod amdgpu_dpm_linux;
mod audio_driver;
mod autostart;
mod data_sources;
mod desktop;
#[cfg(target_os = "linux")]
mod dfr_dxvk_linux;
#[cfg(target_os = "linux")]
mod linux_checks;
mod logging_backend;
mod openxr_runtime;
mod remote_launcher;
mod steamvr_launcher;
mod tray;
mod ui;

use balvr_common::info;
use balvr_filesystem as afs;
use std::{ffi::OsStr, process::Command, sync::mpsc};

fn get_filesystem_layout() -> afs::Layout {
    afs::filesystem_layout_from_dashboard_exe(&std::env::current_exe().unwrap()).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let background = args.iter().any(|arg| arg == "--background");
    let handoff = args.iter().any(|arg| arg == "--handoff");

    let my_pid = std::process::id();
    let has_other_dashboard = || {
        steamvr_launcher::process_snapshot()
            .processes_by_name(OsStr::new(&afs::dashboard_fname()))
            .any(|proc| proc.pid().as_u32() != my_pid)
    };

    if background {
        logging_backend::init_logging(None);
        if handoff {
            // Wait for the closing GUI dashboard process to finish exiting and release port 9945.
            for _ in 0..30 {
                if !has_other_dashboard() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        // If another dashboard (GUI or background agent) is still running, don't duplicate.
        if has_other_dashboard() {
            return;
        }
        tray::run_background(get_filesystem_layout());
        return;
    }

    let (server_events_sender, server_events_receiver) = mpsc::channel();
    logging_backend::init_logging(Some(server_events_sender.clone()));

    // Stop any other dashboard instance (including a `--background` tray agent) and wait briefly
    // for it to release port 9945 before starting this GUI instance's remote launcher.
    let mut killed_any = false;
    let snapshot = steamvr_launcher::process_snapshot();
    for proc in snapshot.processes_by_name(OsStr::new(&afs::dashboard_fname())) {
        if proc.pid().as_u32() != my_pid {
            info!(
                "Stopping other dashboard process (pid {})",
                proc.pid().as_u32()
            );
            proc.kill();
            killed_any = true;
        }
    }
    if killed_any {
        for _ in 0..15 {
            if !has_other_dashboard() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    #[cfg(target_os = "linux")]
    linux_checks::audio_check();

    data_sources::clean_session();

    let layout = get_filesystem_layout();
    let remote_launcher_handle = remote_launcher::start(layout, true);

    let launch_steamvr = data_sources::get_read_only_local_session()
        .settings()
        .extra
        .steamvr_launcher
        .open_close_steamvr_with_dashboard;
    // Registry queries and a possible UAC prompt must not delay the dashboard window.
    std::thread::spawn(move || {
        if launch_steamvr {
            steamvr_launcher::LAUNCHER.lock().launch_steamvr();
        } else {
            #[cfg(windows)]
            openxr_runtime::ensure_system_runtime(&get_filesystem_layout());
            #[cfg(target_os = "linux")]
            {
                let dfr_enabled = data_sources::get_read_only_local_session()
                    .settings()
                    .headset
                    .eye_tracking
                    .linux_dfr_vrs;
                if !dfr_enabled {
                    let _ = dfr_dxvk_linux::restore_all();
                }
            }
        }
    });

    ui::run(server_events_sender, server_events_receiver);

    #[cfg(target_os = "linux")]
    if !steamvr_launcher::is_steamvr_running() {
        let _ = dfr_dxvk_linux::restore_all();
        amdgpu_dpm_linux::restore();
    }

    // Release port 9945 before handing off back to the background tray agent if auto-start is on.
    drop(remote_launcher_handle);
    if autostart::is_enabled()
        && let Ok(exe) = std::env::current_exe()
    {
        let _ = Command::new(exe)
            .args(["--background", "--handoff"])
            .spawn();
    }
}
