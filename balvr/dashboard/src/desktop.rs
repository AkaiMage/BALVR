//! Spawns `balvr_desktop_streamer`, which owns the headset session without SteamVR.

use balvr_common::{error, info};
use balvr_filesystem as afs;
use std::{path::Path, process::Command, thread};

/// Containers the desktop streamer's Media Foundation player is expected to open.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "mov", "avi", "webm", "wmv", "ts", "m2ts", "mpg", "mpeg",
];

pub fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| VIDEO_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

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
