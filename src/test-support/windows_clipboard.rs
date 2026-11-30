//! Noninteractive test-only window station. Never switches the visible desktop.
use windows::{
    Win32::{
        System::{
            StationsAndDesktops::*,
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::WindowsAndMessaging::{
            WINSTA_ACCESSCLIPBOARD, WINSTA_ACCESSGLOBALATOMS, WINSTA_CREATEDESKTOP,
            WINSTA_READATTRIBUTES,
        },
    },
    core::{PCWSTR, w},
};
struct Station {
    previous: HWINSTA,
    thread: HDESK,
    station: HWINSTA,
    desktop: Option<HDESK>,
}
impl Drop for Station {
    fn drop(&mut self) {
        unsafe {
            if let Err(e) = SetProcessWindowStation(self.previous) {
                eprintln!("restore test window station: {e}");
            }
            if let Err(e) = SetThreadDesktop(self.thread) {
                eprintln!("restore test desktop: {e}");
            }
            if let Some(desktop) = self.desktop {
                let _ = CloseDesktop(desktop);
            }
            let _ = CloseWindowStation(self.station);
        }
    }
}
/// Any runtime/threads created by `test` must be joined before it returns.
pub fn run<T>(test: impl FnOnce(isize) -> T) -> T {
    let previous = unsafe { GetProcessWindowStation().unwrap() };
    let thread = unsafe { GetThreadDesktop(GetCurrentThreadId()).unwrap() };
    let name = format!(
        "FoldviaClipboard-{}-{}",
        unsafe { GetCurrentProcessId() },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
    .encode_utf16()
    .chain(Some(0))
    .collect::<Vec<_>>();
    let station = unsafe {
        CreateWindowStationW(
            PCWSTR(name.as_ptr()),
            0,
            (WINSTA_ACCESSCLIPBOARD
                | WINSTA_ACCESSGLOBALATOMS
                | WINSTA_CREATEDESKTOP
                | WINSTA_READATTRIBUTES) as u32,
            None,
        )
        .unwrap()
    };
    let mut guard = Station {
        previous,
        thread,
        station,
        desktop: None,
    };
    unsafe {
        SetProcessWindowStation(station).unwrap();
    }
    let desktop = unsafe {
        CreateDesktopW(
            w!("Default"),
            None,
            None,
            DESKTOP_CONTROL_FLAGS(0),
            DESKTOP_CREATEWINDOW.0 | DESKTOP_READOBJECTS.0 | DESKTOP_WRITEOBJECTS.0,
            None,
        )
        .unwrap()
    };
    guard.desktop = Some(desktop);
    unsafe {
        SetThreadDesktop(desktop).unwrap();
    }
    assert_ne!(unsafe { GetProcessWindowStation().unwrap() }, previous);
    test(desktop.0 as isize)
}
