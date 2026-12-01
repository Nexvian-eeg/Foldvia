//! Console attachment for command-line flags; the GUI build has no console.
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, FreeConsole};

/// Reconnect stdout/stderr to the invoking terminal when a GUI-subsystem build
/// is asked for `--version` or `--help`. No console window is ever created.
pub fn attach_parent_console() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Detach any console inherited from a launcher so a GUI launch never shows a
/// console window, even if the process was started from a console host.
pub fn detach_console() {
    unsafe {
        let _ = FreeConsole();
    }
}
