//! Explicit user copy and authorized text sync share the same OS adapter.
use crate::PlatformError;
pub fn set_text(text: &str) -> Result<(), PlatformError> {
    if text.contains('\0') {
        return Err(PlatformError::Native("剪贴板文本含有空字符。".into()));
    }
    #[cfg(windows)]
    {
        clipboard_win::set_clipboard_string(text)
            .map_err(|e| PlatformError::Native(format!("clipboard: {e}")))
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Err(PlatformError::Unsupported)
    }
}
/// Opens once, checks the native allocation before decoding, and requires a
/// terminated, valid UTF-16 string. It never reads image/file clipboard formats.
pub fn read_text() -> Result<Option<zeroize::Zeroizing<String>>, PlatformError> {
    #[cfg(windows)]
    {
        use windows::Win32::{Foundation::HGLOBAL, System::Memory::*};
        let fail = |e: &str| PlatformError::Native(e.into());
        let _clipboard = clipboard_win::Clipboard::new()
            .map_err(|e| PlatformError::Native(format!("剪贴板暂不可用：{e}")))?;
        if !clipboard_win::is_format_avail(clipboard_win::formats::CF_UNICODETEXT) {
            return Ok(None);
        }
        let raw = clipboard_win::raw::get_clipboard_data(clipboard_win::formats::CF_UNICODETEXT)
            .map_err(|e| PlatformError::Native(format!("读取剪贴板失败：{e}")))?;
        let handle = HGLOBAL(raw.as_ptr());
        let size = unsafe { GlobalSize(handle) };
        if size < 2 {
            return Err(fail("剪贴板文本格式无效。"));
        }
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err(fail("无法锁定剪贴板文本。"));
        }
        struct Lock(HGLOBAL);
        impl Drop for Lock {
            fn drop(&mut self) {
                let _ = unsafe { GlobalUnlock(self.0) };
            }
        }
        let _lock = Lock(handle);
        // GlobalSize may include allocator padding, or a large allocation can
        // hold a short valid string. Bound what we inspect, not its allocation.
        // UTF-8 has at least as many bytes as UTF-16 has code units.
        let count = (size / 2).min(foldvia_protocol::clipboard::MAX_TEXT_BYTES + 1);
        let units = unsafe { std::slice::from_raw_parts(pointer.cast::<u16>(), count) };
        let end = units
            .iter()
            .position(|&u| u == 0)
            .ok_or_else(|| fail("剪贴板文本缺少结束符。"))?;
        let text = zeroize::Zeroizing::new(
            String::from_utf16(&units[..end]).map_err(|_| fail("剪贴板文本不是有效的 UTF-16。"))?,
        );
        if text.len() > foldvia_protocol::clipboard::MAX_TEXT_BYTES {
            return Err(fail("文本超过 64 KiB，请通过文件传输。"));
        }
        Ok(Some(text))
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported)
    }
}
