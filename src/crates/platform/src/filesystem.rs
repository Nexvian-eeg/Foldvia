use crate::PlatformError;
use std::{
    collections::BTreeMap,
    ffi::OsString,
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

type EntryKey = (bool, String, OsString);

pub struct DirectoryCursor {
    path: PathBuf,
    after: EntryKey,
}

pub struct DirectoryPage {
    pub entries: Vec<DirectoryEntry>,
    pub next: Option<DirectoryCursor>,
    pub unreadable: usize,
}

/// Directory-first keyset pagination with bounded memory. Re-reading the
/// directory permits navigating a changing filesystem without keeping a
/// long-running OS handle open. This must run off the UI thread.
pub fn list_page(
    path: &Path,
    cursor: Option<&DirectoryCursor>,
) -> Result<DirectoryPage, PlatformError> {
    const PAGE_SIZE: usize = 2000;
    if cursor.is_some_and(|cursor| cursor.path != path) {
        return Err(PlatformError::Native(
            "directory cursor belongs to another path".into(),
        ));
    }
    let mut items = BTreeMap::new();
    let mut unreadable = 0;
    let mut more = false;
    for entry in fs::read_dir(path)? {
        let Ok((entry, metadata)) =
            entry.and_then(|entry| entry.metadata().map(|metadata| (entry, metadata)))
        else {
            unreadable += 1;
            continue;
        };
        let original = entry.file_name();
        let name = original.to_string_lossy().into_owned();
        let key = (!metadata.is_dir(), name.to_lowercase(), original);
        if cursor.is_some_and(|cursor| key <= cursor.after) {
            continue;
        }
        // Once the page is full, larger keys cannot enter it. Avoid allocating
        // a path and mutating the tree for every remaining directory entry.
        if items.len() == PAGE_SIZE && items.last_key_value().is_some_and(|(last, _)| key > *last) {
            more = true;
            continue;
        }
        items.insert(
            key,
            DirectoryEntry {
                name,
                path: entry.path(),
                directory: metadata.is_dir(),
                bytes: if metadata.is_file() {
                    metadata.len()
                } else {
                    0
                },
            },
        );
        if items.len() > PAGE_SIZE {
            items.pop_last();
            more = true;
        }
    }
    let next = items
        .last_key_value()
        .filter(|_| more)
        .map(|(key, _)| DirectoryCursor {
            path: path.to_owned(),
            after: key.clone(),
        });
    Ok(DirectoryPage {
        entries: items.into_values().collect(),
        next,
        unreadable,
    })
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
