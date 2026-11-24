//! Manages automatic startup of the BALVR background agent at Windows logon
//! (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).

use balvr_common::anyhow::Result;

#[cfg(windows)]
mod imp {
    use balvr_common::anyhow::{Context, Result, anyhow};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows::core::PCWSTR;

    const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const VALUE_NAME: &str = "BALVR";

    fn wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn desired_command() -> Result<String> {
        let exe = std::env::current_exe().context("Failed to locate dashboard executable")?;
        Ok(format!("\"{}\" --background", exe.display()))
    }

    pub fn is_enabled() -> bool {
        let subkey = wide_null(RUN_SUBKEY);
        let value_name = wide_null(VALUE_NAME);
        let mut hkey = HKEY::default();
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if opened.is_err() {
            return false;
        }
        let mut data_len = 0u32;
        let query = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                None,
                None,
                None,
                Some(&mut data_len),
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        query.is_ok() && data_len > 0
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let subkey = wide_null(RUN_SUBKEY);
        let value_name = wide_null(VALUE_NAME);
        let mut hkey = HKEY::default();
        unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
        }
        .ok()
        .map_err(|e| anyhow!("Failed to open HKCU Run key: {e}"))?;

        let result = if enabled {
            let cmd = desired_command()?;
            let wide = wide_null(&cmd);
            let bytes =
                unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
            unsafe {
                RegSetValueExW(
                    hkey,
                    PCWSTR(value_name.as_ptr()),
                    Some(0),
                    REG_SZ,
                    Some(bytes),
                )
            }
            .ok()
            .map_err(|e| anyhow!("Failed to write HKCU Run value: {e}"))
        } else {
            match unsafe { RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr())) }.ok() {
                Ok(()) => Ok(()),
                // Missing value already means disabled.
                Err(_) => Ok(()),
            }
        };

        unsafe {
            let _ = RegCloseKey(hkey);
        }

        result
    }
}

#[cfg(not(windows))]
mod imp {
    use balvr_common::anyhow::Result;

    pub fn is_enabled() -> bool {
        false
    }

    pub fn set_enabled(_enabled: bool) -> Result<()> {
        Ok(())
    }
}

pub fn is_enabled() -> bool {
    imp::is_enabled()
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    imp::set_enabled(enabled)
}
