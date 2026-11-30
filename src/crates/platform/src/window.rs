//! Native window placement; keeps the first frame inside the monitor work area.

/// Centers and clamps an existing window to the nearest monitor work area.
/// The window has already been sized by Slint for the current DPI, so this only
/// shrinks oversized windows and never changes the logical layout contract.
pub fn fit_to_work_area(hwnd: isize) -> Result<(), crate::PlatformError> {
    #[cfg(windows)]
    {
        use windows::Win32::{
            Foundation::{HWND, RECT},
            Graphics::Gdi::{
                GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
            },
            UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos},
        };
        if hwnd == 0 {
            return Err(crate::PlatformError::Native("window handle is null".into()));
        }
        let window = HWND(hwnd as *mut std::ffi::c_void);
        let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_invalid() {
            return Err(crate::PlatformError::Native("monitor lookup failed".into()));
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return Err(crate::PlatformError::Native(
                "monitor information unavailable".into(),
            ));
        }
        let mut current = RECT::default();
        if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(window, &mut current) }
            .is_err()
        {
            return Err(crate::PlatformError::Native(
                "window rectangle unavailable".into(),
            ));
        }
        let work = info.rcWork;
        let margin = 24;
        let available_width = (work.right - work.left - margin * 2).max(1);
        let available_height = (work.bottom - work.top - margin * 2).max(1);
        let width = (current.right - current.left).min(available_width);
        let height = (current.bottom - current.top).min(available_height);
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + (work.bottom - work.top - height) / 2;
        unsafe {
            SetWindowPos(
                window,
                None,
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .map_err(|e| crate::PlatformError::Native(e.to_string()))
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(crate::PlatformError::Unsupported)
    }
}
