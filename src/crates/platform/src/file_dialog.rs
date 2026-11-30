//! Owned native modal dialogs. They select paths, never read or transfer files.
use crate::PlatformError;
use std::path::PathBuf;
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    File,
    Directory,
}
#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn dialog_requires_its_own_live_ui_thread_window() {
        assert!(pick(0, Kind::File).is_err());
        assert!(pick(0, Kind::Directory).is_err());
    }
}

pub fn pick(owner: isize, kind: Kind) -> Result<Option<PathBuf>, PlatformError> {
    #[cfg(windows)]
    {
        use windows::{
            Win32::{
                Foundation::*,
                System::{Com::*, Threading::*},
                UI::{Shell::*, WindowsAndMessaging::*},
            },
            core::{HRESULT, PWSTR, w},
        };
        let failure = |e: windows::core::Error| PlatformError::Native(format!("文件选择：{e}"));
        let hwnd = HWND(owner as _);
        let mut process = 0;
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
            || unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) }
                != unsafe { GetCurrentThreadId() }
            || process != unsafe { GetCurrentProcessId() }
        {
            return Err(PlatformError::Native(
                "文件对话框必须从所属窗口的 UI 线程打开。".into(),
            ));
        }
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
            .ok()
            .map_err(failure)?;
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
                .map_err(failure)?;
        let flags = unsafe { dialog.GetOptions() }.map_err(failure)?
            | FOS_FORCEFILESYSTEM
            | FOS_PATHMUSTEXIST
            | FOS_NOCHANGEDIR
            | FOS_DONTADDTORECENT
            | match kind {
                Kind::File => FOS_FILEMUSTEXIST,
                Kind::Directory => FOS_PICKFOLDERS,
            };
        unsafe {
            dialog.SetOptions(flags).map_err(failure)?;
            dialog
                .SetTitle(match kind {
                    Kind::File => w!("选择上传文件"),
                    Kind::Directory => w!("选择下载保存文件夹"),
                })
                .map_err(failure)?;
        }
        if let Err(e) = unsafe { dialog.Show(Some(hwnd)) } {
            if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(failure(e));
        }
        let item = unsafe { dialog.GetResult() }.map_err(failure)?;
        struct Path(PWSTR);
        impl Drop for Path {
            fn drop(&mut self) {
                unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
            }
        }
        let value = Path(unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.map_err(failure)?);
        let path = PathBuf::from(
            unsafe { value.0.to_string() }
                .map_err(|_| PlatformError::Native("所选路径不是有效的 Unicode。".into()))?,
        );
        if !path.is_absolute()
            || !match kind {
                Kind::File => path.is_file(),
                Kind::Directory => path.is_dir(),
            }
        {
            return Err(PlatformError::Native("所选文件或文件夹已不可用。".into()));
        }
        Ok(Some(path))
    }
    #[cfg(not(windows))]
    {
        let _ = (owner, kind);
        Err(PlatformError::Unsupported)
    }
}
