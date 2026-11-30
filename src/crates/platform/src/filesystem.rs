use crate::PlatformError;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// A bounded local directory listing entry for the file-transfer browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub name: String,
    pub path: PathBuf,
    pub directory: bool,
    pub bytes: u64,
}

/// Lists a local directory without recursing. The result is capped so a single
/// huge directory cannot allocate an unbounded UI model on the interface
/// thread; users can still navigate by path or pick a subdirectory. Entries are
/// sorted with directories first and names compared case-insensitively.
pub fn list(path: &Path) -> Result<Vec<DirectoryEntry>, PlatformError> {
    let entries = fs::read_dir(path)?;
    let mut result = Vec::new();
    for entry in entries.flatten() {
        if result.len() >= 2000 {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        result.push(DirectoryEntry {
            name,
            path: entry.path(),
            directory: metadata.is_dir(),
            bytes: if metadata.is_file() {
                metadata.len()
            } else {
                0
            },
        });
    }
    result.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(result)
}
#[cfg(windows)]
pub fn roots() -> Result<Vec<String>, PlatformError> {
    // GetLogicalDrives is read-only and returns an A..Z bitmask.
    let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
    if mask == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((0..26)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| format!("{}:\\", (b'A' + bit) as char))
        .collect())
}
#[cfg(not(windows))]
pub fn roots() -> Result<Vec<String>, PlatformError> {
    Ok(vec!["/".into()])
}
#[cfg(windows)]
pub fn desktop() -> Result<PathBuf, PlatformError> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Desktop, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) }
        .map_err(|e| PlatformError::Native(e.to_string()))?;
    // The returned UTF-16 allocation belongs to the shell and must be freed with COM.
    let result = unsafe { path.to_string() }
        .map(PathBuf::from)
        .map_err(|e| PlatformError::Native(e.to_string()));
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    result
}
#[cfg(not(windows))]
pub fn desktop() -> Result<PathBuf, PlatformError> {
    Err(PlatformError::Unsupported)
}
#[cfg(windows)]
pub fn rename_no_replace(from: &Path, to: &Path) -> Result<(), PlatformError> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW},
        core::PCWSTR,
    };
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // No REPLACE_EXISTING flag: the OS atomically refuses an existing destination.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| PlatformError::Native(e.to_string()))
}
#[cfg(not(windows))]
pub fn rename_no_replace(_from: &Path, _to: &Path) -> Result<(), PlatformError> {
    Err(PlatformError::Unsupported)
}
