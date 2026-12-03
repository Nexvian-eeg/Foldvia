//! UI-thread-owned notification icon. The client owns shutdown and visibility.
use crate::PlatformError;
use std::{marker::PhantomData, rc::Rc, sync::OnceLock};
use windows::{
    Win32::{
        Foundation::*,
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{PCWSTR, w},
};
#[derive(Clone, Copy)]
pub enum Action {
    Open,
    Exit,
    Unavailable,
}
const CALLBACK: u32 = WM_APP + 44;
struct State {
    window: HWND,
    taskbar: u32,
    callback: Box<dyn Fn(Action)>,
}
fn data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    }
}
fn add(window: HWND) -> windows::core::Result<()> {
    let mut icon = data(window);
    icon.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    icon.uCallbackMessage = CALLBACK;
    icon.hIcon = unsafe {
        LoadIconW(
            Some(HINSTANCE(GetModuleHandleW(None)?.0)),
            PCWSTR(std::ptr::without_provenance(1)),
        )?
    };
    let name = "Foldvia 折距".encode_utf16().collect::<Vec<_>>();
    icon.szTip[..name.len()].copy_from_slice(&name);
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &icon) }.as_bool() {
        return Err(windows::core::Error::from_thread());
    }
    icon.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &icon) }.as_bool() {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &icon);
        }
        return Err(windows::core::Error::from_thread());
    }
    Ok(())
}
struct Menu(HMENU);
impl Drop for Menu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}
unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let raw = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) };
    if raw != 0 {
        let state = unsafe { &*(raw as *const State) };
        if message == state.taskbar {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &data(window));
            }
            if add(window).is_err() {
                (state.callback)(Action::Unavailable);
            }
            return LRESULT(0);
        }
        if message == CALLBACK {
            let event = lparam.0 as u16 as u32;
            if event == NIN_SELECT || event == NIN_SELECT | 1 {
                (state.callback)(Action::Open);
            } else if event == WM_CONTEXTMENU {
                let menu = unsafe { CreatePopupMenu() }.ok().map(Menu);
                if let Some(menu) = menu {
                    let ready = unsafe { AppendMenuW(menu.0, MF_STRING, 1, w!("打开 Foldvia")) }
                        .and_then(|_| unsafe { AppendMenuW(menu.0, MF_STRING, 2, w!("退出")) });
                    if ready.is_ok() {
                        let mut point = POINT::default();
                        if unsafe { GetCursorPos(&mut point) }.is_ok() {
                            unsafe {
                                let _ = SetForegroundWindow(window);
                            }
                            let selected = unsafe {
                                TrackPopupMenu(
                                    menu.0,
                                    TPM_RETURNCMD | TPM_RIGHTBUTTON,
                                    point.x,
                                    point.y,
                                    Some(0),
                                    window,
                                    None,
                                )
                            }
                            .0;
                            unsafe {
                                let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
                            }
                            if selected == 1 {
                                (state.callback)(Action::Open);
                            } else if selected == 2 {
                                (state.callback)(Action::Exit);
                            }
                        }
                    }
                }
            }
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}
pub struct Tray {
    state: Box<State>,
    _thread: PhantomData<Rc<()>>,
}
impl Tray {
    pub fn open(callback: impl Fn(Action) + 'static) -> Result<Self, PlatformError> {
        let create = || -> windows::core::Result<Self> {
            let module = HINSTANCE(unsafe { GetModuleHandleW(None)? }.0);
            static CLASS: OnceLock<bool> = OnceLock::new();
            if !*CLASS.get_or_init(||unsafe {RegisterClassW(&WNDCLASSW {lpfnWndProc:Some(procedure),hInstance:module,lpszClassName:w!("FoldviaTray"),..Default::default()})}!=0) {return Err(windows::core::Error::from_thread())}
            let window = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    w!("FoldviaTray"),
                    w!("Foldvia"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(module),
                    None,
                )?
            };
            let state = Box::new(State {
                window,
                taskbar: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
                callback: Box::new(callback),
            });
            let tray = Self {
                state,
                _thread: PhantomData,
            };
            unsafe {
                SetWindowLongPtrW(
                    window,
                    GWLP_USERDATA,
                    std::ptr::from_ref(tray.state.as_ref()) as isize,
                );
            }
            add(window)?;
            Ok(tray)
        };
        create().map_err(|e| PlatformError::Native(e.to_string()))
    }
    pub fn restore(window: isize) {
        let window = HWND(window as *mut _);
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if pid == std::process::id() && thread == unsafe { GetCurrentThreadId() } {
            unsafe {
                let _ = ShowWindow(window, SW_RESTORE);
                let _ = SetForegroundWindow(window);
            }
        }
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data(self.state.window));
            SetWindowLongPtrW(self.state.window, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.state.window);
        }
    }
}
