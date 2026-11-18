#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    desktop::run();
    #[cfg(not(windows))]
    {
        eprintln!("The BALVR desktop streamer is implemented for Windows.");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod desktop_bitrate;
#[cfg(windows)]
mod desktop_encoder;
#[cfg(windows)]
mod desktop_foveation;
#[cfg(windows)]
mod desktop_video;
#[cfg(windows)]
mod encoder_ffi;
#[cfg(windows)]
mod session_link;
#[cfg(windows)]
mod settings_bridge;
