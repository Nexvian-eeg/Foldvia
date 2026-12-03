//! OS access and durable, non-secret settings; never reports unprobed GPU capabilities.
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use thiserror::Error;
pub mod clipboard;
pub mod file_dialog;
pub mod filesystem;
pub mod input;
pub mod shell;
pub mod startup;
pub mod vault;
#[cfg(windows)]
#[path = "windows/mod.rs"]
pub mod win32;
pub mod window;

/// GUI builds never create a console; CLI flags attach to the caller's terminal.
#[cfg(windows)]
pub fn attach_parent_console() {
    win32::console::attach_parent_console();
}
#[cfg(not(windows))]
pub fn attach_parent_console() {}

/// A GUI launch must never keep an inherited console window alive.
#[cfg(windows)]
pub fn detach_console() {
    win32::console::detach_console();
}
#[cfg(not(windows))]
pub fn detach_console() {}

/// Owned by a live media session. Idle UI/server processes do not request a
/// high-resolution Windows timer; dropping the session releases the OS resource.
pub struct RealtimeScheduling {
    #[cfg(windows)]
    timer: std::os::windows::io::OwnedHandle,
}
impl RealtimeScheduling {
    pub fn acquire() -> Result<Self, PlatformError> {
        #[cfg(windows)]
        let timer = {
            use std::os::windows::io::FromRawHandle;
            use windows::Win32::System::Threading::*;
            let handle = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    (TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE).0,
                )
            }
            .map_err(|e| PlatformError::Native(format!("high-resolution media timer: {e}")))?;
            // Own the handle before the next fallible operation.
            let timer = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle.0) };
            // A fixed supported 1-ms request; paired exactly once by Drop.
            if unsafe { windows::Win32::Media::timeBeginPeriod(1) }
                != windows::Win32::Media::TIMERR_NOERROR
            {
                return Err(PlatformError::Native("1-ms media timer unavailable".into()));
            }
            timer
        };
        Ok(Self {
            #[cfg(windows)]
            timer,
        })
    }
    /// Dedicated native worker wait. Unlike Sleep, the explicit high-resolution
    /// timer does not rely on the visibility-dependent multimedia timer hint.
    /// Mutable access prevents two users from rearming the same timer.
    pub fn wait(&mut self, delay: std::time::Duration) -> Result<(), PlatformError> {
        if delay.is_zero() {
            return Ok(());
        }
        if delay > std::time::Duration::from_millis(250) {
            return Err(PlatformError::Native("media wait exceeds 250 ms".into()));
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{Foundation::*, System::Threading::*};
            let due = -(delay.as_nanos().div_ceil(100) as i64);
            let handle = HANDLE(self.timer.as_raw_handle());
            unsafe { SetWaitableTimerEx(handle, &due, 0, None, None, None, 0) }
                .map_err(|e| PlatformError::Native(format!("arm media timer: {e}")))?;
            if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
                return Err(PlatformError::Native(format!(
                    "wait media timer: {}",
                    windows::core::Error::from_thread()
                )));
            }
        }
        #[cfg(not(windows))]
        std::thread::sleep(delay);
        Ok(())
    }
}
impl Drop for RealtimeScheduling {
    fn drop(&mut self) {
        #[cfg(windows)]
        // Releases this instance's successful timeBeginPeriod call.
        unsafe {
            windows::Win32::Media::timeEndPeriod(1);
        }
    }
}
#[cfg(all(test, windows))]
mod scheduling_tests {
    use super::*;
    use std::time::Duration;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    fn handles() -> u32 {
        let mut count = 0;
        unsafe {
            GetProcessHandleCount(GetCurrentProcess(), &mut count).unwrap();
        }
        count
    }
    #[test]
    fn native_media_timer_bounds_and_owned_handles() {
        for _ in 0..3 {
            let mut timer = RealtimeScheduling::acquire().unwrap();
            timer.wait(Duration::from_micros(100)).unwrap();
        }
        let before = handles();
        for _ in 0..100 {
            let mut timer = RealtimeScheduling::acquire().unwrap();
            timer.wait(Duration::ZERO).unwrap();
            assert!(timer.wait(Duration::from_millis(251)).is_err());
            timer.wait(Duration::from_micros(100)).unwrap();
        }
        let after = handles();
        assert!(
            after <= before + 4,
            "media timer handle leak: {before} -> {after}"
        );
    }
}

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("platform operation failed: {0}")]
    Native(String),
    #[error("{0}")]
    InputBlocked(foldvia_protocol::input::InputBlockReason),
    #[error("platform does not implement this operation")]
    Unsupported,
}

pub fn settings_directory() -> Result<PathBuf, PlatformError> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")));
    let base =
        base.ok_or_else(|| PlatformError::Native("settings directory unavailable".into()))?;
    let branded = base.join("Foldvia");
    let legacy = base.join("RemoteLink-Rust");
    // Preserve pre-rename data without keeping the old brand for new installs.
    if !branded.exists() && legacy.exists() && fs::rename(&legacy, &branded).is_err() {
        return Ok(legacy);
    }
    Ok(branded)
}

/// Atomic replacement on the same filesystem. Corrupt settings are errors, not silent resets.
pub fn load_settings<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, PlatformError> {
    match fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(meta) if meta.len() > 32768 => {
            Err(PlatformError::Native("settings exceed 32 KiB".into()))
        }
        Ok(_) => Ok(Some(serde_json::from_slice(&fs::read(path)?)?)),
    }
}
pub fn save_settings<T: Serialize>(path: &Path, value: &T) -> Result<(), PlatformError> {
    let parent = path
        .parent()
        .ok_or_else(|| PlatformError::Native("settings need a directory".into()))?;
    fs::create_dir_all(parent)?;
    let data = serde_json::to_vec_pretty(value)?;
    if data.len() > 32768 {
        return Err(PlatformError::Native("settings exceed 32 KiB".into()));
    }
    let temporary = path.with_extension("json.new");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = (|| -> Result<(), PlatformError> {
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::{
                Win32::Storage::FileSystem::{
                    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
                },
                core::PCWSTR,
            };
            let from: Vec<_> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
            let to: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // Both buffers are live, NUL-terminated absolute/native paths for the call.
            unsafe {
                MoveFileExW(
                    PCWSTR(from.as_ptr()),
                    PCWSTR(to.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
            .map_err(|e| PlatformError::Native(e.to_string()))?;
        }
        #[cfg(not(windows))]
        {
            fs::rename(&temporary, path)?;
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[derive(Clone, Debug)]
pub struct Monitor {
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[cfg(windows)]
pub fn monitors() -> Result<Vec<Monitor>, PlatformError> {
    use windows::{
        Win32::{
            Foundation::{LPARAM, RECT},
            Graphics::Gdi::{
                EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
            },
        },
        core::BOOL,
    };
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        context: LPARAM,
    ) -> BOOL {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // Windows invokes this callback synchronously with the caller-owned Vec.
        if !unsafe { GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) }
            .as_bool()
        {
            return BOOL(0);
        }
        let Ok((left, top, width, height)) = win32::graphics::physical_geometry(&info.szDevice)
        else {
            return BOOL(0);
        };
        let list = unsafe { &mut *(context.0 as *mut Vec<Monitor>) };
        list.push(Monitor {
            name: String::from_utf16_lossy(
                &info.szDevice[..info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len())],
            ),
            left,
            top,
            width,
            height,
            primary: info.monitorInfo.dwFlags & 1 != 0,
        });
        BOOL(1)
    }
    let mut result = Vec::<Monitor>::new();
    // Callback context stays valid until enumeration returns; no pointer escapes.
    if !unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut result as *mut _ as isize),
        )
    }
    .as_bool()
    {
        return Err(PlatformError::Native("monitor enumeration failed".into()));
    }
    Ok(result)
}
#[cfg(not(windows))]
pub fn monitors() -> Result<Vec<Monitor>, PlatformError> {
    Err(PlatformError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_settings_replacement_and_corruption_detection() {
        let directory =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/platform");
        let path = directory.join(format!("settings-{}.json", std::process::id()));
        save_settings(&path, &vec![1, 2]).unwrap();
        save_settings(&path, &vec![3, 4]).unwrap();
        assert_eq!(load_settings::<Vec<i32>>(&path).unwrap().unwrap(), [3, 4]);
        fs::write(&path, b"{corrupt").unwrap();
        assert!(load_settings::<Vec<i32>>(&path).is_err());
    }
}
