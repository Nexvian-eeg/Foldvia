//! Native shell hand-off for links and downloaded update artifacts.
use std::path::Path;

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
