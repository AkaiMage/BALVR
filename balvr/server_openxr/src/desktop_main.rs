#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|arg| arg == "--overlay") {
            let port = args
                .windows(2)
                .find_map(|pair| (pair[0] == "--overlay-port").then(|| pair[1].parse::<u16>().ok()))
                .flatten()
                .unwrap_or_else(|| {
                    eprintln!("--overlay requires --overlay-port <port>");
                    std::process::exit(1);
                });
            desktop::run_overlay(port);
        } else {
            desktop::run();
        }
    }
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
