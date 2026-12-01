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

/// Replaces the native caption with a client-drawn strip while keeping the
/// system frame: buttons, drag, double-click, snap, resize and menus stay native.
pub fn install_custom_frame(hwnd: isize) -> Result<(), crate::PlatformError> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        if hwnd == 0 {
            return Err(crate::PlatformError::Native("window handle is null".into()));
        }
        crate::win32::frame::install(HWND(hwnd as *mut std::ffi::c_void));
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(crate::PlatformError::Unsupported)
    }
}

/// Window actions used by the client-drawn caption buttons.
pub fn minimize(hwnd: isize) -> Result<(), crate::PlatformError> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{SW_MINIMIZE, ShowWindow},
        };
        if hwnd == 0 {
            return Err(crate::PlatformError::Native("window handle is null".into()));
        }
        let _ = ShowWindow(HWND(hwnd as *mut std::ffi::c_void), SW_MINIMIZE);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(crate::PlatformError::Unsupported)
    }
}

pub fn toggle_maximize(hwnd: isize) -> Result<(), crate::PlatformError> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{IsZoomed, SW_MAXIMIZE, SW_RESTORE, ShowWindow},
        };
        if hwnd == 0 {
            return Err(crate::PlatformError::Native("window handle is null".into()));
        }
        let window = HWND(hwnd as *mut std::ffi::c_void);
        let command = if IsZoomed(window).as_bool() {
            SW_RESTORE
        } else {
            SW_MAXIMIZE
        };
        let _ = ShowWindow(window, command);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(crate::PlatformError::Unsupported)
    }
}

pub fn is_maximized(hwnd: isize) -> Result<bool, crate::PlatformError> {
    #[cfg(windows)]
    {
        use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsZoomed};
        if hwnd == 0 {
            return Err(crate::PlatformError::Native("window handle is null".into()));
        }
        let window = HWND(hwnd as *mut std::ffi::c_void);
        Ok(unsafe { IsZoomed(window) }.as_bool())
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(crate::PlatformError::Unsupported)
    }
}

pub fn close(hwnd: isize) -> Result<(), crate::PlatformError> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::{
            Foundation::{HWND, LPARAM, WPARAM},
            UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE},
        };
        if hwnd == 0 {
            return Err(crate::PlatformError::Native("window handle is null".into()));
        }
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut std::ffi::c_void)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        Err(crate::PlatformError::Unsupported)
    }
}
