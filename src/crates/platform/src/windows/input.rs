//! Native injection never accepts a remote HWND, display ID or desktop origin.
use super::{capture::CaptureTarget, graphics::displays};
use crate::{
    PlatformError,
    input::{Held, InputLease},
};
use foldvia_protocol::input::{Button, InputBatch, InputBlockReason, InputEvent, Point, ScanCode};
use windows::Win32::{
    Foundation::*,
    Graphics::Dwm::*,
    System::{StationsAndDesktops::*, Threading::GetCurrentThreadId},
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

fn error(message: &str) -> PlatformError {
    PlatformError::Native(message.into())
}
/// Distinguish this process's host injection from local viewer input. A
/// loopback/nested viewport must never feed its own injected events back into
/// the network. Other processes keep their independent input semantics.
pub(super) fn injection_marker() -> usize {
    static MARKER: u8 = 0;
    std::ptr::addr_of!(MARKER) as usize ^ (std::process::id() as usize).rotate_left(16)
}
fn send(inputs: &[INPUT]) -> Result<(), PlatformError> {
    let desktop =
        unsafe { GetThreadDesktop(GetCurrentThreadId()) }.map_err(|e| error(&e.to_string()))?;
    let mut active = windows::core::BOOL(0);
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some(std::ptr::from_mut(&mut active).cast()),
            std::mem::size_of_val(&active) as u32,
            None,
        )
    }
    .map_err(|e| error(&e.to_string()))?;
    if !active.as_bool() {
        return Err(error(
            "input desktop is inactive; remote input is blocked until it is restored",
        ));
    }
    let count = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if count as usize != inputs.len() {
        return Err(error(
            "Windows rejected remote input (desktop, integrity level or input blocking); input was not silently accepted",
        ));
    }
    Ok(())
}
fn keyboard(scan: ScanCode, down: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                dwExtraInfo: injection_marker(),
                wScan: scan.code as u16,
                dwFlags: KEYEVENTF_SCANCODE
                    | if scan.extended {
                        KEYEVENTF_EXTENDEDKEY
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    }
                    | if down {
                        KEYBD_EVENT_FLAGS(0)
                    } else {
                        KEYEVENTF_KEYUP
                    },
                ..Default::default()
            },
        },
    }
}
fn button(button: Button, down: bool) -> INPUT {
    let (flag, data) = match button {
        Button::Left => (
            if down {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
            0,
        ),
        Button::Right => (
            if down {
                MOUSEEVENTF_RIGHTDOWN
            } else {
                MOUSEEVENTF_RIGHTUP
            },
            0,
        ),
        Button::Middle => (
            if down {
                MOUSEEVENTF_MIDDLEDOWN
            } else {
                MOUSEEVENTF_MIDDLEUP
            },
            0,
        ),
        Button::Back => (
            if down {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            1,
        ),
        Button::Forward => (
            if down {
                MOUSEEVENTF_XDOWN
            } else {
                MOUSEEVENTF_XUP
            },
            2,
        ),
    };
    mouse(flag, 0, 0, data)
}
fn mouse(dwflags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, mouse_data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwExtraInfo: injection_marker(),
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: dwflags,
                ..Default::default()
            },
        },
    }
}
pub(crate) fn release(held: Held) -> Result<(), PlatformError> {
    send(&[match held {
        Held::Key(scan) => keyboard(scan, false),
        Held::Button(b) => button(b, false),
    }])
}
struct Dpi(DPI_AWARENESS_CONTEXT);
impl Drop for Dpi {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}
pub(super) fn bounds(target: CaptureTarget) -> Result<RECT, PlatformError> {
    match target {
        CaptureTarget::Display(id) => {
            let d = displays()
                .map_err(|e| error(&e.to_string()))?
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| error("capture display disappeared"))?;
            Ok(RECT {
                left: d.left,
                top: d.top,
                right: d.left + d.width as i32,
                bottom: d.top + d.height as i32,
            })
        }
        CaptureTarget::Window(id) => {
            let hwnd = id.hwnd().map_err(|e| error(&e.to_string()))?;
            if unsafe { IsIconic(hwnd) }.as_bool() {
                return Err(error("capture window is minimized"));
            }
            let mut rect = RECT::default();
            unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut rect as *mut _ as _,
                    std::mem::size_of::<RECT>() as u32,
                )
            }
            .map_err(|e| error(&e.to_string()))?;
            Ok(rect)
        }
    }
}
fn pointer(rect: RECT, point: Point, window: Option<HWND>) -> Result<INPUT, PlatformError> {
    let left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return Err(error("virtual desktop unavailable"));
    }
    let x = rect.left as i64 + point.x as i64 * (rect.right - rect.left - 1) as i64 / 65535;
    let y = rect.top as i64 + point.y as i64 * (rect.bottom - rect.top - 1) as i64 / 65535;
    if x < left as i64
        || y < top as i64
        || x >= left as i64 + width as i64
        || y >= top as i64 + height as i64
    {
        return Err(error("capture target is outside the current desktop"));
    }
    if let Some(window) = window {
        let hit = unsafe {
            WindowFromPoint(POINT {
                x: x as i32,
                y: y as i32,
            })
        };
        if unsafe { GetAncestor(hit, GA_ROOT) } != window {
            return Err(PlatformError::InputBlocked(
                InputBlockReason::WindowOccluded,
            ));
        }
    }
    // Center of the addressed physical pixel in Win32's 65536-unit grid.
    let axis = |value: i64, origin: i32, size: i32| {
        (((value - origin as i64) * 65536 + 32768) / size as i64).clamp(0, 65535) as i32
    };
    Ok(mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        axis(x, left, width),
        axis(y, top, height),
        0,
    ))
}
impl InputLease {
    fn text_chunk(&self, window: Option<HWND>, inputs: &[INPUT]) -> Result<(), PlatformError> {
        let mut state = self.service.lock()?;
        state.retry_releases()?;
        if self.revoked.load(std::sync::atomic::Ordering::Acquire)
            || !state.leases.contains_key(&self.id)
        {
            return Err(error("input session was revoked"));
        }
        if let Some(window) = window
            && unsafe { GetForegroundWindow() } != window
        {
            return Err(PlatformError::InputBlocked(
                InputBlockReason::WindowNotFocused,
            ));
        }
        if let Err(e) = send(inputs) {
            // A partial native insertion may end between down/up. Sending the
            // matching ups cannot type more text and leaves no packet key held.
            let ups = inputs
                .iter()
                .skip(1)
                .step_by(2)
                .copied()
                .collect::<Vec<_>>();
            let _ = send(&ups);
            return Err(e);
        }
        Ok(())
    }
    pub fn apply(
        &self,
        target: CaptureTarget,
        size: (u32, u32),
        batch: &InputBatch,
    ) -> Result<(), PlatformError> {
        let result = self.apply_batch(target, size, batch);
        if matches!(result, Err(PlatformError::InputBlocked(_))) {
            // A prior event in this batch may already have pressed a key.
            // Never leave it held while waiting for focus/visibility to return.
            self.release()?;
        }
        result
    }
    fn apply_batch(
        &self,
        target: CaptureTarget,
        size: (u32, u32),
        batch: &InputBatch,
    ) -> Result<(), PlatformError> {
        batch.validate().map_err(|e| error(&e.to_string()))?;
        if batch
            .events
            .iter()
            .all(|e| matches!(e, InputEvent::ReleaseAll))
        {
            return self.release();
        }
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(error("physical input coordinates unavailable"));
        }
        let _dpi = Dpi(previous);
        let rect = bounds(target)?;
        let window = match target {
            CaptureTarget::Window(id) => Some(id.hwnd().map_err(|e| error(&e.to_string()))?),
            _ => None,
        };
        if rect.right <= rect.left
            || rect.bottom <= rect.top
            || (
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32,
            ) != size
        {
            self.release()?;
            // The WGC resize event may arrive after the input batch. Do not
            // interpret stale coordinates while waiting for a new generation.
            return Ok(());
        }
        for event in &batch.events {
            if matches!(event, InputEvent::ReleaseAll) {
                self.release()?;
                continue;
            }
            let mut state = self.service.lock()?;
            state.retry_releases()?;
            if self.revoked.load(std::sync::atomic::Ordering::Acquire)
                || !state.leases.contains_key(&self.id)
            {
                return Err(error("input session was revoked"));
            }
            let held = match event {
                InputEvent::Key { scan, .. } => Some(Held::Key(*scan)),
                InputEvent::Button { button, .. } => Some(Held::Button(*button)),
                _ => None,
            };
            let down = matches!(
                event,
                InputEvent::Key { down: true, .. } | InputEvent::Button { down: true, .. }
            );
            let owned = held.is_some_and(|key| state.leases[&self.id].contains(&key));
            if held.is_some() && !down && !owned {
                continue;
            }
            let other = held.is_some_and(|key| {
                state
                    .leases
                    .iter()
                    .any(|(id, keys)| *id != self.id && keys.contains(&key))
            });
            if let Some(key) = held
                && !down
                && other
            {
                state.leases.get_mut(&self.id).unwrap().remove(&key);
                continue;
            }
            match event {
                InputEvent::Move(p) => send(&[pointer(rect, *p, window)?])?,
                InputEvent::Button {
                    point,
                    button: b,
                    down,
                } => send(&[pointer(rect, *point, window)?, button(*b, *down)])?,
                InputEvent::Wheel {
                    point,
                    horizontal,
                    delta,
                } => send(&[
                    pointer(rect, *point, window)?,
                    mouse(
                        if *horizontal {
                            MOUSEEVENTF_HWHEEL
                        } else {
                            MOUSEEVENTF_WHEEL
                        },
                        0,
                        0,
                        *delta as i32 as u32,
                    ),
                ])?,
                InputEvent::Key { scan, down } => {
                    if let CaptureTarget::Window(id) = target {
                        let hwnd = id.hwnd().map_err(|e| error(&e.to_string()))?;
                        if unsafe { GetForegroundWindow() } != hwnd {
                            return Err(PlatformError::InputBlocked(
                                InputBlockReason::WindowNotFocused,
                            ));
                        }
                    }
                    send(&[keyboard(*scan, *down)])?;
                }
                InputEvent::Text(text) => {
                    // Bound OS calls and lock residency. Revocation and focus
                    // are checked between chunks, never within a surrogate pair.
                    drop(state);
                    let mut inputs = Vec::with_capacity(128);
                    for character in text.chars() {
                        if inputs.len() >= 124 {
                            self.text_chunk(window, &inputs)?;
                            inputs.clear();
                        }
                        let mut units = [0; 2];
                        for &unit in character.encode_utf16(&mut units).iter() {
                            let key = |up| INPUT {
                                r#type: INPUT_KEYBOARD,
                                Anonymous: INPUT_0 {
                                    ki: KEYBDINPUT {
                                        dwExtraInfo: injection_marker(),
                                        wScan: unit,
                                        dwFlags: KEYEVENTF_UNICODE
                                            | if up {
                                                KEYEVENTF_KEYUP
                                            } else {
                                                KEYBD_EVENT_FLAGS(0)
                                            },
                                        ..Default::default()
                                    },
                                },
                            };
                            inputs.extend([key(false), key(true)]);
                        }
                    }
                    if !inputs.is_empty() {
                        self.text_chunk(window, &inputs)?;
                    }
                    continue;
                }
                InputEvent::Pause => {
                    if let Some(window) = window
                        && unsafe { GetForegroundWindow() } != window
                    {
                        return Err(PlatformError::InputBlocked(
                            InputBlockReason::WindowNotFocused,
                        ));
                    }
                    let key = |up| INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                dwExtraInfo: injection_marker(),
                                wVk: VK_PAUSE,
                                dwFlags: if up {
                                    KEYEVENTF_KEYUP
                                } else {
                                    KEYBD_EVENT_FLAGS(0)
                                },
                                ..Default::default()
                            },
                        },
                    };
                    if let Err(e) = send(&[key(false), key(true)]) {
                        let _ = send(&[key(true)]);
                        return Err(e);
                    }
                }
                InputEvent::ReleaseAll => unreachable!(),
            }
            if let Some(key) = held {
                if down {
                    state.leases.get_mut(&self.id).unwrap().insert(key);
                } else {
                    state.leases.get_mut(&self.id).unwrap().remove(&key);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{input::InputService, win32::capture::WindowId};
    use std::{
        cell::RefCell,
        sync::OnceLock,
        time::{Duration, Instant},
    };
    use windows::{Win32::System::LibraryLoader::GetModuleHandleW, core::w};
    thread_local! {static RECEIVED:RefCell<Vec<(u32,usize,isize)>>=const{RefCell::new(Vec::new())};}
    unsafe extern "system" fn procedure(
        hwnd: HWND,
        message: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> LRESULT {
        if matches!(
            message,
            WM_KEYDOWN
                | WM_KEYUP
                | WM_CHAR
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_MOUSEWHEEL
                | WM_MOUSEMOVE
        ) {
            RECEIVED.with(|events| events.borrow_mut().push((message, wp.0, lp.0)));
        }
        unsafe { DefWindowProcW(hwnd, message, wp, lp) }
    }
    struct Fixture(HWND, Dpi);
    impl Fixture {
        fn open() -> Self {
            let previous =
                unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            assert!(!previous.0.is_null());
            let module = unsafe { GetModuleHandleW(None).unwrap() };
            static CLASS: OnceLock<u16> = OnceLock::new();
            assert_ne!(
                *CLASS.get_or_init(|| unsafe {
                    RegisterClassW(&WNDCLASSW {
                        lpfnWndProc: Some(procedure),
                        hInstance: HINSTANCE(module.0),
                        lpszClassName: w!("FoldviaOwnedInputFixture"),
                        ..Default::default()
                    })
                }),
                0
            );
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("FoldviaOwnedInputFixture"),
                    w!("Foldvia input verification"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    80,
                    80,
                    500,
                    360,
                    None,
                    None,
                    Some(HINSTANCE(module.0)),
                    None,
                )
                .unwrap()
            };
            unsafe {
                let _ = SetForegroundWindow(hwnd);
                SetFocus(Some(hwnd)).unwrap();
            }
            let fixture = Self(hwnd, Dpi(previous));
            // Windows can deny foreground activation after another fixture
            // exits. An interactive runner may focus this owned window; never
            // bypass foreground restrictions or inject into the prior app.
            let until = Instant::now() + Duration::from_secs(30);
            while unsafe { GetForegroundWindow() } != hwnd && Instant::now() < until {
                fixture.pump();
            }
            assert_eq!(
                unsafe { GetForegroundWindow() },
                hwnd,
                "input test never injects into unrelated windows"
            );
            fixture
        }
        fn batch(&self, lease: &InputLease, events: Vec<InputEvent>) {
            assert_eq!(
                unsafe { GetForegroundWindow() },
                self.0,
                "focus left the owned fixture; refusing input"
            );
            let target = CaptureTarget::Window(WindowId::from_raw(self.0.0 as isize).unwrap());
            let rect = bounds(target).unwrap();
            lease
                .apply(
                    target,
                    (
                        (rect.right - rect.left) as u32,
                        (rect.bottom - rect.top) as u32,
                    ),
                    &InputBatch {
                        generation: 1,
                        events,
                    },
                )
                .unwrap();
            self.pump();
        }
        fn pump(&self) {
            let until = Instant::now() + Duration::from_millis(40);
            while Instant::now() < until {
                let mut msg = MSG::default();
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
            let _ = &self.1;
        }
    }
    #[test]
    #[ignore = "requires foreground ownership on an interactive Windows desktop; injects only into its own fixture"]
    fn actual_native_input_coordinates_unicode_shared_ownership_and_revocation() {
        let fixture = Fixture::open();
        let service = InputService::default();
        let a = service.lease().unwrap();
        let b = service.lease().unwrap();
        let shift = ScanCode {
            code: 0x2a,
            extended: false,
        };
        let key = |down| InputEvent::Key { scan: shift, down };
        fixture.batch(&a, vec![key(true)]);
        fixture.batch(&b, vec![key(true)]);
        let ups = || {
            RECEIVED.with(|e| {
                e.borrow()
                    .iter()
                    .filter(|e| e.0 == WM_KEYUP && e.1 == VK_SHIFT.0 as usize)
                    .count()
            })
        };
        let before = ups();
        a.revoke().unwrap();
        fixture.pump();
        assert_eq!(
            ups(),
            before,
            "one session released another session's Shift"
        );
        b.release().unwrap();
        fixture.pump();
        assert_eq!(ups(), before + 1);
        assert_eq!(
            unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } as u16 & 0x8000,
            0
        );
        let c = service.lease().unwrap();
        let p = Point { x: 32768, y: 32768 };
        fixture.batch(
            &c,
            vec![
                InputEvent::Move(p),
                InputEvent::Button {
                    point: p,
                    button: Button::Left,
                    down: true,
                },
                InputEvent::Button {
                    point: p,
                    button: Button::Left,
                    down: false,
                },
                InputEvent::Wheel {
                    point: p,
                    horizontal: false,
                    delta: 120,
                },
                InputEvent::Text("Remote汉😀".into()),
            ],
        );
        let events = RECEIVED.with(|e| e.borrow().clone());
        assert!(events.iter().any(|e| e.0 == WM_LBUTTONDOWN));
        assert!(events.iter().any(|e| e.0 == WM_LBUTTONUP));
        assert!(events.iter().any(|e| e.0 == WM_MOUSEWHEEL));
        let chars = events
            .iter()
            .filter(|e| e.0 == WM_CHAR)
            .map(|e| e.1 as u16)
            .collect::<Vec<_>>();
        assert_eq!(String::from_utf16(&chars).unwrap(), "Remote汉😀");
        let long_text = format!("{}😀汉{}", "a".repeat(61), "b".repeat(137));
        fixture.batch(&c, vec![InputEvent::Text(long_text.clone())]);
        let all_chars = RECEIVED.with(|events| {
            events
                .borrow()
                .iter()
                .filter(|e| e.0 == WM_CHAR)
                .map(|e| e.1 as u16)
                .collect::<Vec<_>>()
        });
        assert_eq!(
            String::from_utf16(&all_chars[chars.len()..]).unwrap(),
            long_text,
            "chunk boundary split or duplicated Unicode"
        );
        fixture.batch(&c, vec![InputEvent::Pause]);
        // A blocked batch releases only its own held state and can recover.
        // Both overlapping windows belong to this test; no external input.
        let blocked = service.lease().unwrap();
        fixture.batch(&blocked, vec![key(true)]);
        let overlay = Fixture::open();
        let original = CaptureTarget::Window(WindowId::from_raw(fixture.0.0 as isize).unwrap());
        let original_rect = bounds(original).unwrap();
        let original_size = (
            (original_rect.right - original_rect.left) as u32,
            (original_rect.bottom - original_rect.top) as u32,
        );
        let batch = InputBatch {
            generation: 1,
            events: vec![InputEvent::Move(p)],
        };
        assert!(matches!(
            blocked.apply(original, original_size, &batch),
            Err(PlatformError::InputBlocked(
                InputBlockReason::WindowOccluded
            ))
        ));
        assert!(service.lock().unwrap().leases[&blocked.id].is_empty());
        assert_eq!(
            unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } as u16 & 0x8000,
            0
        );
        assert!(matches!(
            blocked.apply(
                original,
                original_size,
                &InputBatch {
                    generation: 1,
                    events: vec![key(true)]
                }
            ),
            Err(PlatformError::InputBlocked(
                InputBlockReason::WindowNotFocused
            ))
        ));
        drop(overlay);
        unsafe {
            let _ = SetForegroundWindow(fixture.0);
        }
        fixture.batch(&blocked, vec![key(true), key(false)]);
        blocked.revoke().unwrap();
        assert!(
            RECEIVED.with(|e| e
                .borrow()
                .iter()
                .any(|e| e.0 == WM_KEYDOWN && e.1 == VK_PAUSE.0 as usize)),
            "E1 Pause was translated into NumLock"
        );
        let target = CaptureTarget::Window(WindowId::from_raw(fixture.0.0 as isize).unwrap());
        let rect = bounds(target).unwrap();
        let mut position = POINT::default();
        unsafe {
            GetCursorPos(&mut position).unwrap();
        }
        assert!((position.x - (rect.left + (rect.right - rect.left) / 2)).abs() <= 1);
        assert!((position.y - (rect.top + (rect.bottom - rect.top) / 2)).abs() <= 1);
        fixture.batch(
            &c,
            vec![
                key(true),
                InputEvent::Button {
                    point: p,
                    button: Button::Left,
                    down: true,
                },
            ],
        );
        c.revoke().unwrap();
        fixture.pump();
        assert_eq!(
            unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000,
            0
        );
        assert_eq!(
            unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } as u16 & 0x8000,
            0
        );
        assert!(
            c.apply(
                target,
                (
                    (rect.right - rect.left) as u32,
                    (rect.bottom - rect.top) as u32
                ),
                &InputBatch {
                    generation: 1,
                    events: vec![key(true)]
                }
            )
            .is_err()
        );
        let d = service.lease().unwrap();
        let mut delivery = Vec::new();
        for _ in 0..64 {
            assert_eq!(unsafe { GetForegroundWindow() }, fixture.0);
            let count = || {
                RECEIVED.with(|events| {
                    events
                        .borrow()
                        .iter()
                        .filter(|e| e.0 == WM_KEYUP && e.1 == b'A' as usize)
                        .count()
                })
            };
            let before = count();
            let started = Instant::now();
            d.apply(
                target,
                (
                    (rect.right - rect.left) as u32,
                    (rect.bottom - rect.top) as u32,
                ),
                &InputBatch {
                    generation: 1,
                    events: vec![
                        InputEvent::Key {
                            scan: ScanCode {
                                code: 0x1e,
                                extended: false,
                            },
                            down: true,
                        },
                        InputEvent::Key {
                            scan: ScanCode {
                                code: 0x1e,
                                extended: false,
                            },
                            down: false,
                        },
                    ],
                },
            )
            .unwrap();
            while count() == before {
                assert!(
                    started.elapsed() < Duration::from_millis(250),
                    "native key delivery timed out"
                );
                let mut message = MSG::default();
                while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    unsafe {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                std::thread::yield_now();
            }
            delivery.push(started.elapsed().as_micros());
        }
        delivery.sort_unstable();
        let e = service.lease().unwrap();
        fixture.batch(&e, vec![key(true)]);
        drop(e);
        fixture.pump();
        assert_eq!(
            unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } as u16 & 0x8000,
            0,
            "dropping a session retained Shift"
        );
        println!(
            "64 real native input apply→owned WndProc key-up samples: p50={} us, p95={} us, max={} us (excludes network)",
            delivery[32], delivery[60], delivery[63]
        );
        println!(
            "native input: physical center ±1 px, 5 leases, isolated Shift, chunked Unicode surrogate pairs, mouse/wheel and synchronous revoke/Drop passed; {} received messages",
            events.len()
        );
    }
}
