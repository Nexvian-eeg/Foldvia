//! Native shell hand-off for links and downloaded update artifacts.
use std::{path::Path, process::Child};

/// Keeps a per-session mutex alive for the lifetime of the process. The update
/// installer waits for it before replacing the running executable.
pub struct InstanceMutex {
    #[cfg(windows)]
    handle: Option<windows::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
impl Drop for InstanceMutex {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // SAFETY: the handle was created by CreateMutexW and is owned here.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
        }
    }
}

pub fn hold_instance_mutex() -> Result<InstanceMutex, crate::PlatformError> {
    #[cfg(windows)]
    {
        use windows::{
            Win32::System::Threading::CreateMutexW,
            core::{HSTRING, PCWSTR},
        };
        let create =
            |name: &str| -> Result<windows::Win32::Foundation::HANDLE, windows::core::Error> {
                let name = HSTRING::from(name);
                // SAFETY: the name pointer stays valid for the call; no attributes are used.
                unsafe { CreateMutexW(None, false, PCWSTR::from_raw(name.as_ptr())) }
            };
        // The global namespace lets Setup see clients in other sessions; fall
        // back to the session-local name when access is denied.
        let handle = create("Global\\Foldvia.Client")
            .or_else(|_| create("Local\\Foldvia.Client"))
            .map_err(|error| crate::PlatformError::Native(error.message()))?;
        Ok(InstanceMutex {
            handle: Some(handle),
        })
    }
    #[cfg(not(windows))]
    {
        Ok(InstanceMutex {})
    }
}

/// Holds the installer open without write/delete sharing so its bytes cannot be
/// replaced between the pre-execution hash check and process creation.
pub struct PackageLock {
    #[cfg(windows)]
    handle: Option<windows::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
impl Drop for PackageLock {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // SAFETY: the handle was created by CreateFileW and is owned here.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
        }
    }
}

pub fn lock_package(path: &Path) -> Result<PackageLock, crate::PlatformError> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::Storage::FileSystem::{
                CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_SHARE_READ,
                OPEN_EXISTING,
            },
            core::PCWSTR,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: the NUL-terminated path buffer outlives the call.
        let handle = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .map_err(|error| crate::PlatformError::Native(error.message()))?;
        Ok(PackageLock {
            handle: Some(handle),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(PackageLock {})
    }
}

/// Starts the Inno Setup package with the normal user token. Setup raises its
/// own UAC prompt, which keeps `runasoriginaluser` working after installation.
pub fn launch_installer(
    setup: &Path,
    flag: &Path,
    log: &Path,
    acknowledgement: &str,
) -> Result<Child, crate::PlatformError> {
    #[cfg(windows)]
    {
        if !setup.is_file() {
            return Err(crate::PlatformError::Native(
                "update package is missing".into(),
            ));
        }
        if acknowledgement.is_empty()
            || !acknowledgement.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(crate::PlatformError::Native(
                "invalid update acknowledgement".into(),
            ));
        }
        let quoted = |path: &Path| {
            let text = path.to_string_lossy();
            if text.contains('"') {
                return None;
            }
            Some(text.into_owned())
        };
        let flag = quoted(flag)
            .ok_or_else(|| crate::PlatformError::Native("invalid update flag path".into()))?;
        let log = quoted(log)
            .ok_or_else(|| crate::PlatformError::Native("invalid update log path".into()))?;
        std::process::Command::new(setup)
            .args([
                "/SILENT",
                "/SP-",
                "/CLOSEAPPLICATIONS",
                "/NORESTART",
                "/SUPPRESSMSGBOXES",
            ])
            .arg(format!("/UPDATEFLAG=\"{flag}\""))
            .arg(format!("/UPDATEACK={acknowledgement}"))
            .arg(format!("/LOG=\"{log}\""))
            .spawn()
            .map_err(|error| crate::PlatformError::Native(error.to_string()))
    }
    #[cfg(not(windows))]
    {
        let _ = (setup, flag, log, acknowledgement);
        Err(crate::PlatformError::Unsupported)
    }
}

pub fn open_url(url: &str) -> Result<(), crate::PlatformError> {
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(crate::PlatformError::Native("unsupported link".into()));
    }
    #[cfg(windows)]
    {
        use windows::{
            Win32::UI::Shell::ShellExecuteW,
            Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            core::{HSTRING, PCWSTR},
        };
        let url = HSTRING::from(url);
        // The URL is validated, NUL-free and lives for the duration of the call.
        let result = unsafe {
            ShellExecuteW(
                None,
                windows::core::w!("open"),
                PCWSTR::from_raw(url.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            return Err(crate::PlatformError::Native(
                "failed to open the link".into(),
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        Err(crate::PlatformError::Unsupported)
    }
}

/// Reveals a downloaded file, or opens its directory when the file is absent.
pub fn reveal(path: &Path) -> Result<(), crate::PlatformError> {
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("explorer.exe");
        if path.exists() {
            command.arg(format!("/select,{}", path.display()));
        } else {
            command.arg(path);
        }
        command
            .spawn()
            .map(|_| ())
            .map_err(|e| crate::PlatformError::Native(e.to_string()))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(crate::PlatformError::Unsupported)
    }
}
