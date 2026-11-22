use balvr_common::anyhow::{Result, bail};
use cpal::{Device, platform::DeviceInner};
use rodio::DeviceTrait;
use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::HANDLE,
        Media::Audio::{
            DEVICE_STATE_ACTIVE, Endpoints::IAudioEndpointVolume, IMMDevice, IMMDeviceEnumerator,
            MMDeviceEnumerator, eCapture, eCommunications, eConsole, eMultimedia, eRender,
        },
        System::{
            Com::{self, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ},
            Threading::{
                AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentThread,
                SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
            },
        },
    },
    core::{GUID, HRESULT, PCWSTR, w},
};

/// The calling thread's place in the "Pro Audio" scheduling class, held until this drops.
pub struct AudioThreadPriority(Option<HANDLE>);

impl Drop for AudioThreadPriority {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            unsafe { AvRevertMmThreadCharacteristics(handle).ok() };
        }
    }
}

/// Runs the calling thread at time-critical priority in the multimedia scheduler's "Pro Audio"
/// class, ahead of the game's threads, while the returned guard lives.
pub fn raise_audio_thread_priority() -> AudioThreadPriority {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL).ok();
        let mut task_index = 0;
        AudioThreadPriority(AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index).ok())
    }
}

fn get_windows_device(device: &Device) -> Result<IMMDevice> {
    let device_name = device.name()?;

    unsafe {
        // This will fail the second time is called, ignore the error
        Com::CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok();

        let imm_device_enumerator: IMMDeviceEnumerator =
            Com::CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

        let direction = if device.supports_output() {
            eRender
        } else {
            eCapture
        };
        let imm_device_collection =
            imm_device_enumerator.EnumAudioEndpoints(direction, DEVICE_STATE_ACTIVE)?;

        for i in 0..imm_device_collection.GetCount()? {
            let imm_device = imm_device_collection.Item(i)?;

            let imm_device_name = imm_device
                .OpenPropertyStore(STGM_READ)?
                .GetValue(&PKEY_Device_FriendlyName)?
                .to_string();

            if imm_device_name == device_name {
                return Ok(imm_device);
            }
        }

        bail!("No device found with specified name")
    }
}

pub fn get_windows_device_id(device: &Device) -> Result<String> {
    unsafe {
        let imm_device = get_windows_device(device)?;

        let id_str_ptr = imm_device.GetId()?;
        let id_str = id_str_ptr.to_string()?;
        Com::CoTaskMemFree(Some(id_str_ptr.0 as _));

        Ok(id_str)
    }
}

// device must be an output device
pub fn set_mute_windows_device(device: &Device, mute: bool) -> Result<()> {
    unsafe {
        let imm_device = get_windows_device(device)?;

        let endpoint_volume = imm_device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)?;

        endpoint_volume.SetMute(mute, &GUID::zeroed())?;
    }

    Ok(())
}

// device must be an output device
pub fn is_windows_device_muted(device: &Device) -> Result<bool> {
    unsafe {
        let imm_device = get_windows_device(device)?;

        let endpoint_volume = imm_device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)?;

        Ok(endpoint_volume.GetMute()?.as_bool())
    }
}

pub fn is_same_device(device1: &Device, device2: &Device) -> bool {
    let DeviceInner::Wasapi(dev1) = device1.as_inner();
    let DeviceInner::Wasapi(dev2) = device2.as_inner();

    dev1 == dev2
}

/// Returns the Windows `IMMDevice` ID of the current default playback (`is_output = true`) or
/// recording (`is_output = false`) endpoint.
pub fn get_default_windows_device_id(is_output: bool) -> Result<String> {
    unsafe {
        Com::CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok();
        let enumerator: IMMDeviceEnumerator =
            Com::CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let direction = if is_output { eRender } else { eCapture };
        let device = enumerator.GetDefaultAudioEndpoint(direction, eConsole)?;
        let id_ptr = device.GetId()?;
        let id = id_ptr.to_string()?;
        Com::CoTaskMemFree(Some(id_ptr.0 as _));
        Ok(id)
    }
}

/// Finds an active Windows `IMMDevice` whose friendly name contains `name_substring` (case-
/// insensitive) and returns its endpoint ID string.
pub fn find_windows_device_id_by_substring(
    name_substring: &str,
    is_output: bool,
) -> Result<String> {
    let needle = name_substring.to_lowercase();
    unsafe {
        Com::CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok();
        let enumerator: IMMDeviceEnumerator =
            Com::CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let direction = if is_output { eRender } else { eCapture };
        let collection = enumerator.EnumAudioEndpoints(direction, DEVICE_STATE_ACTIVE)?;

        for i in 0..collection.GetCount()? {
            let device = collection.Item(i)?;
            let name = device
                .OpenPropertyStore(STGM_READ)?
                .GetValue(&PKEY_Device_FriendlyName)?
                .to_string();
            if name.to_lowercase().contains(&needle) {
                let id_ptr = device.GetId()?;
                let id = id_ptr.to_string()?;
                Com::CoTaskMemFree(Some(id_ptr.0 as _));
                return Ok(id);
            }
        }
        bail!("No active Windows audio endpoint matching \"{name_substring}\"")
    }
}

/// Switches the Windows default audio endpoint (Console, Multimedia, and Communications roles)
/// using the standard `CPolicyConfigClient` / `IPolicyConfig::SetDefaultEndpoint` COM interface.
pub fn set_default_windows_audio_device(device_id: &str) -> Result<()> {
    // CLSID_CPolicyConfigClient = {870af99c-171d-4f9e-af0d-e63df40c2bc9}
    const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    // IID_IPolicyConfig = {f8679f50-850a-41cf-9c72-430f290290c8}
    const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

    #[repr(C)]
    struct IPolicyConfigVtbl {
        // IUnknown (0..2)
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
        // IPolicyConfig (3..12)
        _reserved: [usize; 10],
        // 13: SetDefaultEndpoint(PCWSTR wszDeviceId, ERole eRole)
        set_default_endpoint:
            unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, i32) -> HRESULT,
    }

    #[repr(C)]
    struct IPolicyConfigRaw {
        vtbl: *const IPolicyConfigVtbl,
    }

    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe {
        Com::CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok();

        let mut raw_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let hr =
            windows::Win32::System::Com::CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL)
                .and_then(|unk: windows::core::IUnknown| {
                    let mut iface: *mut std::ffi::c_void = std::ptr::null_mut();
                    let qhr = (windows::core::Interface::vtable(&unk).QueryInterface)(
                        windows::core::Interface::as_raw(&unk),
                        &IID_POLICY_CONFIG,
                        &mut iface,
                    );
                    if qhr.is_ok() {
                        raw_ptr = iface;
                        Ok(())
                    } else {
                        Err(windows::core::Error::from(qhr))
                    }
                });
        hr?;

        let obj = raw_ptr as *mut IPolicyConfigRaw;
        let vtbl = &*(*obj).vtbl;
        let mut last_err = None;
        for role in [eConsole.0, eMultimedia.0, eCommunications.0] {
            let res = (vtbl.set_default_endpoint)(raw_ptr, PCWSTR(wide.as_ptr()), role);
            if res.is_err() {
                last_err = Some(windows::core::Error::from(res));
            }
        }
        (vtbl.release)(raw_ptr);

        if let Some(err) = last_err {
            return Err(err.into());
        }
    }
    Ok(())
}

/// RAII guard that switches the Windows default playback or recording device on creation and
/// restores the previous default device when dropped.
pub struct DefaultAudioDeviceGuard {
    previous_id: Option<String>,
    label: &'static str,
}

impl DefaultAudioDeviceGuard {
    pub fn switch_to(target_id: &str, is_output: bool) -> Self {
        let label = if is_output { "playback" } else { "recording" };
        let previous_id = get_default_windows_device_id(is_output).ok();
        if previous_id.as_deref() == Some(target_id) {
            return Self {
                previous_id: None,
                label,
            };
        }
        if let Err(e) = set_default_windows_audio_device(target_id) {
            balvr_common::warn!("Failed to switch default Windows {label} device: {e}");
            return Self {
                previous_id: None,
                label,
            };
        }
        balvr_common::info!("Switched Windows default {label} device to BALVR Headset");
        Self { previous_id, label }
    }
}

impl Drop for DefaultAudioDeviceGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.previous_id.take() {
            if let Err(e) = set_default_windows_audio_device(&prev) {
                balvr_common::warn!(
                    "Failed to restore previous Windows {} device: {e}",
                    self.label
                );
            } else {
                balvr_common::info!("Restored previous Windows default {} device", self.label);
            }
        }
    }
}
