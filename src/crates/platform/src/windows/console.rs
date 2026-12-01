//! Console attachment for command-line flags; the GUI build has no console.
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole, GetStdHandle, STD_ERROR_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};

/// Reconnect stdout/stderr to the invoking terminal when a GUI-subsystem build
/// is asked for `--version` or `--help`. No console window is ever created.
///
/// A GUI-subsystem process starts without usable standard handles even when the
/// parent is a console, so attaching alone leaves `println!` writing nowhere.
/// Only when no valid handle exists do we bind the attached console: redirected
/// pipes and files from launchers must keep pointing at their own target.
pub fn attach_parent_console() {
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        if GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(valid_handle)
            && GetStdHandle(STD_ERROR_HANDLE).is_ok_and(valid_handle)
        {
            return;
        }
        let Ok(console) = windows::Win32::Storage::FileSystem::CreateFileW(
            windows::core::w!("CONOUT$"),
            windows::Win32::Storage::FileSystem::FILE_GENERIC_WRITE.0,
            windows::Win32::Storage::FileSystem::FILE_SHARE_WRITE,
            None,
            windows::Win32::Storage::FileSystem::OPEN_EXISTING,
            windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
            None,
        ) else {
            return;
        };
        if !valid_handle(console) {
            return;
        }
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, console);
        let _ = SetStdHandle(STD_ERROR_HANDLE, console);
    }
}

fn valid_handle(handle: windows::Win32::Foundation::HANDLE) -> bool {
    !handle.is_invalid() && !handle.0.is_null()
}

/// Detach any console inherited from a launcher so a GUI launch never shows a
/// console window, even if the process was started from a console host.
pub fn detach_console() {
    unsafe {
        let _ = FreeConsole();
    }
}
