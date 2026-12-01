//! Native-frame customization: keep the system frame, buttons, snap and resize
//! behaviour, but give the client the whole window so Slint can draw the title
//! strip without the native icon or caption text.
use std::sync::{
    Mutex,
    atomic::{AtomicIsize, Ordering},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::ScreenToClient,
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::GetDoubleClickTime,
        WindowsAndMessaging::{
            CallWindowProcW, DefWindowProcW, GWL_STYLE, GWLP_WNDPROC, GetClientRect,
            GetMessageTime, GetSystemMetrics, GetWindowLongPtrW, HTBOTTOM, HTBOTTOMLEFT,
            HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed,
            SM_CXDOUBLECLK, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYDOUBLECLK, SW_MAXIMIZE,
            SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_NCCALCSIZE, WM_NCHITTEST,
            WM_NCLBUTTONDOWN, WNDPROC, WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SYSMENU,
            WS_THICKFRAME,
        },
    },
};

static ORIGINAL: AtomicIsize = AtomicIsize::new(0);
/// Last caption click (message time, screen x, screen y) for manual double-click
/// detection: winit's window class is registered without `CS_DBLCLKS`, so the
/// system never sends `WM_NCLBUTTONDBLCLK`.
static LAST_CLICK: Mutex<Option<(u32, i32, i32)>> = Mutex::new(None);

/// Installs the custom frame once. The client area covers the whole window;
/// hit testing still reports the native caption buttons, resize borders and
/// drag area, so system menus, snap, double-click and DPI behaviour are kept.
pub fn install(window: HWND) {
    if ORIGINAL.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(window, GWL_STYLE);
        let required =
            (WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_THICKFRAME).0;
        if style & required as isize != required as isize {
            SetWindowLongPtrW(window, GWL_STYLE, style | required as isize);
        }
        let previous = SetWindowLongPtrW(window, GWLP_WNDPROC, proc as *const () as usize as isize);
        if previous != 0 {
            ORIGINAL.store(previous, Ordering::Relaxed);
        }
        let _ = SetWindowPos(
            window,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

unsafe extern "system" fn proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Give the whole window to the client; the frame remains for buttons.
        // Maximized windows would otherwise keep the native caption and let the
        // inflated frame borders cut into the client, so clamp the client to the
        // monitor work area instead.
        WM_NCCALCSIZE if wparam.0 != 0 => {
            if unsafe { IsZoomed(window) }.as_bool() {
                unsafe { clamp_maximized_client(window, lparam) };
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let hit = unsafe { hit_test(window, lparam) };
            if hit != 0 {
                LRESULT(hit)
            } else {
                unsafe { DefWindowProcW(window, message, wparam, lparam) }
            }
        }
        // winit registers its window class without `CS_DBLCLKS`, so a caption
        // double-click arrives as a plain `WM_NCLBUTTONDOWN`. Detect it here to
        // keep the native maximize/restore gesture on the title strip.
        WM_NCLBUTTONDOWN if wparam.0 == HTCAPTION as usize => {
            if unsafe { caption_double_click(window, lparam) } {
                LRESULT(0)
            } else {
                unsafe { call_original(window, message, wparam, lparam) }
            }
        }
        _ => unsafe { call_original(window, message, wparam, lparam) },
    }
}

unsafe fn call_original(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let previous = ORIGINAL.load(Ordering::Relaxed);
    if previous == 0 {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    } else {
        let previous: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(previous) };
        unsafe { CallWindowProcW(previous, window, message, wparam, lparam) }
    }
}

/// Maximized windows are inflated by the frame thickness, so the proposed
/// client rect would extend past the monitor. Clamp it to the work area, which
/// also keeps the taskbar uncovered.
unsafe fn clamp_maximized_client(window: HWND, lparam: LPARAM) {
    use windows::Win32::{
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        },
        UI::WindowsAndMessaging::NCCALCSIZE_PARAMS,
    };
    let params = lparam.0 as *mut NCCALCSIZE_PARAMS;
    if params.is_null() {
        return;
    }
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        unsafe { (*params).rgrc[0] = info.rcWork };
    }
}

/// Reports the native non-client regions after the client has been expanded to
/// the full window. Returning zero means "let the system decide".
unsafe fn hit_test(window: HWND, lparam: LPARAM) -> isize {
    let dpi = unsafe { GetDpiForWindow(window) }.max(96);
    let scale = dpi as f64 / 96.0;
    let caption_height = (32.0 * scale).round() as i32;
    let mut point = screen_point(lparam);
    unsafe {
        let _ = ScreenToClient(window, &mut point);
    }
    if unsafe { IsZoomed(window) }.as_bool() {
        // A maximized window cannot be resized; only the caption strip and the
        // system buttons remain interactive.
        return if point.y < caption_height {
            unsafe { caption_hit(window, point.x) }
        } else {
            0
        };
    }
    let frame = unsafe { GetSystemMetrics(SM_CXSIZEFRAME) }.max(4) as f64 * scale;
    let padded = unsafe { GetSystemMetrics(SM_CXPADDEDBORDER) } as f64 * scale;
    let border = (frame + padded).round() as i32;
    let mut client = RECT::default();
    if unsafe { GetClientRect(window, &mut client) }.is_err() {
        return 0;
    }
    let width = client.right;
    let height = client.bottom;
    let x = point.x;
    let y = point.y;
    let on_top = y < border;
    let on_bottom = y >= height - border;
    let on_left = x < border;
    let on_right = x >= width - border;
    match (on_top, on_bottom, on_left, on_right) {
        (true, _, true, _) => return HTTOPLEFT as isize,
        (true, _, _, true) => return HTTOPRIGHT as isize,
        (_, true, true, _) => return HTBOTTOMLEFT as isize,
        (_, true, _, true) => return HTBOTTOMRIGHT as isize,
        (true, _, _, _) => return HTTOP as isize,
        (_, true, _, _) => return HTBOTTOM as isize,
        (_, _, true, _) => return HTLEFT as isize,
        (_, _, _, true) => return HTRIGHT as isize,
        _ => {}
    }
    if y < caption_height {
        return unsafe { caption_hit(window, x) };
    }
    0
}

/// Extracts screen coordinates from a mouse message's `lParam`.
fn screen_point(lparam: LPARAM) -> POINT {
    POINT {
        x: (lparam.0 & 0xFFFF) as u16 as i16 as i32,
        y: ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32,
    }
}

/// System caption buttons plus the draggable strip.
unsafe fn caption_hit(window: HWND, x: i32) -> isize {
    let dpi = unsafe { GetDpiForWindow(window) }.max(96);
    let scale = dpi as f64 / 96.0;
    let mut client = RECT::default();
    if unsafe { GetClientRect(window, &mut client) }.is_err() {
        return 0;
    }
    // Windows uses 46 px per caption button at 96 DPI.
    let buttons = (138.0 * scale).round() as i32;
    if x >= client.right - buttons {
        // The client draws the caption buttons and receives their clicks; all
        // other caption behaviour (drag, double-click, snap, system menu) stays
        // with the native HTCAPTION path.
        return 0;
    }
    HTCAPTION as isize
}

/// Windows normally turns the second caption click into `WM_NCLBUTTONDBLCLK`,
/// but only for classes registered with `CS_DBLCLKS`. Winit's class is not, so
/// the second `WM_NCLBUTTONDOWN` is matched by time and distance here.
unsafe fn caption_double_click(window: HWND, lparam: LPARAM) -> bool {
    let point = screen_point(lparam);
    let time = unsafe { GetMessageTime() } as u32;
    let interval = unsafe { GetDoubleClickTime() };
    let half_width = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) }.max(2) / 2;
    let half_height = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) }.max(2) / 2;
    let mut last = LAST_CLICK.lock().unwrap_or_else(|error| error.into_inner());
    let repeated = last.is_some_and(|(previous, x, y)| {
        time.wrapping_sub(previous) <= interval
            && (point.x - x).abs() <= half_width
            && (point.y - y).abs() <= half_height
    });
    *last = if repeated {
        None
    } else {
        Some((time, point.x, point.y))
    };
    if repeated {
        let command = if unsafe { IsZoomed(window) }.as_bool() {
            SW_RESTORE
        } else {
            SW_MAXIMIZE
        };
        let _ = unsafe { ShowWindow(window, command) };
    }
    repeated
}
