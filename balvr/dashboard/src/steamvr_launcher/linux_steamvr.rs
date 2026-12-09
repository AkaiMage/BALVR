use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use balvr_common::{
    anyhow::{Result, bail},
    debug, error, info, warn,
};
use sysinfo::Process;

/// SteamVR's `vrmonitor` ships Qt5 `libQt5Network.so.5`, which `dlopen`s `libssl.so.1.0.0` and
/// falls back to `libssl.so`. On distros with OpenSSL 3/4 (e.g. Fedora/Bazzite), that fallback
/// loads an incompatible OpenSSL and segfaults `vrmonitor` on startup when launched directly
/// outside the Steam Runtime. Expose only Steam's `libssl.so.1.0.0` and `libcrypto.so.1.0.0`
/// via an isolated symlink directory so `vrmonitor` loads OpenSSL 1.0 without shadowing any
/// other host libraries.
pub fn configure_vrmonitor_env(command: &mut Command, steamvr_root_dir: &Path) {
    const SSL_LIBS: [&str; 2] = ["libssl.so.1.0.0", "libcrypto.so.1.0.0"];

    let mut candidates = Vec::new();
    if let Some(common_dir) = steamvr_root_dir.parent() {
        candidates.push(common_dir.join("LegacySteamRuntime/steam-runtime/lib/x86_64-linux-gnu"));
    }
    if let Some(steam_dir) = steamvr_root_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
    {
        candidates.push(steam_dir.join("ubuntu12_32/steam-runtime/lib/x86_64-linux-gnu"));
    }

    let Some(runtime_lib_dir) = candidates
        .into_iter()
        .find(|dir| SSL_LIBS.iter().all(|lib| dir.join(lib).is_file()))
    else {
        return;
    };

    let shim_dir: PathBuf = std::env::temp_dir().join("balvr-vrmonitor-ssl10");
    if let Err(e) = fs::create_dir_all(&shim_dir) {
        warn!("Could not create vrmonitor OpenSSL shim dir: {e}");
        return;
    }

    for lib in SSL_LIBS {
        let link = shim_dir.join(lib);
        let target = runtime_lib_dir.join(lib);
        if fs::read_link(&link).ok().as_deref() != Some(target.as_path()) {
            let _ = fs::remove_file(&link);
            if let Err(e) = unix_fs::symlink(&target, &link) {
                warn!("Could not link {lib} for vrmonitor: {e}");
                return;
            }
        }
    }

    let mut paths = vec![shim_dir];
    if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        command.env("LD_LIBRARY_PATH", joined);
    }
}

pub fn launch_steamvr_with_steam() {
    if let Err(e) = super::spawn_and_reap(Command::new("steam").args(["steam://rungameid/250820"]))
    {
        error!("Failed to launch SteamVR through Steam: {e}");
    }
}

pub fn terminate_process(process: &Process) {
    process.kill_with(sysinfo::Signal::Term);
}

// Release BALVR wraps SteamVR's vrcompositor to inject its capture layer, and
// nothing removes that wrap when switching to this build. Direct mode drives
// the display itself and must not run behind the wrapper, with it in place
// SteamVR finds no HMD and fails with errors like 108. Undo it on every
// launch so a stale wrap from a previous install cannot break this one.
pub fn maybe_unwrap_vrcompositor_launcher() -> Result<()> {
    let steamvr_bin_dir = balvr_server_io::steamvr_root_dir()?
        .join("bin")
        .join("linux64");
    let launcher_path = steamvr_bin_dir.join("vrcompositor");

    // Not a symlink means nothing wrapped it, so there is nothing to undo.
    if fs::read_link(&launcher_path).is_err() {
        debug!("vrcompositor is not wrapped, nothing to undo");
        return Ok(());
    }

    // Newer builds move the real binary into an balvr subdirectory, older ones
    // rename it in place. Handle both so any install can be recovered.
    let candidates = [
        balvr_filesystem::original_vrcompositor_path(&steamvr_bin_dir),
        steamvr_bin_dir.join("vrcompositor.real"),
    ];
    let Some(real_path) = candidates.into_iter().find(|path| path.is_file()) else {
        bail!(
            "vrcompositor is a symlink but Valve's binary could not be found next to it. \
            Verify integrity of SteamVR files to restore it."
        );
    };

    fs::remove_file(&launcher_path)?;
    fs::rename(&real_path, &launcher_path)?;

    info!(
        "Removed a leftover vrcompositor wrapper and restored {}",
        launcher_path.display()
    );

    Ok(())
}

#[derive(PartialEq)]
enum DeviceInfo {
    Nvidia,
    Amd {
        device_type: ash::vk::PhysicalDeviceType,
    },
    Intel {
        device_type: ash::vk::PhysicalDeviceType,
    },
    Unknown,
}

fn enumerate_vulkan_gpus() -> Vec<(String, DeviceInfo)> {
    use ash::vk;
    use std::ffi::CStr;

    let Ok(entry) = (unsafe { ash::Entry::load() }) else {
        return Vec::new();
    };
    let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let Ok(instance) = (unsafe { entry.create_instance(&create_info, None) }) else {
        return Vec::new();
    };

    let result = unsafe { instance.enumerate_physical_devices() }
        .unwrap_or_default()
        .into_iter()
        .filter_map(|pdev| {
            let props = unsafe { instance.get_physical_device_properties(pdev) };
            let dev_type = props.device_type;
            if dev_type != vk::PhysicalDeviceType::DISCRETE_GPU
                && dev_type != vk::PhysicalDeviceType::INTEGRATED_GPU
            {
                return None;
            }
            let driver_name = if props.api_version >= vk::API_VERSION_1_2 {
                let mut driver_props = vk::PhysicalDeviceDriverProperties::default();
                let mut props2 =
                    vk::PhysicalDeviceProperties2::default().push_next(&mut driver_props);
                unsafe { instance.get_physical_device_properties2(pdev, &mut props2) };
                unsafe { CStr::from_ptr(driver_props.driver_name.as_ptr()) }
                    .to_string_lossy()
                    .into_owned()
            } else {
                String::new()
            };
            let vendor = match props.vendor_id {
                0x10de => DeviceInfo::Nvidia,
                0x1002 => DeviceInfo::Amd {
                    device_type: dev_type,
                },
                0x8086 => DeviceInfo::Intel {
                    device_type: dev_type,
                },
                _ => DeviceInfo::Unknown,
            };
            Some((driver_name, vendor))
        })
        .collect();

    unsafe { instance.destroy_instance(None) };
    result
}

pub fn linux_hardware_checks() {
    let device_infos = enumerate_vulkan_gpus();
    linux_gpu_checks(&device_infos);
    linux_encoder_checks(&device_infos);
}

fn linux_gpu_checks(device_infos: &[(String, DeviceInfo)]) {
    use ash::vk::PhysicalDeviceType;

    let have_intel_igpu = device_infos.iter().any(|gpu| {
        gpu.1
            == DeviceInfo::Intel {
                device_type: PhysicalDeviceType::INTEGRATED_GPU,
            }
    });
    debug!("have_intel_igpu: {}", have_intel_igpu);
    let have_amd_igpu = device_infos.iter().any(|gpu| {
        gpu.1
            == DeviceInfo::Amd {
                device_type: PhysicalDeviceType::INTEGRATED_GPU,
            }
    });
    debug!("have_amd_igpu: {}", have_amd_igpu);

    let have_igpu = have_intel_igpu || have_amd_igpu;
    debug!("have_igpu: {}", have_igpu);

    let have_nvidia_dgpu = device_infos.iter().any(|gpu| gpu.1 == DeviceInfo::Nvidia);
    debug!("have_nvidia_dgpu: {}", have_nvidia_dgpu);

    let have_amd_dgpu = device_infos.iter().any(|gpu| {
        gpu.1
            == DeviceInfo::Amd {
                device_type: PhysicalDeviceType::DISCRETE_GPU,
            }
    });
    debug!("have_amd_dgpu: {}", have_amd_dgpu);

    if have_amd_igpu || have_amd_dgpu {
        let is_any_amd_driver_invalid = device_infos.iter().any(|gpu| {
            info!("Driver name: {}", gpu.0);
            matches!(
                gpu.0.as_str(),
                "AMD proprietary driver" | "AMD open-source driver" // AMDGPU-Pro | AMDVLK
            )
        });
        if is_any_amd_driver_invalid {
            error!(
                "Amdvlk or amdgpu-pro vulkan drivers detected, SteamVR may not function properly. \
            Please remove them or make them unavailable for SteamVR and games you're trying to launch."
            )
        }
    }

    let have_intel_dgpu = device_infos.iter().any(|gpu| {
        gpu.1
            == DeviceInfo::Intel {
                device_type: PhysicalDeviceType::DISCRETE_GPU,
            }
    });
    debug!("have_intel_dgpu: {}", have_intel_dgpu);

    let steamvr_root_dir = match balvr_server_io::steamvr_root_dir() {
        Ok(dir) => dir,
        Err(e) => {
            error!(
                "Couldn't find OpenVR or SteamVR files. \
                Please make sure you have installed and ran SteamVR at least once. \
                Or if you're using Flatpak Steam, make sure to use the BALVR dashboard from the Flatpak. {e}"
            );
            return;
        }
    };

    let vrmonitor_path_string = steamvr_root_dir
        .join("bin")
        .join("vrmonitor.sh")
        .into_os_string()
        .into_string()
        .unwrap();
    debug!("vrmonitor_path: {}", vrmonitor_path_string);

    let steamvr_opts = "For functioning VR you need to put the following line into SteamVR's launch options and restart it:";
    let game_opts = "And this similar line to the launch options of ALL games that you're trying to launch from steam:";

    let mut vrmonitor_path_written = false;
    if have_igpu {
        if have_nvidia_dgpu {
            let base_path = "/usr/share/vulkan/icd.d/nvidia_icd";
            let nvidia_vk_override_path = if Path::new(&format!("{base_path}.json")).exists() {
                format!("VK_DRIVER_FILES={base_path}.json")
            } else if Path::new(&format!("{base_path}.x86_64.json")).exists() {
                format!("VK_DRIVER_FILES={base_path}.x86_64.json")
            } else {
                "__VK_LAYER_NV_optimus=NVIDIA_only".to_string()
            };
            let nv_options = format!(
                "__GLX_VENDOR_LIBRARY_NAME=nvidia __NV_PRIME_RENDER_OFFLOAD=1 {nvidia_vk_override_path}"
            );

            warn!("{steamvr_opts}\n{nv_options} {vrmonitor_path_string} %command%");
            warn!("{game_opts}\n{nv_options} %command%");

            vrmonitor_path_written = true;
        } else if have_intel_dgpu || have_amd_dgpu {
            warn!("{steamvr_opts}\nDRI_PRIME=1 {vrmonitor_path_string} %command%");
            warn!("{game_opts}\nDRI_PRIME=1 %command%");
            vrmonitor_path_written = true;
        } else {
            warn!(
                "Beware, using just integrated graphics might lead to very poor performance in SteamVR and VR games."
            );
        }
    }
    if !vrmonitor_path_written {
        warn!(
            "Make sure you have put the following line in your SteamVR launch options and restart it:\n\
            {vrmonitor_path_string} %command%"
        )
    }
}

fn linux_encoder_checks(device_infos: &[(String, DeviceInfo)]) {
    for device_info in device_infos {
        match device_info.1 {
            DeviceInfo::Nvidia => {
                match nvml_wrapper::Nvml::init() {
                    Ok(nvml) => {
                        let device_count = nvml.device_count().unwrap();
                        debug!("nvml device count: {}", device_count);
                        // fixme: on multi-gpu nvidia system will do it twice,
                        for index in 0..device_count {
                            match nvml.device_by_index(index) {
                                Ok(device) => {
                                    debug!("nvml device name: {}", device.name().unwrap());
                                    probe_nvenc_encoder_profile(
                                        &device,
                                        nvml_wrapper::enum_wrappers::device::EncoderType::H264,
                                        "H264",
                                    );
                                    probe_nvenc_encoder_profile(
                                        &device,
                                        nvml_wrapper::enum_wrappers::device::EncoderType::HEVC,
                                        "HEVC",
                                    );
                                    // todo: probe for AV1 when will be available in nvml-wrapper
                                }
                                Err(e) => {
                                    error!("Failed to acquire NVML device with error: {}", e)
                                }
                            }
                        }
                    }
                    Err(e) => {
                        balvr_common::show_e(format!("Can't initialize NVML engine, error: {e}."))
                    }
                }
            }
            DeviceInfo::Amd { device_type: _ } | DeviceInfo::Intel { device_type: _ } => {
                let libva_display_open = libva::Display::open();
                if let Some(libva_display) = libva_display_open {
                    if let Ok(vendor_string) = libva_display.query_vendor_string() {
                        info!("GPU Encoder vendor: {}", vendor_string);
                    }
                    probe_libva_encoder_profile(
                        &libva_display,
                        libva::VAProfile::VAProfileH264Main,
                        "H264",
                        true,
                    );
                    probe_libva_encoder_profile(
                        &libva_display,
                        libva::VAProfile::VAProfileHEVCMain,
                        "HEVC",
                        true,
                    );
                    probe_libva_encoder_profile(
                        &libva_display,
                        libva::VAProfile::VAProfileAV1Profile0,
                        "AV1",
                        false,
                    );
                } else {
                    balvr_common::show_e(
                        "Couldn't find VA-API runtime on system, \
                        you are unlikely to have hardware encoding. \
                        Please install the VA-API runtime for your distribution \
                        and make sure it works.",
                    );
                }
            }
            _ => balvr_common::show_e(
                "Couldn't determine gpu for hardware encoding. \
            You will likely fallback to software encoding.",
            ),
        }
    }
}

fn probe_nvenc_encoder_profile(
    device: &nvml_wrapper::Device,
    encoder_type: nvml_wrapper::enum_wrappers::device::EncoderType,
    profile_name: &str,
) {
    match device.encoder_capacity(encoder_type) {
        Ok(_) => {
            info!("GPU supports {} profile.", profile_name);
        }
        Err(e) => {
            if matches!(e, nvml_wrapper::error::NvmlError::NotSupported) {
                balvr_common::show_e(format!(
                    "Your NVIDIA gpu doesn't support {profile_name}. Please make sure CUDA is installed properly. Error: {e}"
                ))
            } else {
                error!("{}", e)
            }
        }
    }
}

fn probe_libva_encoder_profile(
    libva_display: &std::rc::Rc<libva::Display>,
    profile_type: libva::VAProfile::Type,
    profile_name: &str,
    is_critical: bool,
) {
    let profile_probe = libva_display.query_config_entrypoints(profile_type);
    let mut message = String::new();
    if profile_probe.is_err() {
        message = format!("Couldn't find {profile_name} encoder.");
    } else if let Ok(profile) = profile_probe {
        if profile.is_empty() {
            message = format!("{profile_name} profile entrypoint is empty.");
        } else if !profile.contains(&libva::VAEntrypoint::VAEntrypointEncSlice) {
            message = format!("{profile_name} profile does not contain encoding entrypoint.");
        }
    }
    if !message.is_empty() {
        if is_critical {
            error!("{} Your gpu may not suport encoding with this.", message);
        } else {
            info!(
                "{}
                Your gpu may not suport encoding with this. \
            If you're not using this encoder, ignore this message.",
                message
            );
        }
    }
}
