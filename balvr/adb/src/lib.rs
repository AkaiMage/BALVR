pub mod commands;
mod parse;

use balvr_common::anyhow::{Context, Result, bail};
use balvr_common::{dbg_connection, info, warn};
use balvr_session::WiredClientAutoLaunchConfig;
use balvr_system_info::{
    ClientFlavor, PACKAGE_NAME_GITHUB_DEV, PACKAGE_NAME_GITHUB_STABLE, PACKAGE_NAME_STORE,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// Pico's marketing name for the headset. `ro.product.model` (`A8110`) is shared with the consumer
/// Pico 4 in some listings, this one is not.
const PICO_PRODUCT_MODEL_PROPERTY: &str = "pxr.vendorhw.product.model";
const PICO_4_ENTERPRISE_MODEL: &str = "PICO 4 Enterprise";

/// Granted over adb so the headset does not prompt for them. `WRITE_SECURE_SETTINGS` lets the
/// capture button skip its screenshot. The others are runtime permissions the client would
/// otherwise ask for in the headset.
const PICO_4_ENTERPRISE_PERMISSIONS: [&str; 4] = [
    "android.permission.WRITE_SECURE_SETTINGS",
    "android.permission.RECORD_AUDIO",
    "com.picovr.permission.EYE_TRACKING",
    "com.picovr.permission.FACE_TRACKING",
];

/// Pico's system switches for eye and face tracking (`settings` namespace `system`, `1` is on).
/// The headset's tracking service reads them. With one off, starting that tracker opens a Pico
/// dialog asking the user to turn it on.
const PICO_TRACKING_SWITCHES: [(&str, &str); 2] = [
    ("key_et_enable", "eye tracking"),
    ("key_ft_enable", "face tracking"),
];
/// `global` setting, `1` once the user has run Pico's eye tracking calibration.
const PICO_EYE_CALIBRATED_SETTING: &str = "is_et_calibrated";

/// Cross-process ownership of the shared ADB transport. Streamers hold this for their entire
/// lifetime; the dashboard holds it only during one preparation pass. Closing the file releases
/// ownership even after a crash. Never unlink the file: other processes may have it open.
pub struct WiredOwnership {
    _file: File,
}

impl WiredOwnership {
    fn open(path: &Path) -> Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .context("Cannot open USB preparation ownership lock")
    }

    pub fn acquire_streamer() -> Result<Self> {
        let file = Self::open(&std::env::temp_dir().join("balvr-wired-ownership.lock"))?;
        file.lock()
            .context("Cannot acquire USB transport ownership")?;
        Ok(Self { _file: file })
    }

    pub fn try_dashboard() -> Result<Option<Self>> {
        Self::try_acquire(Self::open(
            &std::env::temp_dir().join("balvr-wired-ownership.lock"),
        )?)
    }

    fn try_acquire(file: File) -> Result<Option<Self>> {
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error).context("Cannot lock USB preparation"),
        }
    }
}

pub enum WiredConnectionStatus {
    Ready,
    /// `adb devices` lists no USB headset.
    NoDevice,
    AuthorizationNeeded,
    NotReady(String),
}

fn should_autolaunch(launched: Option<&str>, package: &str) -> bool {
    launched != Some(package)
}

pub struct WiredConnection {
    adb_path: String,
    /// Serial found by the latest `setup` call. The Wi-Fi lookup reuses it so it does not
    /// issue a second `adb devices` on the streaming cable.
    device_serial: Mutex<Option<String>>,
    /// The APK next to the streamer, `None` when the build did not ship one.
    bundled_client: Option<BundledClient>,
    /// `(serial, flavor, package)` whose installed client was last compared with the bundled APK.
    /// Cleared when the cable is unplugged, so plugging in again checks again.
    client_checked_serial: Mutex<Option<(String, String, String)>>,
    /// Do not reopen a client the user closed while the cable remains attached.
    launched_client: Mutex<Option<String>>,
}

struct BundledClient {
    apk_path: String,
    sha256: String,
}

impl BundledClient {
    fn load(apk_path: &Path) -> Result<Option<Self>> {
        let mut file = match File::open(apk_path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to open {}", apk_path.display()));
            }
        };
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher)
            .with_context(|| format!("Failed to read {}", apk_path.display()))?;

        Ok(Some(Self {
            apk_path: apk_path.to_string_lossy().into_owned(),
            sha256: format!("{:x}", hasher.finalize()),
        }))
    }
}

pub enum ReversePortStatus {
    /// No `adb` binary available or no USB device attached.
    NoDevice,
    /// A USB device is attached but not yet ready (e.g. waiting for USB debugging authorization).
    Pending,
    /// Reverse port forwarding is active for this device serial.
    Active(String),
}

impl WiredConnection {
    pub fn new(
        layout: &balvr_filesystem::Layout,
        download_progress_callback: impl Fn(usize, Option<usize>),
    ) -> Result<Self> {
        let adb_path = commands::require_adb(layout, download_progress_callback)?;
        let bundled_client = BundledClient::load(&layout.client_apk())?;
        Ok(Self {
            adb_path,
            device_serial: Mutex::new(None),
            bundled_client,
            client_checked_serial: Mutex::new(None),
            launched_client: Mutex::new(None),
        })
    }

    pub fn setup(
        &self,
        control_port: u16,
        stream_port: u16,
        client_type: &ClientFlavor,
        client_autolaunch: Option<WiredClientAutoLaunchConfig>,
    ) -> Result<WiredConnectionStatus> {
        self.prepare_inner(
            Some((control_port, stream_port)),
            client_type,
            client_autolaunch,
            |_| {},
        )
    }

    /// Prepares the installed app without forwarding streaming ports or requiring it in front.
    /// The caller must hold `WiredOwnership` throughout this call and construction.
    pub fn prepare(
        &self,
        client_type: &ClientFlavor,
        client_autolaunch: Option<WiredClientAutoLaunchConfig>,
        progress: impl Fn(&str),
    ) -> Result<WiredConnectionStatus> {
        self.prepare_inner(None, client_type, client_autolaunch, progress)
    }

    fn prepare_inner(
        &self,
        ports: Option<(u16, u16)>,
        client_type: &ClientFlavor,
        client_autolaunch: Option<WiredClientAutoLaunchConfig>,
        progress: impl Fn(&str),
    ) -> Result<WiredConnectionStatus> {
        let Some(device) = commands::list_devices(&self.adb_path)?
            .into_iter()
            .find(|device| {
                matches!(
                    device.connection_state,
                    Some(parse::ConnectionState::NoPermissions)
                ) || device.serial.as_ref().is_some_and(|serial| {
                    !serial.contains(':')
                        && !serial.starts_with("emulator-")
                        && !serial.contains("_adb-tls-connect")
                })
            })
        else {
            *self.device_serial.lock().unwrap() = None;
            *self.client_checked_serial.lock().unwrap() = None;
            *self.launched_client.lock().unwrap() = None;
            return Ok(WiredConnectionStatus::NoDevice);
        };
        if matches!(
            device.connection_state,
            Some(parse::ConnectionState::NoPermissions)
        ) {
            bail!(
                "USB access denied. Install the headset USB driver or configure adb USB permissions, then reconnect."
            );
        }
        let device_serial = device.serial.unwrap();
        let mut previous_serial = self.device_serial.lock().unwrap();
        if previous_serial.as_deref() != Some(&device_serial) {
            *self.client_checked_serial.lock().unwrap() = None;
            *self.launched_client.lock().unwrap() = None;
        }
        *previous_serial = Some(device_serial.clone());
        drop(previous_serial);
        match device.connection_state {
            Some(parse::ConnectionState::Unauthorized | parse::ConnectionState::Authorizing) => {
                *self.client_checked_serial.lock().unwrap() = None;
                return Ok(WiredConnectionStatus::AuthorizationNeeded);
            }
            Some(parse::ConnectionState::Device) => {}
            _ => {
                *self.client_checked_serial.lock().unwrap() = None;
                bail!(
                    "Headset is offline or not in Android mode. Wake or restart it and reconnect the USB cable."
                );
            }
        }

        if let Some((control_port, stream_port)) = ports {
            let ports = HashSet::from([control_port, stream_port]);
            let forwarded_ports: HashSet<u16> =
                commands::list_forwarded_ports(&self.adb_path, &device_serial)?
                    .into_iter()
                    .filter(|f| f.serial == device_serial)
                    .map(|f| f.local)
                    .collect();
            for port in ports.difference(&forwarded_ports) {
                commands::forward_port(&self.adb_path, &device_serial, *port)?;
            }
        }

        let flavor_key = match client_type {
            ClientFlavor::Store => "store",
            ClientFlavor::Github => "github",
            ClientFlavor::Custom(name) => name,
        };
        let cached_process = {
            let checked = self.client_checked_serial.lock().unwrap();
            checked.as_ref().and_then(|(serial, flavor, package)| {
                (serial == &device_serial && flavor == flavor_key).then(|| package.clone())
            })
        };
        let process_name = if let Some(package) = cached_process {
            package
        } else {
            progress("Checking headset app");
            // Preserve a selected store/custom client. Only the matching bundled package may
            // be installed/replaced; custom clients keep their own grants and app data.
            let selected = get_process_name(&self.adb_path, &device_serial, client_type)?;
            let updated_bundled = if selected
                .as_deref()
                .is_none_or(|package| package == bundled_client_package())
            {
                self.update_bundled_client(&device_serial, &progress)?;
                true
            } else {
                false
            };
            let resolved = if updated_bundled && selected.is_none() {
                get_process_name(&self.adb_path, &device_serial, client_type)?
            } else {
                selected
            }
            .context("No suitable BALVR client is installed. Install the selected client or select the bundled GitHub client in Advanced.")?;
            *self.client_checked_serial.lock().unwrap() = Some((
                device_serial.clone(),
                flavor_key.to_owned(),
                resolved.clone(),
            ));
            resolved
        };

        if ports.is_none()
            && (client_autolaunch.is_none()
                || !should_autolaunch(
                    self.launched_client.lock().unwrap().as_deref(),
                    &process_name,
                ))
        {
            return Ok(WiredConnectionStatus::Ready);
        }

        let process_running =
            commands::get_process_id(&self.adb_path, &device_serial, &process_name)?.is_some();
        if ports.is_none()
            && process_running
            && commands::is_activity_resumed(&self.adb_path, &device_serial, &process_name)?
        {
            // An app already in front counts as handled for this attachment. If the user
            // closes or backgrounds it later, preparation must not take focus back.
            *self.launched_client.lock().unwrap() = Some(process_name);
            return Ok(WiredConnectionStatus::Ready);
        }

        // The dashboard may foreground a running, paused client once on a new attachment.
        // Streaming keeps its existing policy: only launch when the process is absent.
        if !process_running || ports.is_none() {
            if let Some(client_autolaunch) = client_autolaunch {
                if client_autolaunch.boot_delay > 0 {
                    match commands::get_uptime(&self.adb_path, &device_serial) {
                        Ok(uptime) => {
                            if uptime < Duration::from_secs(client_autolaunch.boot_delay.into()) {
                                return Ok(WiredConnectionStatus::NotReady(
                                    "Waiting for device boot".to_owned(),
                                ));
                            }
                        }
                        Err(failure) => {
                            warn!("wired_connection: get_uptime failed with {}", failure);
                        }
                    }
                }

                progress("Opening headset app");
                commands::start_application(&self.adb_path, &device_serial, &process_name)?;
                *self.launched_client.lock().unwrap() = Some(process_name);
                if ports.is_none() {
                    return Ok(WiredConnectionStatus::Ready);
                }
                Ok(WiredConnectionStatus::NotReady(
                    "Starting BALVR client".to_owned(),
                ))
            } else {
                if ports.is_none() {
                    return Ok(WiredConnectionStatus::Ready);
                }
                Ok(WiredConnectionStatus::NotReady(
                    "BALVR client is not running".to_owned(),
                ))
            }
        } else {
            // Skip slow `adb shell dumpsys activity` on every streaming poll tick: if the client
            // is paused, it stops listening on CONTROL_PORT and TCP connect fails fast (<1 ms).
            Ok(WiredConnectionStatus::Ready)
        }
    }

    /// Whether the latest successful `adb devices` listed a USB headset. Later `setup` steps can
    /// fail (unauthorized, offline) while the cable is still attached.
    pub fn device_present(&self) -> bool {
        self.device_serial.lock().unwrap().is_some()
    }

    /// Wi-Fi address of the USB-attached headset. `None` when the cable is unplugged or Wi-Fi
    /// has no IPv4 address. Uses the serial from the last `setup` call.
    pub fn wifi_ipv4(&self) -> Result<Option<std::net::Ipv4Addr>> {
        let Some(device_serial) = self.device_serial.lock().unwrap().clone() else {
            return Ok(None);
        };

        commands::wifi_ipv4(&self.adb_path, &device_serial)
    }

    /// Best-effort `adb reverse tcp:<port> tcp:<port>` for the first USB headset, without
    /// acquiring `WiredOwnership` or downloading platform-tools. Skips re-running `adb reverse`
    /// when `last_reversed_serial` already matches the connected device.
    pub fn ensure_reverse_port(
        layout: &balvr_filesystem::Layout,
        port: u16,
        last_reversed_serial: Option<&str>,
    ) -> Result<ReversePortStatus> {
        let Some(adb_path) = commands::get_adb_path(layout) else {
            return Ok(ReversePortStatus::NoDevice);
        };
        let devices = commands::list_devices(&adb_path)?;
        let Some(device) = devices.into_iter().find(|d| {
            d.serial.as_ref().is_some_and(|serial| {
                !serial.contains(':')
                    && !serial.starts_with("emulator-")
                    && !serial.contains("_adb-tls-connect")
            })
        }) else {
            return Ok(ReversePortStatus::NoDevice);
        };
        match (device.connection_state, device.serial) {
            (Some(parse::ConnectionState::Device), Some(serial)) => {
                if last_reversed_serial != Some(serial.as_str()) {
                    commands::reverse_port(&adb_path, &serial, port)?;
                }
                Ok(ReversePortStatus::Active(serial))
            }
            _ => Ok(ReversePortStatus::Pending),
        }
    }

    /// Installs the matching bundled client on Pico 4 Enterprise, then applies its permissions.
    /// Failures propagate so neither dashboard nor streamer mistakes an old app for readiness.
    fn update_bundled_client(&self, device_serial: &str, progress: &impl Fn(&str)) -> Result<()> {
        let model =
            commands::device_property(&self.adb_path, device_serial, PICO_PRODUCT_MODEL_PROPERTY)?;
        if model != PICO_4_ENTERPRISE_MODEL {
            return Ok(());
        }
        let Some(bundled) = &self.bundled_client else {
            bail!(
                "The matching headset APK is missing from this BALVR installation. Restore the bundled client APK or reinstall BALVR, then reconnect the Pico 4 Enterprise."
            );
        };

        let package = bundled_client_package();
        let up_to_date = match commands::installed_apk_path(&self.adb_path, device_serial, package)?
        {
            Some(installed_apk) => {
                let installed_sha256 =
                    commands::file_sha256(&self.adb_path, device_serial, &installed_apk)?;
                if installed_sha256 != bundled.sha256 {
                    info!(
                        "The {package} build on the Pico 4 Enterprise differs from the bundled APK"
                    );
                }
                installed_sha256 == bundled.sha256
            }
            None => {
                info!("{package} is not installed on the Pico 4 Enterprise");
                false
            }
        };

        if up_to_date {
            dbg_connection!("wired_connection: {package} matches the bundled APK");
        } else {
            progress("Installing matching headset app");
            info!("Installing {} on the Pico 4 Enterprise", bundled.apk_path);
            self.install_bundled_client(device_serial, package, &bundled.apk_path)
                .context("Could not install the bundled client. Check headset storage and USB authorization, then reconnect.")?;
            info!("Installed {package} on the Pico 4 Enterprise");
        }

        // Runs on every check, so a matching client installed some other way gets them too.
        // Granting one that is already granted does nothing.
        progress("Enabling microphone, eye and face permissions");
        for permission in PICO_4_ENTERPRISE_PERMISSIONS {
            commands::grant_permission(&self.adb_path, device_serial, package, permission)
                .with_context(|| {
                    format!(
                        "Could not grant {permission}. Check headset permissions and reconnect."
                    )
                })?;
        }

        self.enable_pico_tracking(device_serial);

        Ok(())
    }

    /// Turns on Pico's eye and face tracking switches, so the client starts its trackers without
    /// a Pico dialog. Calibration cannot be run over adb, so a missing one is only logged.
    fn enable_pico_tracking(&self, device_serial: &str) {
        for (key, name) in PICO_TRACKING_SWITCHES {
            let result = commands::get_setting(&self.adb_path, device_serial, "system", key)
                .and_then(|value| {
                    if value == "1" {
                        return Ok(false);
                    }
                    commands::put_setting(&self.adb_path, device_serial, "system", key, "1")?;
                    Ok(true)
                });
            match result {
                Ok(true) => info!("Turned on Pico {name}"),
                Ok(false) => {
                    dbg_connection!("wired_connection: Pico {name} is on");
                }
                Err(e) => warn!("Could not turn on Pico {name}: {e:?}"),
            }
        }

        match commands::get_setting(
            &self.adb_path,
            device_serial,
            "global",
            PICO_EYE_CALIBRATED_SETTING,
        ) {
            Ok(value) if value == "1" => (),
            Ok(_) => warn!(
                "Pico eye tracking is not calibrated. Run the calibration in the headset settings"
            ),
            Err(e) => warn!("Could not read the Pico eye tracking calibration: {e:?}"),
        }
    }

    fn install_bundled_client(
        &self,
        device_serial: &str,
        package: &str,
        apk_path: &str,
    ) -> Result<()> {
        let Err(e) = commands::install_package(&self.adb_path, device_serial, apk_path) else {
            return Ok(());
        };
        // A build signed with another key cannot replace the installed one in place. That
        // install also loses the headset app's saved data.
        if !format!("{e:#}").contains("INSTALL_FAILED_UPDATE_INCOMPATIBLE") {
            return Err(e);
        }
        warn!("The installed {package} is signed with another key. Uninstalling it first");
        commands::uninstall_package(&self.adb_path, device_serial, package)?;
        commands::install_package(&self.adb_path, device_serial, apk_path)
    }
}

/// Package id of the APK that the build places next to the streamer: the GitHub id of this
/// build's release channel.
fn bundled_client_package() -> &'static str {
    if balvr_common::is_stable() {
        PACKAGE_NAME_GITHUB_STABLE
    } else {
        PACKAGE_NAME_GITHUB_DEV
    }
}

pub fn get_process_name(
    adb_path: &str,
    device_serial: &str,
    flavor: &ClientFlavor,
) -> Result<Option<String>> {
    let fallbacks = match flavor {
        ClientFlavor::Store => {
            if balvr_common::is_stable() {
                vec![PACKAGE_NAME_STORE, PACKAGE_NAME_GITHUB_STABLE]
            } else {
                vec![PACKAGE_NAME_GITHUB_DEV]
            }
        }
        ClientFlavor::Github => {
            if balvr_common::is_stable() {
                vec![PACKAGE_NAME_GITHUB_STABLE, PACKAGE_NAME_STORE]
            } else {
                vec![PACKAGE_NAME_GITHUB_DEV]
            }
        }
        ClientFlavor::Custom(name) => {
            if balvr_common::is_stable() {
                vec![name, PACKAGE_NAME_STORE, PACKAGE_NAME_GITHUB_STABLE]
            } else {
                vec![name, PACKAGE_NAME_GITHUB_DEV]
            }
        }
    };

    let installed = commands::list_installed_packages(adb_path, device_serial)?;
    for name in fallbacks {
        if installed.contains(name) {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_excludes_other_handles_and_releases_on_drop() {
        let path = std::env::temp_dir().join(format!(
            "balvr-wired-ownership-test-{}.lock",
            std::process::id()
        ));
        let first = WiredOwnership::try_acquire(WiredOwnership::open(&path).unwrap())
            .unwrap()
            .unwrap();
        assert!(
            WiredOwnership::try_acquire(WiredOwnership::open(&path).unwrap())
                .unwrap()
                .is_none()
        );
        drop(first);
        let next = WiredOwnership::try_acquire(WiredOwnership::open(&path).unwrap())
            .unwrap()
            .unwrap();
        assert!(
            WiredOwnership::try_acquire(WiredOwnership::open(&path).unwrap())
                .unwrap()
                .is_none()
        );
        drop(next);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dashboard_opens_each_selected_client_only_once_per_attachment() {
        assert!(should_autolaunch(None, "balvr.client.dev"));
        // Both launching and finding the app already foregrounded mark it handled.
        assert!(!should_autolaunch(
            Some("balvr.client.dev"),
            "balvr.client.dev"
        ));
        assert!(should_autolaunch(Some("balvr.client.dev"), "custom.client"));
    }
}
