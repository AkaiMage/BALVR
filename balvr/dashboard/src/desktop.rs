//! Spawns `balvr_desktop_streamer`, which owns the headset session without SteamVR.

use balvr_common::{error, info};
use balvr_filesystem as afs;
use std::{process::Command, thread};

pub fn launch(layout: &afs::Layout) {
    if crate::steamvr_launcher::is_steamvr_running() {
        error!("Stop SteamVR before starting the desktop streamer.");
        return;
    }
    let exe = layout
        .executables_dir
        .join(afs::exec_fname("balvr_desktop_streamer"));
    match Command::new(&exe).spawn() {
        Ok(mut child) => {
            thread::spawn(move || {
                child.wait().ok();
            });
            info!("Started {}", exe.display());
        }
        Err(err) => error!("Failed to start {}: {err}", exe.display()),
    }
}
