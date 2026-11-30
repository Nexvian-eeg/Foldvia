use super::super::graphics::{CaptureError, CaptureSuspendReason, DisplayId, displays};
use windows::{
    Graphics::Capture::GraphicsCaptureItem,
    Win32::{
        Foundation::{HWND, LPARAM},
        Graphics::Gdi::*,
        System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop,
        UI::WindowsAndMessaging::*,
    },
    core::BOOL,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowId {
    raw: isize,
    process: u32,
}
impl WindowId {
    pub fn from_raw(raw: isize) -> Result<Self, CaptureError> {
        let hwnd = HWND(raw as _);
        let mut process = 0;
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool()
            || unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) } == 0
        {
            return Err(CaptureError::Closed);
        }
        Ok(Self { raw, process })
    }
    pub fn raw(self) -> isize {
        self.raw
    }
    pub(crate) fn hwnd(self) -> Result<HWND, CaptureError> {
        let now = Self::from_raw(self.raw)?;
        if now.process != self.process {
            return Err(CaptureError::Closed);
        }
        Ok(HWND(self.raw as _))
    }
}
#[derive(Clone, Debug)]
pub struct CaptureWindow {
    pub id: WindowId,
    pub title: String,
    pub minimized: bool,
}
#[derive(Clone, Copy, Debug)]
pub enum CaptureTarget {
    Display(DisplayId),
    Window(WindowId),
}

pub fn windows() -> Result<Vec<CaptureWindow>, CaptureError> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let size = unsafe { GetWindowTextLengthW(hwnd) };
        if size <= 0 || size > 4096 {
            return BOOL(1);
        }
        let Ok(id) = WindowId::from_raw(hwnd.0 as isize) else {
            return BOOL(1);
        };
        let mut text = vec![0u16; size as usize + 1];
        let count = unsafe { GetWindowTextW(hwnd, &mut text) };
        if count <= 0 {
            return BOOL(1);
        }
        let windows = unsafe { &mut *(data.0 as *mut Vec<CaptureWindow>) };
        windows.push(CaptureWindow {
            id,
            title: String::from_utf16_lossy(&text[..count as usize]),
            minimized: unsafe { IsIconic(hwnd) }.as_bool(),
        });
        BOOL(1)
    }
    let mut list = Vec::new();
    unsafe {
        EnumWindows(
            Some(collect),
            LPARAM(std::ptr::from_mut(&mut list) as isize),
        )?;
    }
    Ok(list)
}

pub(super) fn monitor_adapter(monitor: HMONITOR) -> Result<i64, CaptureError> {
    displays()?
        .into_iter()
        .find(|d| d.monitor == monitor)
        .map(|d| d.id.adapter_luid)
        .ok_or(CaptureError::Display)
}
impl CaptureTarget {
    pub(super) fn monitor(self) -> Result<HMONITOR, CaptureError> {
        match self {
            Self::Window(window) => {
                let monitor =
                    unsafe { MonitorFromWindow(window.hwnd()?, MONITOR_DEFAULTTONEAREST) };
                if monitor.0.is_null() {
                    return Err(CaptureError::Display);
                }
                Ok(monitor)
            }
            Self::Display(id) => displays()?
                .into_iter()
                .find(|d| d.id == id)
                .map(|d| d.monitor)
                .ok_or(CaptureError::Display),
        }
    }
    pub(super) fn item(self) -> Result<GraphicsCaptureItem, CaptureError> {
        let factory: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        Ok(match self {
            Self::Display(_) => unsafe { factory.CreateForMonitor(self.monitor()?)? },
            Self::Window(window) => unsafe { factory.CreateForWindow(window.hwnd()?)? },
        })
    }
    pub(super) fn minimized(self) -> Result<bool, CaptureError> {
        match self {
            Self::Window(w) => Ok(unsafe { IsIconic(w.hwnd()?) }.as_bool()),
            Self::Display(_) => Ok(false),
        }
    }
    pub(super) fn suspension(self) -> Result<Option<CaptureSuspendReason>, CaptureError> {
        use windows::Win32::System::StationsAndDesktops::*;
        if self.minimized()? {
            return Ok(Some(CaptureSuspendReason::Minimized));
        }
        match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
            Ok(desktop) => {
                unsafe {
                    CloseDesktop(desktop)?;
                }
                Ok(None)
            }
            Err(e) if e.code() == windows::Win32::Foundation::E_ACCESSDENIED => {
                Ok(Some(CaptureSuspendReason::DesktopUnavailable))
            }
            Err(e) => Err(e.into()),
        }
    }
}
