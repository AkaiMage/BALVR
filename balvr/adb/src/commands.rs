// https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/user/adb.1.md

use crate::parse::{self, Device, ForwardedPorts};
use anyhow::{Context, Result, anyhow};
use balvr_filesystem as afs;
use std::{
    collections::HashSet,
    io::{Cursor, Read},
    net::Ipv4Addr,
    process::Command,
    str::FromStr,
    time::Duration,
};
use zip::ZipArchive;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

// https://developer.android.com/tools/releases/platform-tools#revisions
// NOTE: At the time of writing this comment, the revisions section above
// shows the latest version as 35.0.2, but the latest that can be downloaded
// by specifying a version is 35.0.0
const PLATFORM_TOOLS_VERSION: &str = "-latest"; // E.g. "_r35.0.0"

#[cfg(target_os = "linux")]
const PLATFORM_TOOLS_OS: &str = "linux";
#[cfg(target_os = "macos")]
const PLATFORM_TOOLS_OS: &str = "darwin";
#[cfg(windows)]
const PLATFORM_TOOLS_OS: &str = "windows";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for reading a download body. Multi-megabyte files must not hit the short request
/// timeout on slow links, but a stalled transfer still has to end eventually.
const DOWNLOAD_BODY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn get_command(adb_path: &str, args: &[&str]) -> Command {
    let mut command = Command::new(adb_path);
    command.args(args);

    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW

    command
}

pub fn download(url: &str, progress_callback: impl Fn(usize, Option<usize>)) -> Result<Vec<u8>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(REQUEST_TIMEOUT))
        .timeout_recv_response(Some(REQUEST_TIMEOUT))
        .timeout_recv_body(Some(DOWNLOAD_BODY_TIMEOUT))
        .build()
        .into();
    let response = agent.get(url).call()?;
    let maybe_expected_size = response
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok());
    let mut result = maybe_expected_size
        .map(Vec::with_capacity)
        .unwrap_or_default();
    let mut reader = response.into_body().into_reader();
    let mut buffer = vec![0; 65535];
    loop {
        let read_count: usize = reader.read(&mut buffer)?;
        if read_count == 0 {
            break;
        }
        result.extend_from_slice(&buffer[..read_count]);
        let current_size = result.len();
        (progress_callback)(current_size, maybe_expected_size);
    }

    Ok(result)
}

///////////
// Activity

pub fn get_process_id(
    adb_path: &str,
    device_serial: &str,
    process_name: &str,
) -> Result<Option<usize>> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "shell", "pidof", process_name],
    )
    .output()
    .context(format!("Failed to get ID of process {process_name}"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(anyhow!(
            "Cannot query {process_name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let Some(first_pid) = text.split_whitespace().next() else {
        return Ok(None);
    };
    let process_id = first_pid
        .parse::<usize>()
        .context("Failed to parse process ID")?;

    Ok(Some(process_id))
}

pub fn is_activity_resumed(
    adb_path: &str,
    device_serial: &str,
    activity_name: &str,
) -> Result<bool> {
    let output = get_command(
        adb_path,
        &[
            "-s",
            device_serial,
            "shell",
            "dumpsys",
            "activity",
            activity_name,
        ],
    )
    .output()
    .context(format!("Failed to get state of activity {activity_name}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "Cannot query activity {activity_name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if let Some(line) = text
        .lines()
        .map(|l| l.trim())
        .find(|l| l.contains("mResumed"))
    {
        let (entry, _) = line
            .split_once(' ')
            .ok_or(anyhow!("Failed to split resumed state line"))?;
        let (_, value) = entry
            .split_once('=')
            .ok_or(anyhow!("Failed to split resumed state entry"))?;
        match value {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(anyhow!("Failed to parse resumed state value"))?,
        }
    } else {
        Err(anyhow!("Failed to find resumed state line"))
    }
}

///////////////////
// ADB Installation

pub fn require_adb(
    layout: &afs::Layout,
    progress_callback: impl Fn(usize, Option<usize>),
) -> Result<String> {
    if let Some(path) = get_adb_path(layout) {
        Ok(path)
    } else {
        install_adb(layout, progress_callback).context("Failed to install ADB")?;
        Ok(get_adb_path(layout).context("Failed to get ADB path after installation")?)
    }
}

fn install_adb(
    layout: &afs::Layout,
    progress_callback: impl Fn(usize, Option<usize>),
) -> Result<()> {
    let mut reader = Cursor::new(download_adb(progress_callback)?);
    if let Err(e) = ZipArchive::new(&mut reader)?.extract(layout.executables_dir.clone()) {
        // A partial extraction can leave adb without its libraries, which `get_adb_path` would
        // still accept. Remove it so the next attempt downloads again.
        std::fs::remove_dir_all(layout.executables_dir.join("platform-tools")).ok();
        return Err(e.into());
    }

    Ok(())
}

fn download_adb(progress_callback: impl Fn(usize, Option<usize>)) -> Result<Vec<u8>> {
    let url = get_platform_tools_url();

    download(&url, progress_callback).context(format!("Failed to download ADB from {url}"))
}

fn get_platform_tools_url() -> String {
    format!(
        "https://dl.google.com/android/repository/platform-tools{PLATFORM_TOOLS_VERSION}-{PLATFORM_TOOLS_OS}.zip"
    )
}

///////////////
// Applications

pub fn start_application(adb_path: &str, device_serial: &str, application_id: &str) -> Result<()> {
    let output = get_command(
        adb_path,
        &[
            "-s",
            device_serial,
            "shell",
            "monkey",
            "-p",
            application_id,
            "1",
        ],
    )
    .output()
    .context(format!("Failed to start {application_id}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "Cannot open {application_id}: {} {}. Open the app in the headset or check USB authorization.",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

//////////
// Devices

pub fn wifi_ipv4(adb_path: &str, device_serial: &str) -> Result<Option<Ipv4Addr>> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "shell", "ip", "-4", "addr"],
    )
    .output()
    .context("Failed to read the headset Wi-Fi address")?;
    if !output.status.success() {
        return Err(anyhow!(
            "`ip -4 addr` failed on the headset: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);

    Ok(parse::wifi_ipv4(&text))
}

pub fn list_devices(adb_path: &str) -> Result<Vec<Device>> {
    let output = get_command(adb_path, &["devices", "-l"])
        .output()
        .context("Failed to list ADB devices")?;
    if !output.status.success() {
        return Err(anyhow!(
            "Cannot list USB headsets: {}. Check adb and reconnect the cable.",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let devices = text
        .lines()
        .skip(1)
        .filter_map(parse::parse_device)
        .collect();

    Ok(devices)
}

///////////
// Packages

/// Installs or replaces `apk_path`. `-d` lets a build with a lower version code replace the
/// installed one.
pub fn install_package(adb_path: &str, device_serial: &str, apk_path: &str) -> Result<()> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "install", "-r", "-d", apk_path],
    )
    .output()
    .with_context(|| format!("Failed to install {apk_path}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "adb install {apk_path} failed: {} {}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

/// Path of the installed base APK, `None` when the package is not installed.
pub fn installed_apk_path(
    adb_path: &str,
    device_serial: &str,
    application_id: &str,
) -> Result<Option<String>> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "shell", "pm", "path", application_id],
    )
    .output()
    .with_context(|| format!("Failed to find the APK of {application_id}"))?;
    // `pm path` exits with 1 and prints nothing when the package is missing. Anything else that
    // fails (device offline, adb error) is an error, not "not installed".
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(1) && stdout.trim().is_empty() && stderr.trim().is_empty() {
            return Ok(None);
        }
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(anyhow!("pm path {application_id} failed: {detail}"));
    }
    let text = String::from_utf8_lossy(&output.stdout);

    Ok(text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("package:"))
        .find(|path| path.ends_with("/base.apk"))
        .map(str::to_owned))
}

/// Lowercase hex SHA-256 of a file on the device.
pub fn file_sha256(adb_path: &str, device_serial: &str, path: &str) -> Result<String> {
    let output = get_command(adb_path, &["-s", device_serial, "shell", "sha256sum", path])
        .output()
        .with_context(|| format!("Failed to hash {path} on the headset"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "sha256sum {path} failed on the headset: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);

    text.split_ascii_whitespace()
        .next()
        .map(str::to_ascii_lowercase)
        .with_context(|| format!("sha256sum printed nothing for {path}"))
}

pub fn is_package_installed(
    adb_path: &str,
    device_serial: &str,
    application_id: &str,
) -> Result<bool> {
    let found = list_installed_packages(adb_path, device_serial)
        .context(format!(
            "Failed to check if package {application_id} is installed"
        ))?
        .contains(application_id);

    Ok(found)
}

pub fn uninstall_package(adb_path: &str, device_serial: &str, application_id: &str) -> Result<()> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "uninstall", application_id],
    )
    .output()
    .context(format!("Failed to uninstall {application_id}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "adb uninstall {application_id} failed: {} {}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

pub fn device_property(adb_path: &str, device_serial: &str, name: &str) -> Result<String> {
    let output = get_command(adb_path, &["-s", device_serial, "shell", "getprop", name])
        .output()
        .with_context(|| format!("Failed to read {name}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "getprop {name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Value of an Android setting. `namespace` is `system`, `secure` or `global`. A missing key reads
/// as `null`.
pub fn get_setting(
    adb_path: &str,
    device_serial: &str,
    namespace: &str,
    key: &str,
) -> Result<String> {
    let output = get_command(
        adb_path,
        &[
            "-s",
            device_serial,
            "shell",
            "settings",
            "get",
            namespace,
            key,
        ],
    )
    .output()
    .with_context(|| format!("Failed to read setting {namespace}/{key}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "settings get {namespace} {key} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn put_setting(
    adb_path: &str,
    device_serial: &str,
    namespace: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    let output = get_command(
        adb_path,
        &[
            "-s",
            device_serial,
            "shell",
            "settings",
            "put",
            namespace,
            key,
            value,
        ],
    )
    .output()
    .with_context(|| format!("Failed to write setting {namespace}/{key}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "settings put {namespace} {key} {value} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

pub fn grant_permission(
    adb_path: &str,
    device_serial: &str,
    application_id: &str,
    permission: &str,
) -> Result<()> {
    let output = get_command(
        adb_path,
        &[
            "-s",
            device_serial,
            "shell",
            "pm",
            "grant",
            application_id,
            permission,
        ],
    )
    .output()
    .with_context(|| format!("Failed to grant {permission} to {application_id}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(anyhow!("pm grant {permission} failed: {stdout} {stderr}"));
    }
    Ok(())
}

/// The Pico capture button only skips its screenshot when the client can write
/// `pvr.app.data.disable_camera_key`, which needs `WRITE_SECURE_SETTINGS`. Other headsets are
/// left alone.
pub fn grant_pico_capture_permission(
    adb_path: &str,
    device_serial: &str,
    application_id: &str,
) -> Result<()> {
    let manufacturer = device_property(adb_path, device_serial, "ro.product.manufacturer")?;
    if !manufacturer.eq_ignore_ascii_case("pico") {
        return Ok(());
    }
    grant_permission(
        adb_path,
        device_serial,
        application_id,
        "android.permission.WRITE_SECURE_SETTINGS",
    )
}

pub fn list_installed_packages(adb_path: &str, device_serial: &str) -> Result<HashSet<String>> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "shell", "pm", "list", "package"],
    )
    .output()
    .context("Failed to list installed packages")?;
    if !output.status.success() {
        return Err(anyhow!(
            "Cannot query installed headset apps: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let packages = text.lines().map(|l| l.replace("package:", "")).collect();

    Ok(packages)
}

////////
// Paths

/// Returns the path of a local (i.e. installed by BALVR) or OS version of `adb` if found, `None` otherwise.
pub fn get_adb_path(layout: &afs::Layout) -> Option<String> {
    let exe_name = afs::exec_fname("adb").to_owned();
    let adb_path = get_command(&exe_name, &[])
        .output()
        .is_ok()
        .then_some(exe_name);

    adb_path.or_else(|| {
        let path = layout.local_adb_exe();

        path.try_exists()
            .unwrap_or(false)
            .then(|| path.to_string_lossy().to_string())
    })
}

pub fn reverse_port(adb_path: &str, device_serial: &str, port: u16) -> Result<()> {
    let port_spec = format!("tcp:{port}");
    let output = get_command(
        adb_path,
        &["-s", device_serial, "reverse", &port_spec, &port_spec],
    )
    .output()
    .context(format!("Failed to reverse-forward port {port}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "Cannot reverse-forward port {port}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

////////
// Utility
pub fn get_uptime(adb_path: &str, device_serial: &str) -> Result<Duration> {
    let output = get_command(
        adb_path,
        &["-s", device_serial, "shell", "cat", "/proc/uptime"],
    )
    .output()
    .context("Failed to get system uptime")?;
    if !output.status.success() {
        return Err(anyhow!(
            "cat /proc/uptime failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let output_str = String::from_utf8_lossy(&output.stdout);

    let uptime_string = output_str
        .split_ascii_whitespace()
        .next()
        .context("Empty result from /proc/uptime")?;

    let uptime = f64::from_str(uptime_string).context("Cannot parse uptime into an f64")?;

    Duration::try_from_secs_f64(uptime).context("Invalid f64 value for a duration ")
}

//////////////////
// Port forwarding

pub fn list_forwarded_ports(adb_path: &str, device_serial: &str) -> Result<Vec<ForwardedPorts>> {
    let output = get_command(adb_path, &["-s", device_serial, "forward", "--list"])
        .output()
        .context(format!(
            "Failed to list forwarded ports of device {device_serial:?}"
        ))?;
    if !output.status.success() {
        return Err(anyhow!(
            "adb forward --list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let forwarded_ports = text
        .lines()
        .filter_map(parse::parse_forwarded_ports)
        .collect();

    Ok(forwarded_ports)
}

pub fn forward_port(adb_path: &str, device_serial: &str, port: u16) -> Result<()> {
    let output = get_command(
        adb_path,
        &[
            "-s",
            device_serial,
            "forward",
            &format!("tcp:{port}"),
            &format!("tcp:{port}"),
        ],
    )
    .output()
    .context(format!(
        "Failed to forward port {port:?} of device {device_serial:?}"
    ))?;
    if !output.status.success() {
        return Err(anyhow!(
            "adb forward tcp:{port} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}
