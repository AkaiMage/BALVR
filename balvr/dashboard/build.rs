#[cfg(windows)]
fn main() {
    let mut resource = winres::WindowsResource::new();
    if let (Ok(sdk_dir), Ok(sdk_ver)) = (
        std::env::var("WindowsSdkDir"),
        std::env::var("WindowsSdkVersion"),
    ) {
        let rc_dir = std::path::Path::new(&sdk_dir)
            .join("bin")
            .join(sdk_ver.trim_end_matches(['\\', '/']))
            .join("x64");
        if rc_dir.join("rc.exe").is_file() {
            resource.set_toolkit_path(&rc_dir.to_string_lossy());
        }
    }
    resource.set_icon("resources/dashboard.ico");
    resource.compile().unwrap();
}

#[cfg(not(windows))]
fn main() {}
