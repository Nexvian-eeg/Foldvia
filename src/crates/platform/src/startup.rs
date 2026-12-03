//! The per-user Windows Run value is the authority; generic settings saves do
//! not modify it. No elevation, scheduled task, service or second preference.
use crate::PlatformError;
pub fn enabled() -> Result<bool, PlatformError> {
    #[cfg(windows)]
    {
        let expected = native::command()?;
        native::read(native::RUN)
            .map(|value| value == Some(expected))
            .map_err(|e| PlatformError::Native(e.to_string()))
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}
pub fn set_enabled(enabled: bool) -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        native::write(native::RUN, enabled)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err(PlatformError::Unsupported)
    }
}
#[cfg(windows)]
mod native {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::{Foundation::*, System::Registry::*},
        core::{PCWSTR, w},
    };
    pub const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    pub fn command() -> std::io::Result<Vec<u16>> {
        let mut result = vec![b'"' as u16];
        // current_exe is an OS path; Windows forbids a quote in a filename.
        result.extend(std::env::current_exe()?.as_os_str().encode_wide());
        result.extend("\" --background".encode_utf16());
        result.push(0);
        Ok(result)
    }
    pub fn read(key: PCWSTR) -> windows::core::Result<Option<Vec<u16>>> {
        let mut size = 0;
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key,
                w!("Foldvia"),
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut size),
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        code.ok()?;
        // Windows limits a registry value; do not allocate arbitrary bytes
        // supplied by a corrupted registration. The normal executable path is much smaller.
        if size > 32768 || size % 2 != 0 {
            return Ok(None);
        }
        let mut value = vec![0u16; size as usize / 2];
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key,
                w!("Foldvia"),
                RRF_RT_REG_SZ,
                None,
                Some(value.as_mut_ptr().cast()),
                Some(&mut size),
            )
        }
        .ok()?;
        value.truncate(size as usize / 2);
        Ok(Some(value))
    }
    pub fn write(key: PCWSTR, enabled: bool) -> Result<(), crate::PlatformError> {
        if enabled {
            let value = command()?;
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key,
                    w!("Foldvia"),
                    REG_SZ.0,
                    Some(value.as_ptr().cast()),
                    (value.len() * 2) as u32,
                )
            }
            .ok()
            .map_err(|e| crate::PlatformError::Native(e.to_string()))
        } else {
            let code = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, w!("Foldvia")) };
            if code == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                code.ok()
                    .map_err(|e| crate::PlatformError::Native(e.to_string()))
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn private_registry_registration_roundtrip_never_changes_run() {
            let key = windows::core::HSTRING::from(format!(
                "Software\\Foldvia\\Tests\\Startup-{}",
                std::process::id()
            ));
            let key = PCWSTR(key.as_ptr());
            struct Cleanup(PCWSTR);
            impl Drop for Cleanup {
                fn drop(&mut self) {
                    unsafe {
                        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, self.0);
                    }
                }
            }
            let _cleanup = Cleanup(key);
            // RegSetKeyValue creates the requested subkey.
            write(key, true).unwrap();
            assert_eq!(read(key).unwrap(), Some(command().unwrap()));
            write(key, false).unwrap();
            assert_eq!(read(key).unwrap(), None);
            write(key, false).unwrap();
        }
    }
}
