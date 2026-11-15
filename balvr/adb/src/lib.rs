pub mod commands;
mod parse;

use balvr_common::anyhow::{Context, Result};
use balvr_common::{dbg_connection, error, info, warn};
use balvr_session::WiredClientAutoLaunchConfig;
use balvr_system_info::{
    ClientFlavor, PACKAGE_NAME_GITHUB_DEV, PACKAGE_NAME_GITHUB_STABLE, PACKAGE_NAME_STORE,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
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

pub enum WiredConnectionStatus {
    Ready,
    /// `adb devices` lists no USB headset.
    NoDevice,
    NotReady(String),
}

pub struct WiredConnection {
    adb_path: String,
    /// Serial found by the latest `setup` call. The Wi-Fi lookup reuses it so it does not
    /// issue a second `adb devices` on the streaming cable.
    device_serial: Mutex<Option<String>>,
    /// The APK next to the streamer, `None` when the build did not ship one.
    bundled_client: Option<BundledClient>,
    /// Serial whose installed client was last compared with the bundled APK. Cleared when the
    /// cable is unplugged, so plugging in again checks again.
    client_checked_serial: Mutex<Option<String>>,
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

impl WiredConnection {
    pub fn new(
        layout: &balvr_filesystem::Layout,
        download_progress_callback: impl Fn(usize, Option<usize>),
    ) -> Result<Self> {
        let adb_path = commands::require_adb(layout, download_progress_callback)?;
        let bundled_client = BundledClient::load(&layout.client_apk()).unwrap_or_else(|e| {
            error!("Bundled client APK is unusable: {e:?}");
            None
        });

        Ok(Self {
            adb_path,
            device_serial: Mutex::new(None),
            bundled_client,
            client_checked_serial: Mutex::new(None),
        })
    }

    pub fn setup(
        &self,
        control_port: u16,
        stream_port: u16,
        client_type: &ClientFlavor,
        client_autolaunch: Option<WiredClientAutoLaunchConfig>,
    ) -> Result<WiredConnectionStatus> {
        let Some(device_serial) = commands::list_devices(&self.adb_path)?
            .into_iter()
            .filter_map(|d| d.serial)
            .find(|s| !s.starts_with("127.0.0.1"))
        else {
            *self.device_serial.lock().unwrap() = None;
            *self.client_checked_serial.lock().unwrap() = None;
            return Ok(WiredConnectionStatus::NoDevice);
        };
        *self.device_serial.lock().unwrap() = Some(device_serial.clone());

        let ports = HashSet::from([control_port, stream_port]);
        let forwarded_ports: HashSet<u16> =
            commands::list_forwarded_ports(&self.adb_path, &device_serial)?
                .into_iter()
                .map(|f| f.local)
                .collect();
        let missing_ports = ports.difference(&forwarded_ports);
        for port in missing_ports {
            commands::forward_port(&self.adb_path, &device_serial, *port)?;
            dbg_connection!(
                "setup_wired_connection: Forwarded port {port} of device {device_serial}"
            );
        }

        // Port forwarding succeeded, so the device is authorized and online.
        let client_checked =
            self.client_checked_serial.lock().unwrap().as_deref() == Some(device_serial.as_str());
        if !client_checked {
            self.update_bundled_client(&device_serial)?;
            *self.client_checked_serial.lock().unwrap() = Some(device_serial.clone());
        }

        let Some(process_name) = get_process_name(&self.adb_path, &device_serial, client_type)
        else {
            return Ok(WiredConnectionStatus::NotReady(
                "No suitable BALVR client is installed".to_owned(),
            ));
        };

        if commands::get_process_id(&self.adb_path, &device_serial, &process_name)?.is_none() {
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

                commands::start_application(&self.adb_path, &device_serial, &process_name)?;
                Ok(WiredConnectionStatus::NotReady(
                    "Starting BALVR client".to_owned(),
                ))
            } else {
                Ok(WiredConnectionStatus::NotReady(
                    "BALVR client is not running".to_owned(),
                ))
            }
        } else if !commands::is_activity_resumed(&self.adb_path, &device_serial, &process_name)? {
            Ok(WiredConnectionStatus::NotReady(
                "BALVR client is paused".to_owned(),
            ))
        } else {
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

    /// Installs the bundled APK on a Pico 4 Enterprise that has no client or a different build
    /// of it, then grants the client's permissions and turns on Pico eye and face tracking. Fails
    /// only when the headset cannot be queried, so the next `setup` retries. A failed install is
    /// logged and not retried until the cable is plugged in again.
    fn update_bundled_client(&self, device_serial: &str) -> Result<()> {
        let model =
            commands::device_property(&self.adb_path, device_serial, PICO_PRODUCT_MODEL_PROPERTY)?;
        if model != PICO_4_ENTERPRISE_MODEL {
            return Ok(());
        }
        let Some(bundled) = &self.bundled_client else {
            warn!("A Pico 4 Enterprise is connected, but no client APK ships with this streamer");
            return Ok(());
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
            info!("Installing {} on the Pico 4 Enterprise", bundled.apk_path);
            if let Err(e) = self.install_bundled_client(device_serial, package, &bundled.apk_path)
            {
                error!("Could not install the bundled client: {e:?}");
                return Ok(());
            }
            info!("Installed {package} on the Pico 4 Enterprise");
        }

        // Runs on every check, so a matching client installed some other way gets them too.
        // Granting one that is already granted does nothing.
        for permission in PICO_4_ENTERPRISE_PERMISSIONS {
            if let Err(e) =
                commands::grant_permission(&self.adb_path, device_serial, package, permission)
            {
                warn!("Could not grant {permission} to {package}: {e:?}");
            }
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

impl Drop for WiredConnection {
    fn drop(&mut self) {
        dbg_connection!("wired_connection: Killing ADB server");
        if let Err(e) = commands::kill_server(&self.adb_path) {
            error!("{e:?}");
        }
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
) -> Option<String> {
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

    fallbacks
        .iter()
        .find(|name| {
            commands::is_package_installed(adb_path, device_serial, name)
                .is_ok_and(|installed| installed)
        })
        .map(|name| (*name).to_string())
}
