fn main() {
    #[cfg(windows)]
    {
        compositor::run();
    }
    #[cfg(not(windows))]
    {
        eprintln!("The BALVR OpenXR compositor is implemented for Windows.");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod compositor;
#[cfg(windows)]
mod compositor_encoder;
#[cfg(windows)]
mod encoder_ffi;
#[cfg(windows)]
mod session_link;
#[cfg(windows)]
mod settings_bridge;
