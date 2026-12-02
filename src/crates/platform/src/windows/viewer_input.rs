//! HWND-local collection. Move coalescing never crosses a button/key edge.
use foldvia_protocol::input::{Button, InputEvent, ScanCode, Viewport};
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::ScreenToClient,
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};
pub(super) struct ViewerInput {
    pub source: (u32, u32),
    pub queue: VecDeque<InputEvent>,
    pub overflow: bool,
    buttons: BTreeSet<Button>,
    surrogate: Option<u16>,
}
impl ViewerInput {
    pub fn new(source: (u32, u32)) -> Self {
        Self {
            source,
            queue: VecDeque::new(),
            overflow: false,
            buttons: BTreeSet::new(),
            surrogate: None,
        }
    }
    fn push(&mut self, event: InputEvent) {
        if let InputEvent::Text(text) = &event
            && let Some(InputEvent::Text(previous)) = self.queue.back_mut()
            && previous.len() + text.len() <= 4096
        {
            previous.push_str(text);
            return;
        }
        if matches!(event, InputEvent::Move(_))
            && matches!(self.queue.back(), Some(InputEvent::Move(_)))
        {
            self.queue.pop_back();
        }
        if matches!(event, InputEvent::ReleaseAll) {
            self.queue.clear();
            self.buttons.clear();
            self.surrogate = None;
        }
        if self.queue.len() >= 64 {
            self.overflow = true;
            return;
        }
        self.queue.push_back(event);
    }
    fn character(&mut self, unit: u16) {
        if (0xd800..=0xdbff).contains(&unit) {
            self.surrogate = Some(unit);
            return;
        }
        let text = if (0xdc00..=0xdfff).contains(&unit) {
            let Some(high) = self.surrogate.take() else {
                self.overflow = true;
                return;
            };
            String::from_utf16(&[high, unit]).ok()
        } else {
            self.surrogate = None;
            char::from_u32(unit as u32)
                .filter(|c| *c != '\0')
                .map(|c| c.to_string())
        };
        if let Some(text) = text {
            self.push(InputEvent::Text(text));
        }
    }
}
pub(super) unsafe fn message(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    if matches!(
        message,
        WM_KEYDOWN
            | WM_KEYUP
            | WM_SYSKEYDOWN
            | WM_SYSKEYUP
            | WM_CHAR
            | WM_SYSCHAR
            | WM_MOUSEMOVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_XBUTTONDOWN
            | WM_XBUTTONUP
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
    ) && unsafe { GetMessageExtraInfo() }.0 as usize == super::input::injection_marker()
    {
        return true;
    }
    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if raw == 0 {
        return false;
    }
    let state = unsafe { &*(raw as *const RefCell<ViewerInput>) };
    if matches!(
        message,
        WM_KILLFOCUS | WM_CANCELMODE | WM_CAPTURECHANGED | WM_CLOSE | WM_SIZE | WM_ENTERSIZEMOVE
    ) {
        if message == WM_CAPTURECHANGED && state.borrow().buttons.is_empty() {
            return false;
        }
        state.borrow_mut().push(InputEvent::ReleaseAll);
        if matches!(message, WM_KILLFOCUS | WM_CANCELMODE | WM_CLOSE) {
            let _ = unsafe { ReleaseCapture() };
        }
        return false;
    }
    if unsafe { GetForegroundWindow() } != hwnd {
        return false;
    }
    if matches!(message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
        if wparam.0 == VK_PAUSE.0 as usize {
            if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) {
                state.borrow_mut().push(InputEvent::Pause);
            }
            return true;
        }
        if wparam.0 == VK_PACKET.0 as usize {
            return true;
        }
        // Alt+F4 remains a local, documented way out of the remote viewport.
        if wparam.0 == VK_F4.0 as usize && (lparam.0 as u64 & (1 << 29)) != 0 {
            return false;
        }
        let scan = ScanCode {
            code: ((lparam.0 as u64 >> 16) & 0x7f) as u8,
            extended: lparam.0 as u64 & (1 << 24) != 0,
        };
        if scan.code != 0 {
            state.borrow_mut().push(InputEvent::Key {
                scan,
                down: matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN),
            });
        }
        return true;
    }
    if matches!(message, WM_CHAR | WM_SYSCHAR) {
        if message == WM_CHAR {
            state.borrow_mut().character(wparam.0 as u16);
        }
        return true;
    }
    if !matches!(
        message,
        WM_MOUSEMOVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_XBUTTONDOWN
            | WM_XBUTTONUP
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
    ) {
        return false;
    }
    let mut rect = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    let mut position = POINT {
        x: lparam.0 as u16 as i16 as i32,
        y: (lparam.0 as u64 >> 16) as u16 as i16 as i32,
    };
    if matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL)
        && !unsafe { ScreenToClient(hwnd, &mut position) }.as_bool()
    {
        return false;
    }
    let mut input = state.borrow_mut();
    let Some(view) = Viewport::fit(
        input.source,
        (rect.right.max(0) as u32, rect.bottom.max(0) as u32),
    ) else {
        return true;
    };
    let Some(point) = view.point(position.x, position.y, !input.buttons.is_empty()) else {
        return true;
    };
    let mut capture = false;
    let mut release = false;
    match message {
        WM_MOUSEMOVE => input.push(InputEvent::Move(point)),
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => input.push(InputEvent::Wheel {
            point,
            horizontal: message == WM_MOUSEHWHEEL,
            delta: (wparam.0 >> 16) as u16 as i16,
        }),
        _ => {
            let button = match message {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Button::Left,
                WM_RBUTTONDOWN | WM_RBUTTONUP => Button::Right,
                WM_MBUTTONDOWN | WM_MBUTTONUP => Button::Middle,
                _ => {
                    if wparam.0 >> 16 == 1 {
                        Button::Back
                    } else {
                        Button::Forward
                    }
                }
            };
            let down = matches!(
                message,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );
            if down {
                input.buttons.insert(button);
                capture = true;
            } else {
                input.buttons.remove(&button);
                release = input.buttons.is_empty();
            }
            input.push(InputEvent::Button {
                point,
                button,
                down,
            });
        }
    }
    // SetCapture/ReleaseCapture may synchronously reenter this procedure.
    drop(input);
    if capture {
        unsafe {
            SetCapture(hwnd);
        }
    }
    if release {
        let _ = unsafe { ReleaseCapture() };
    }
    true
}
#[cfg(test)]
mod tests {
    use super::*;
    use foldvia_protocol::input::Point;
    #[test]
    fn native_extra_info_excludes_only_this_process_injection() {
        struct ExtraInfo(LPARAM);
        impl Drop for ExtraInfo {
            fn drop(&mut self) {
                unsafe {
                    SetMessageExtraInfo(self.0);
                }
            }
        }
        let marker = super::super::input::injection_marker();
        let _restore = ExtraInfo(unsafe { SetMessageExtraInfo(LPARAM(marker as isize)) });
        for event in [
            WM_MOUSEMOVE,
            WM_LBUTTONDOWN,
            WM_LBUTTONUP,
            WM_MOUSEWHEEL,
            WM_KEYDOWN,
            WM_KEYUP,
            WM_CHAR,
        ] {
            assert!(unsafe { message(HWND::default(), event, WPARAM(0), LPARAM(0)) });
        }
        unsafe {
            SetMessageExtraInfo(LPARAM((marker ^ 1) as isize));
        }
        assert!(!unsafe { message(HWND::default(), WM_LBUTTONDOWN, WPARAM(0), LPARAM(0)) });
    }
    #[test]
    fn moves_coalesce_without_crossing_edges_and_overflow_is_explicit() {
        let mut input = ViewerInput::new((1920, 1080));
        for x in 0..10000 {
            input.push(InputEvent::Move(Point { x, y: 0 }));
        }
        assert_eq!(input.queue.len(), 1);
        let point = Point { x: 9999, y: 0 };
        input.push(InputEvent::Button {
            point,
            button: Button::Left,
            down: true,
        });
        input.push(InputEvent::Move(Point { x: 10000, y: 1 }));
        input.push(InputEvent::Button {
            point,
            button: Button::Left,
            down: false,
        });
        assert_eq!(input.queue.len(), 4);
        assert!(!input.overflow);
        input.push(InputEvent::ReleaseAll);
        assert_eq!(input.queue.len(), 1);
        for _ in 0..64 {
            input.push(InputEvent::Key {
                scan: ScanCode {
                    code: 0x1e,
                    extended: false,
                },
                down: true,
            });
        }
        assert!(input.overflow);
        assert_eq!(input.queue.len(), 64);
    }
    #[test]
    fn unicode_packets_combine_surrogates_and_keep_text_bounded() {
        let mut input = ViewerInput::new((1, 1));
        for unit in "汉😀".encode_utf16() {
            input.character(unit);
        }
        assert_eq!(
            input.queue.pop_front(),
            Some(InputEvent::Text("汉😀".into()))
        );
        for _ in 0..5000 {
            input.character(b'a' as u16);
        }
        assert_eq!(input.queue.len(), 2);
        assert!(matches!(input.queue.front(),Some(InputEvent::Text(s)) if s.len()==4096));
        assert!(!input.overflow);
    }
}
