// hide console window on Windows in release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio_driver;
mod data_sources;
mod desktop;
#[cfg(target_os = "linux")]
mod linux_checks;
mod logging_backend;
mod openxr_runtime;
mod steamvr_launcher;
mod ui;

use balvr_common::info;
use balvr_filesystem as afs;
use std::{ffi::OsStr, sync::mpsc};

fn get_filesystem_layout() -> afs::Layout {
    afs::filesystem_layout_from_dashboard_exe(&std::env::current_exe().unwrap()).unwrap()
}

fn main() {
    let (server_events_sender, server_events_receiver) = mpsc::channel();
    logging_backend::init_logging(server_events_sender.clone());

    // Kill any other dashboard instance
    let self_path = std::env::current_exe().unwrap().canonicalize().unwrap();
    for proc in steamvr_launcher::process_snapshot_with_exe()
        .processes_by_name(OsStr::new(&afs::dashboard_fname()))
    {
        // According to implementation notes, on linux the returned path can be empty due to
        // privileges, so canonicalize can fail
        if let Some(other_path) = proc.exe().and_then(|path| path.canonicalize().ok())
            && other_path != self_path
        {
            info!(
                "Killing other dashboard process with path {}",
                other_path.display()
            );
            proc.kill();
        }
    }

    #[cfg(target_os = "linux")]
    linux_checks::audio_check();

    data_sources::clean_session();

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
        }
    });

    ui::run(server_events_sender, server_events_receiver);
}
