//! Interactive, real-hardware acceptance: the production WGC/codec/UDP/viewer
//! path captures only a window owned by this test. No desktop pixels are saved.
#![cfg(windows)]
use foldvia_core::{
    ServerEndpoint,
    bulk::BulkGate,
    clipboard::{self, SendText},
    files::{FileClient, FileService},
    identity::DeviceProfile,
    peer::PeerNode,
    service::ServiceClient,
    video::{self, Source, VideoStatus},
};
use foldvia_platform::win32::capture::WindowId;
use foldvia_protocol::{Permissions, signaling::*};
use foldvia_server::{AppState, Store, router};
use sha2::{Digest, Sha256};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};

#[path = "support/audio_probe.rs"]
mod audio_probe;
#[path = "support/media_recovery.rs"]
mod media_recovery;
#[path = "support/visual_probe.rs"]
mod visual_probe;

mod fixture {
    struct Dpi(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
    impl Dpi {
        fn physical() -> Self {
            let previous =
                unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
            assert!(!previous.0.is_null());
            Self(previous)
        }
    }
    impl Drop for Dpi {
        fn drop(&mut self) {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    use windows::{
        Win32::{
            Foundation::*,
            Graphics::{Dwm::*, Gdi::*},
            System::{
                LibraryLoader::GetModuleHandleW, SystemInformation::GetTickCount64,
                Threading::GetCurrentProcessId,
            },
            UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
        },
        core::{BOOL, w},
    };
    unsafe extern "system" fn paint(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if message == WM_MOUSEACTIVATE {
            // The host and viewer normally have independent desktops. Real
            // injected host clicks must not steal the same-machine viewer's
            // foreground. Keep ordinary WGC-capturable window styles.
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if message == WM_LBUTTONUP && unsafe { GetMessageExtraInfo() }.0 as usize != LOCAL_STIMULUS
        {
            let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
            if state != 0 {
                let observation = unsafe { &*(state as *const InputObservation) };
                observation
                    .last_click_at
                    .store(super::visual_probe::ticks() as u64, Ordering::Release);
                observation.position.store(lp.0 as u64, Ordering::Release);
                observation.clicks.fetch_add(1, Ordering::AcqRel);
                if observation.click_stimulus.load(Ordering::Acquire) {
                    observation.click_paint.store(true, Ordering::Release);
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
        }
        if message == WM_PAINT {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rect = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rect).unwrap();
            }
            let phase = unsafe { GetTickCount64() } / 16;
            for column in 0..8 {
                let color = COLORREF(
                    (((phase + column as u64 * 31) % 192 + 32) as u32)
                        | (((column * 29 + 32) as u32) << 8)
                        | (((7 - column) * 29 + 32) as u32) << 16,
                );
                let brush = unsafe { CreateSolidBrush(color) };
                let bar = RECT {
                    left: rect.right * column / 8,
                    right: rect.right * (column + 1) / 8,
                    ..rect
                };
                unsafe {
                    FillRect(dc, &bar, brush);
                    let _ = DeleteObject(brush.into());
                }
            }
            unsafe {
                let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                if state != 0 {
                    let state = &*(state as *const InputObservation);
                    if let Some(samples) = state.source.lock().unwrap().as_mut() {
                        let sequence = if state.changing.load(Ordering::Acquire)
                            || state.click_paint.swap(false, Ordering::AcqRel)
                        {
                            samples.len() as u64 + 1
                        } else {
                            samples.last().map_or(1, |(id, _)| *id)
                        };
                        let painted = super::visual_probe::ticks();
                        for (side, code) in [sequence & 63, (sequence >> 6) & 63]
                            .into_iter()
                            .enumerate()
                        {
                            let level = |bits: u64| (32 + 64 * (bits & 3)) as u32;
                            let color = COLORREF(
                                level(code) | (level(code >> 2) << 8) | (level(code >> 4) << 16),
                            );
                            let center = rect.right / 2;
                            let marker = RECT {
                                left: if side == 0 { rect.right / 3 } else { center },
                                right: if side == 0 {
                                    center
                                } else {
                                    rect.right * 2 / 3
                                },
                                top: rect.bottom / 3,
                                bottom: rect.bottom * 2 / 3,
                            };
                            let brush = CreateSolidBrush(color);
                            FillRect(dc, &marker, brush);
                            let _ = DeleteObject(brush.into());
                        }
                        if samples.last().is_none_or(|(id, _)| *id != sequence) {
                            samples.push((sequence, painted));
                        }
                    }
                }
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, message, wp, lp) }
    }
    // The local stimulus and remote host share a cursor on this test desktop.
    // Never count a local click redirected to the source as remote delivery.
    const LOCAL_STIMULUS: usize = 0x464f4c44;
    static TITLE_SIDE: AtomicBool = AtomicBool::new(false);
    #[derive(Default)]
    pub struct InputObservation {
        pub clicks: AtomicU64,
        pub last_click_at: AtomicU64,
        pub position: AtomicU64,
        pub source: Mutex<Option<Vec<(u64, i64)>>>,
        pub changing: AtomicBool,
        pub click_stimulus: AtomicBool,
        click_paint: AtomicBool,
    }
    pub struct SourceWindow {
        pub input: Arc<InputObservation>,
        pub raw: isize,
        pub animated: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }
    impl SourceWindow {
        pub fn visible_at_samples(&self) -> [bool; 4] {
            let _dpi = Dpi::physical();
            let hwnd = HWND(self.raw as _);
            let mut rect = RECT::default();
            unsafe {
                DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    std::ptr::from_mut(&mut rect).cast(),
                    std::mem::size_of::<RECT>() as u32,
                )
                .unwrap();
            }
            [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)].map(|(x, y)| {
                let point = POINT {
                    x: rect.left + ((rect.right - rect.left - 1) as f64 * x).round() as i32,
                    y: rect.top + ((rect.bottom - rect.top - 1) as f64 * y).round() as i32,
                };
                unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) == hwnd }
            })
        }
        pub fn expose(&self) {
            println!(
                "owned source visibility before restoring Z order: {:?}",
                self.visible_at_samples()
            );
            unsafe {
                SetWindowPos(
                    HWND(self.raw as _),
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
                .unwrap();
                DwmFlush().unwrap();
            }
            assert!(
                self.visible_at_samples().into_iter().all(|visible| visible),
                "source must be visible before timing real input"
            );
        }
        pub fn open() -> Self {
            Self::open_sized(960, 600)
        }
        pub fn open_sized(width: i32, height: i32) -> Self {
            let input = Arc::new(InputObservation::default());
            let recording = input.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stopping = stop.clone();
            let animated = Arc::new(AtomicBool::new(true));
            let animation = animated.clone();
            let (created, receive) = mpsc::sync_channel(1);
            let thread = thread::spawn(move || {
                unsafe {
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                }
                let module = unsafe { GetModuleHandleW(None).unwrap() };
                let class = WNDCLASSW {
                    hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap() },
                    lpfnWndProc: Some(paint),
                    hInstance: HINSTANCE(module.0),
                    lpszClassName: w!("FoldviaLiveVideoFixture"),
                    ..Default::default()
                };
                static CLASS: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
                assert_ne!(*CLASS.get_or_init(|| unsafe { RegisterClassW(&class) }), 0);
                let window = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        class.lpszClassName,
                        w!("Foldvia live video verification"),
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        80,
                        80,
                        width,
                        height,
                        None,
                        None,
                        Some(HINSTANCE(module.0)),
                        None,
                    )
                    .unwrap()
                };

                unsafe {
                    SetWindowLongPtrW(window, GWLP_USERDATA, Arc::as_ptr(&recording) as isize);
                }
                created.send(window.0 as isize).unwrap();
                let mut next_paint = std::time::Instant::now();
                while !stopping.load(Ordering::Acquire) {
                    let mut message = MSG::default();
                    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                        unsafe {
                            let _ = TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                    let now = std::time::Instant::now();
                    if animation.load(Ordering::Acquire) && now >= next_paint {
                        unsafe {
                            let _ = InvalidateRect(Some(window), None, false);
                        }
                        next_paint = now + Duration::from_millis(16);
                    }
                    let wait = if animation.load(Ordering::Acquire) {
                        next_paint
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis()
                            .clamp(1, 16) as u32
                    } else {
                        16
                    };
                    unsafe {
                        MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                }
                unsafe {
                    let _ = DestroyWindow(window);
                }
            });
            Self {
                input,
                raw: receive.recv_timeout(Duration::from_secs(3)).unwrap(),
                stop,
                animated,
                thread: Some(thread),
            }
        }
        pub fn resize(&self) {
            unsafe {
                let previous =
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let result = SetWindowPos(
                    HWND(self.raw as _),
                    None,
                    0,
                    0,
                    1180,
                    720,
                    SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
                );
                SetThreadDpiAwarenessContext(previous);
                result.unwrap();
            }
        }
        pub fn assert_click(&self, fraction: (f64, f64)) {
            let _dpi = Dpi::physical();
            let mut rect = RECT::default();
            unsafe {
                DwmGetWindowAttribute(
                    HWND(self.raw as _),
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    std::ptr::from_mut(&mut rect).cast(),
                    std::mem::size_of::<RECT>() as u32,
                )
                .unwrap();
            }
            let mut expected = POINT {
                x: rect.left + ((rect.right - rect.left - 1) as f64 * fraction.0).round() as i32,
                y: rect.top + ((rect.bottom - rect.top - 1) as f64 * fraction.1).round() as i32,
            };
            assert!(unsafe { ScreenToClient(HWND(self.raw as _), &mut expected) }.as_bool());
            let position = self.input.position.load(Ordering::Acquire);
            let x = position as u16 as i16 as i32;
            let y = (position >> 16) as u16 as i16 as i32;
            assert!(
                (x - expected.x).abs() <= 2 && (y - expected.y).abs() <= 2,
                "remote click ({x},{y}) missed captured point ({},{})",
                expected.x,
                expected.y
            );
        }
    }
    impl Drop for SourceWindow {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.thread.take().unwrap().join().unwrap();
        }
    }
    pub struct Viewer(pub isize);
    impl Viewer {
        pub fn input_state(&self) -> String {
            let mut cursor = POINT::default();
            unsafe {
                GetCursorPos(&mut cursor).unwrap();
            }
            format!(
                "viewer={:?}, foreground={:?}, cursor={cursor:?}, cursor_window={:?}",
                HWND(self.0 as _),
                unsafe { GetForegroundWindow() },
                unsafe { GetAncestor(WindowFromPoint(cursor), GA_ROOT) }
            )
        }
        pub fn cover_source(&self) {
            let _dpi = Dpi::physical();
            unsafe {
                SetWindowPos(
                    HWND(self.0 as _),
                    Some(HWND_TOP),
                    20,
                    20,
                    1100,
                    800,
                    SWP_NOACTIVATE,
                )
                .unwrap();
            }
        }
        pub fn find() -> Self {
            unsafe extern "system" fn enumerate(hwnd: HWND, lp: LPARAM) -> BOOL {
                let mut pid = 0;
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                }
                if pid == unsafe { GetCurrentProcessId() } {
                    let mut class = [0; 128];
                    let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
                    if String::from_utf16_lossy(&class[..length]) == "FoldviaGpuViewer" {
                        unsafe { &mut *(lp.0 as *mut Vec<isize>) }.push(hwnd.0 as isize);
                    }
                }
                true.into()
            }
            let mut windows = Vec::<isize>::new();
            unsafe {
                EnumWindows(
                    Some(enumerate),
                    LPARAM(std::ptr::from_mut(&mut windows) as isize),
                )
                .unwrap();
            }
            assert_eq!(
                windows.len(),
                1,
                "expected one viewer owned by this test process"
            );
            Self(windows[0])
        }
        pub fn minimize(&self) {
            unsafe {
                let _ = ShowWindowAsync(HWND(self.0 as _), SW_MINIMIZE);
            }
        }
        pub fn restore(&self) {
            unsafe {
                let _ = ShowWindowAsync(HWND(self.0 as _), SW_RESTORE);
            }
        }
        pub fn resize(&self) {
            self.resize_for_width(820);
        }
        pub fn resize_for_width(&self, width: i32) {
            let _dpi = Dpi::physical();
            unsafe {
                let mut monitor = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                assert!(
                    GetMonitorInfoW(
                        MonitorFromWindow(HWND(self.0 as _), MONITOR_DEFAULTTONEAREST),
                        &mut monitor
                    )
                    .as_bool()
                );
                let work = monitor.rcWork;
                SetWindowPos(
                    HWND(self.0 as _),
                    None,
                    work.right - width - 40,
                    work.top + 80,
                    width,
                    920,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
                .unwrap();
            }
        }
        pub fn click(&self, source: (u32, u32), fraction: (f64, f64)) -> std::time::Instant {
            let _dpi = Dpi::physical();
            let hwnd = HWND(self.0 as _);
            unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )
                .unwrap();
                if !SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() != hwnd {
                    // Use the same native action as a local user, without
                    // merging the viewer's queue with a Tokio worker queue.
                    let mut rect = RECT::default();
                    GetWindowRect(hwnd, &mut rect).unwrap();
                    Self::inject_at(
                        hwnd,
                        POINT {
                            // Distinct activation points prevent a title-bar
                            // double click from maximizing the owned viewer.
                            x: rect.left
                                + if TITLE_SIDE.fetch_xor(true, Ordering::Relaxed) {
                                    100
                                } else {
                                    220
                                },
                            y: rect.top + 16,
                        },
                    );
                }
            }
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while unsafe { GetForegroundWindow() } != hwnd && std::time::Instant::now() < deadline {
                assert!(
                    unsafe { IsWindow(Some(hwnd)) }.as_bool(),
                    "owned viewer closed before input"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                unsafe { GetForegroundWindow() },
                hwnd,
                "refusing input outside the owned viewer"
            );
            let mut rect = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rect).unwrap();
            }
            let scale =
                (rect.right as f64 / source.0 as f64).min(rect.bottom as f64 / source.1 as f64);
            let width = (source.0 as f64 * scale).round();
            let height = (source.1 as f64 * scale).round();
            let mut position = POINT {
                x: ((rect.right as f64 - width) / 2.0 + (width - 1.0) * fraction.0).round() as i32,
                y: ((rect.bottom as f64 - height) / 2.0 + (height - 1.0) * fraction.1).round()
                    as i32,
            };
            assert!(unsafe { ClientToScreen(hwnd, &mut position) }.as_bool());
            Self::inject_at(hwnd, position)
        }
        fn inject_at(hwnd: HWND, position: POINT) -> std::time::Instant {
            let hit = unsafe { GetAncestor(WindowFromPoint(position), GA_ROOT) };
            if hit != hwnd {
                let mut class = [0; 128];
                let count = unsafe { GetClassNameW(hit, &mut class) } as usize;
                let mut rect = RECT::default();
                let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
                eprintln!(
                    "owned injection precondition: point={position:?}, viewer={hwnd:?} {rect:?}, hit={hit:?} class={}",
                    String::from_utf16_lossy(&class[..count])
                );
            }
            assert_eq!(
                hit, hwnd,
                "refusing mouse injection outside the owned viewer"
            );
            let axis = |p: i32, origin: i32, size: i32| {
                (((p - origin) as i64 * 65536 + 32768) / size as i64).clamp(0, 65535) as i32
            };
            let dx = axis(
                position.x,
                unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) },
                unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) },
            );
            let dy = axis(
                position.y,
                unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) },
                unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) },
            );
            let mouse = |flags| INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        dwFlags: flags
                            | MOUSEEVENTF_MOVE
                            | MOUSEEVENTF_ABSOLUTE
                            | MOUSEEVENTF_VIRTUALDESK,
                        dwExtraInfo: LOCAL_STIMULUS,
                        ..Default::default()
                    },
                },
            };
            let events = [mouse(MOUSEEVENTF_LEFTDOWN), mouse(MOUSEEVENTF_LEFTUP)];
            let injected = std::time::Instant::now();
            assert_eq!(
                unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) },
                2
            );
            injected
        }
        pub fn close(&self) {
            unsafe {
                let _ = PostMessageW(Some(HWND(self.0 as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
    impl Drop for Viewer {
        fn drop(&mut self) {
            self.close();
        }
    }
}

async fn next_status(
    receiver: &mut mpsc::Receiver<VideoStatus>,
    jobs: &mut JoinSet<Result<video::VideoEnd, video::VideoError>>,
    trace: &mut Vec<VideoStatus>,
) -> VideoStatus {
    let status = tokio::select! {
        status = receiver.recv() => status.expect("video status channel closed"),
        result = jobs.join_next() => panic!("live video ended early: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(12)) => panic!("live video status timed out"),
    };
    trace.push(status.clone());
    status
}

fn observe_input_feedback(
    observer: &visual_probe::MarkerObserver,
    source: &fixture::InputObservation,
    raw: isize,
    size: (u32, u32),
) -> Vec<(u64, i64, Option<i64>)> {
    // The main task owns and closes this viewer. Click validates ownership
    // and hit testing before it injects any input.
    let viewer = std::mem::ManuallyDrop::new(fixture::Viewer(raw));
    std::thread::sleep(Duration::from_millis(150));
    let mut report = Vec::new();
    for sample in 0..32 {
        let sequence = source
            .source
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .last()
            .unwrap()
            .0
            + 1;
        let clicked = viewer.click(size, (0.25, 0.25));
        let injected = visual_probe::ticks() - (clicked.elapsed().as_nanos() / 100) as i64;
        let (samples, _) = observer.observe(Duration::from_millis(250));
        let seen = samples
            .into_iter()
            .find_map(|(id, _, seen)| (id == Some(sequence)).then_some(seen));
        let received = source
            .last_click_at
            .load(std::sync::atomic::Ordering::Acquire) as i64;
        let painted = source
            .source
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .find(|(id, _)| *id == sequence)
            .map(|(_, at)| *at);
        println!(
            "visual input {sample}: injected={injected}, source_received={received}, source_painted={painted:?}, seen={seen:?}"
        );
        report.push((sequence, injected, seen));
        if seen.is_none() {
            break;
        }
    }
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an unlocked interactive Windows desktop and hardware H.264 codecs"]
async fn wgc_hardware_video_files_resize_pause_and_resume() {
    tokio::time::timeout(
        Duration::from_secs(50),
        run_case(
            Default::default(),
            foldvia_protocol::Route::Lan,
            false,
            false,
        ),
    )
    .await
    .expect("real desktop acceptance timed out");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires unlocked Windows desktop and hardware H.264; custom negotiated profile"]
async fn wgc_custom_resolution_fps_and_bitrate_are_negotiated_end_to_end() {
    tokio::time::timeout(
        Duration::from_secs(50),
        run_case(
            foldvia_protocol::video::VideoRequest {
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate: 4_000_000,
            },
            foldvia_protocol::Route::Lan,
            false,
            false,
        ),
    )
    .await
    .expect("custom-profile desktop acceptance timed out");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires unlocked Windows desktop and hardware H.264; current-server relay"]
async fn wgc_hardware_video_through_current_server_relay() {
    tokio::time::timeout(
        Duration::from_secs(55),
        run_case(
            Default::default(),
            foldvia_protocol::Route::Relay,
            false,
            false,
        ),
    )
    .await
    .expect("relay hardware acceptance timed out");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "bounded mixed-load tail regression: three fresh LAN and three fresh relay sessions, original 15 s transfer deadline"]
async fn repeated_mixed_load_keeps_file_and_text_deadline() {
    for route in [foldvia_protocol::Route::Lan, foldvia_protocol::Route::Relay] {
        for round in 0..3 {
            println!("mixed-load tail regression route={route:?} round={round}");
            tokio::time::timeout(
                Duration::from_secs(55),
                run_case(Default::default(), route, false, false),
            )
            .await
            .expect("mixed-load desktop acceptance timed out");
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires unlocked desktop, hardware H.264 and separately launched owned audio_tone fixture"]
async fn wgc_video_audio_files_and_visibility_share_authorized_relay() {
    let tone: u32 = std::env::var("REMOTELINK_AUDIO_TONE_PID")
        .expect("launch src audio_tone fixture separately before this test")
        .parse()
        .unwrap();
    assert_ne!(tone, std::process::id());
    tokio::time::timeout(
        Duration::from_secs(55),
        run_case(
            Default::default(),
            foldvia_protocol::Route::Relay,
            true,
            false,
        ),
    )
    .await
    .expect("audio/video hardware acceptance timed out");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an unlocked Windows desktop and WGC observer + H.264"]
async fn wgc_visual_cadence_and_static_resume() {
    tokio::time::timeout(
        Duration::from_secs(55),
        run_case(
            Default::default(),
            foldvia_protocol::Route::Relay,
            false,
            true,
        ),
    )
    .await
    .expect("visual marker benchmark timed out");
}
async fn run_case(
    request: foldvia_protocol::video::VideoRequest,
    route: foldvia_protocol::Route,
    audio: bool,
    visual: bool,
) {
    run_case_for(request, route, audio, visual, Duration::ZERO, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "two hours of actual authorized relay H.264/WASAPI; separately launch owned audio_tone for 7320 seconds"]
async fn two_hour_authorized_audio_video_soak() {
    assert!(
        std::env::var("REMOTELINK_AUDIO_TONE_PID")
            .unwrap()
            .parse::<u32>()
            .unwrap()
            != std::process::id()
    );
    tokio::time::timeout(
        Duration::from_secs(7320),
        run_case_for(
            Default::default(),
            foldvia_protocol::Route::Relay,
            true,
            false,
            Duration::from_secs(7200),
            false,
        ),
    )
    .await
    .expect("two-hour media acceptance timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires unlocked Windows desktop, real WGC/hardware codec and separately launched owned audio_tone; live AV source/quality negotiation"]
async fn live_source_quality_and_paused_changes_keep_the_authorized_session() {
    let tone: u32 = std::env::var("REMOTELINK_AUDIO_TONE_PID")
        .expect("launch owned audio_tone before this live AV case")
        .parse()
        .unwrap();
    assert_ne!(tone, std::process::id());
    tokio::time::timeout(
        Duration::from_secs(85),
        run_case_for(
            Default::default(),
            foldvia_protocol::Route::Relay,
            true,
            false,
            Duration::ZERO,
            true,
        ),
    )
    .await
    .expect("live switching timed out");
}

async fn run_case_for(
    request: foldvia_protocol::video::VideoRequest,
    route: foldvia_protocol::Route,
    audio: bool,
    visual: bool,
    soak: Duration,
    live: bool,
) {
    if let Ok(filter) = std::env::var("RUST_LOG") {
        let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    }
    let require_1080 = visual && std::env::var_os("FOLDVIA_VISUAL_1080P").is_some();
    let fixture = if require_1080 {
        fixture::SourceWindow::open_sized(1940, 1090)
    } else {
        fixture::SourceWindow::open()
    };
    if visual {
        *fixture.input.source.lock().unwrap() = Some(Vec::new());
        fixture
            .input
            .changing
            .store(true, std::sync::atomic::Ordering::Release);
    }
    let mut state = AppState::new(
        Store::from_connection(rusqlite::Connection::open_in_memory().unwrap()).unwrap(),
    );
    let _network = if route == foldvia_protocol::Route::Relay {
        Some(
            foldvia_server::network::NetworkServer::start(
                &mut state,
                "127.0.0.1:0".parse().unwrap(),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap(),
        )
    } else {
        None
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        ServerEndpoint::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let mut services = JoinSet::new();
    services.spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let api = ServiceClient::connect(endpoint.clone(), None)
        .await
        .unwrap();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../verification/live-video")
        .join(hex::encode(rand::random::<[u8; 8]>()));
    let host = Arc::new(
        PeerNode::start(
            api.clone(),
            DeviceProfile::server(&root.join("host"), &endpoint, &api).unwrap(),
            "Video host".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap(),
    );
    let controller = Arc::new(
        PeerNode::start(
            api.clone(),
            DeviceProfile::server(&root.join("controller"), &endpoint, &api).unwrap(),
            "Video viewer".into(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap(),
    );
    let root = root.canonicalize().unwrap();
    let account = api
        .login(
            &AccountLogin {
                name: "viewer".into(),
                password: "live-video-verification-password".into(),
            },
            true,
        )
        .await
        .unwrap();
    controller
        .profile()
        .bind(&api, &controller.lease, &controller.descriptor, &account)
        .await
        .unwrap();
    for node in [host.clone(), controller.clone()] {
        services.spawn(async move {
            loop {
                node.api().poll(&node.lease, 2).await.unwrap();
            }
        });
    }
    let permissions = Permissions {
        control: true,
        files: true,
        clipboard: true,
        audio,
    };
    let offer = api
        .join(
            &JoinRequest {
                controller: controller.lease.clone(),
                account_token: account.token.clone(),
                target: JoinTarget::Code {
                    number: host.registration().unwrap().number,
                    pin: host.registration().unwrap().pin,
                },
                permissions,
            },
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await
        .unwrap();
    api.decide(&host.lease, &offer, Some(permissions))
        .await
        .unwrap();
    let (host_peer, viewer_peer) = if route == foldvia_protocol::Route::Relay {
        api.post::<_, foldvia_protocol::network::PathPlan>(
            "session/route",
            &foldvia_protocol::network::RouteRequest {
                credential: SessionCredential {
                    session: offer.authorization.grant.session,
                    role: SessionRole::Controller,
                    secret: offer.relay_secret.clone(),
                },
                route,
            },
        )
        .await
        .unwrap();
        let queue = api.poll(&host.lease, 0).await.unwrap();
        let request = queue.paths.into_iter().find(|r| r.route == route).unwrap();
        tokio::join!(
            host.connect_relay(&request.offer, permissions, SessionRole::Host),
            controller.connect_relay(&offer, permissions, SessionRole::Controller)
        )
    } else {
        tokio::join!(host.accept(), controller.connect_auto(&offer, permissions))
    };
    let mut host_peer = host_peer.unwrap();
    let mut viewer_peer = viewer_peer.unwrap();
    let (host_clip, viewer_clip) = tokio::join!(
        host_peer.accept_stream(StreamPurpose::Clipboard),
        viewer_peer.open_stream(StreamPurpose::Clipboard)
    );
    let (host_stream, viewer_stream) = tokio::join!(
        host_peer.accept_stream(foldvia_protocol::signaling::StreamPurpose::Files),
        viewer_peer.open_stream(foldvia_protocol::signaling::StreamPurpose::Files)
    );
    let host_gate = Arc::new(
        (if audio {
            BulkGate::shared(Arc::new(foldvia_media::qos::Qos::new(30))).unwrap()
        } else {
            BulkGate::quic_only()
        })
        .with_packet_carrier(host_peer.adaptive_paths()),
    );
    let viewer_gate =
        Arc::new(BulkGate::quic_only().with_packet_carrier(viewer_peer.adaptive_paths()));
    let serving_gate = host_gate.clone();
    services.spawn(async move {
        let _ = FileService::default()
            .serve(host_stream.unwrap(), permissions, serving_gate)
            .await;
    });
    let mut files = FileClient::new(viewer_stream.unwrap(), viewer_gate.clone());
    let host_control = host_peer.take_control().unwrap();
    let host_inbox = host_peer.take_media_receiver().unwrap();
    let viewer_control = viewer_peer.take_control().unwrap();
    let viewer_inbox = viewer_peer.take_media_receiver().unwrap();
    let host_peer = Arc::new(host_peer);
    let viewer_peer = Arc::new(viewer_peer);
    let (host_text, host_requests) = mpsc::channel(1);
    let (viewer_text, viewer_requests) = mpsc::channel(1);
    let (host_incoming, mut host_texts) = mpsc::channel(1);
    let (viewer_incoming, mut viewer_texts) = mpsc::channel(1);
    let mut clipboard_jobs = JoinSet::new();
    clipboard_jobs.spawn(clipboard::run(
        host_peer.clone(),
        host_clip.unwrap(),
        host_requests,
        host_incoming,
        host_gate.clone(),
    ));
    clipboard_jobs.spawn(clipboard::run(
        viewer_peer.clone(),
        viewer_clip.unwrap(),
        viewer_requests,
        viewer_incoming,
        viewer_gate.clone(),
    ));
    let (host_status, mut host_reports) = mpsc::channel(64);
    let (viewer_status, mut viewer_reports) = mpsc::channel(64);
    let mut video_jobs = JoinSet::new();
    let inputs = video::Services::default();
    let audio_probe = audio.then(audio_probe::Probe::start);
    let (media_commands, media_receiver) = mpsc::channel(4);
    let source_settings = foldvia_core::Settings {
        capture_window: Some(foldvia_core::WindowSelection {
            id: Some(WindowId::from_raw(fixture.raw).unwrap()),
        }),
        ..Default::default()
    };
    let after_restart: foldvia_core::Settings =
        serde_json::from_slice(&serde_json::to_vec(&source_settings).unwrap()).unwrap();
    assert!(matches!(
        Source::from(&after_restart),
        Source::WindowRequired
    ));
    assert!(matches!(Source::from(&source_settings), Source::Window(_)));
    let (host_options, host_updates) = tokio::sync::watch::channel(video::Options {
        source: Source::from(&source_settings),
        ..Default::default()
    });
    let (viewer_options, viewer_updates) = tokio::sync::watch::channel(video::Options {
        request,
        ..Default::default()
    });
    video_jobs.spawn(video::run(
        host_peer.clone(),
        host_control,
        host_inbox,
        video::Options {
            source: Source::from(&source_settings),
            ..Default::default()
        },
        host_gate,
        host_status,
        video::Runtime {
            updates: Some(host_updates),
            services: inputs.clone(),
            commands: None,
            notices: None,
        },
    ));
    video_jobs.spawn(video::run(
        viewer_peer.clone(),
        viewer_control,
        viewer_inbox,
        video::Options {
            request,
            ..Default::default()
        },
        viewer_gate,
        viewer_status,
        video::Runtime {
            updates: Some(viewer_updates),
            services: inputs,
            commands: Some(media_receiver),
            notices: None,
        },
    ));
    let started = Instant::now();
    let mut viewer_trace = Vec::new();
    let mut first = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
    while first.presented < 20 {
        first = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
    }
    let startup_ms = started.elapsed().as_secs_f64() * 1000.0;
    if visual {
        use std::sync::atomic::Ordering;
        if require_1080 {
            assert_eq!(
                (first.width, first.height, first.fps),
                (1920, 1080, 60),
                "1080p qualification needs actual encoded geometry"
            );
        }
        let size = (first.width, first.height);
        let viewport = fixture::Viewer::find();
        // The 1080p source occupies more of the same display. Fit the viewer
        // alongside it so foregrounding the viewer cannot occlude source input.
        viewport.resize_for_width(if require_1080 { 480 } else { 820 });
        fixture.expose();
        let source = fixture.input.clone();
        let animated = fixture.animated.clone();
        let raw = viewport.0;
        let mut probe = tokio::task::spawn_blocking(move || {
            let observer = visual_probe::MarkerObserver::open(raw).unwrap();
            let (dynamic, empty) = observer.observe(Duration::from_secs(15));
            source.changing.store(false, Ordering::Release);
            animated.store(false, Ordering::Release);
            let quiet_since = visual_probe::ticks();
            let (stationary, _) = observer.observe(Duration::from_secs(6));
            // A compliant compositor may stop publishing frames while the
            // window is unchanged. Request a fresh frame to inspect the final
            // image after the idle period without requiring redundant Present.
            let (stationary_snapshot, _) = visual_probe::MarkerObserver::open(raw)
                .unwrap()
                .observe(Duration::from_millis(250));
            source.changing.store(true, Ordering::Release);
            animated.store(true, Ordering::Release);
            let (resumed, _) = observer.observe(Duration::from_secs(3));
            source.changing.store(false, Ordering::Release);
            animated.store(false, Ordering::Release);
            source.click_stimulus.store(true, Ordering::Release);
            let input = observe_input_feedback(&observer, &source, raw, size);
            (
                dynamic,
                empty,
                quiet_since,
                stationary,
                stationary_snapshot,
                resumed,
                input,
            )
        });
        let mut timed_status = Vec::new();
        let (dynamic, empty, quiet_since, stationary, stationary_snapshot, resumed, input_feedback) = loop {
            tokio::select! {
                result = &mut probe => break result.unwrap(),
                status = viewer_reports.recv() => {
                    timed_status.push((visual_probe::ticks(), status.expect("viewer stopped during visual sampling")));
                }
                result = video_jobs.join_next() => panic!("video stopped during visual sampling: {result:?}"),
            }
        };
        let source = fixture.input.source.lock().unwrap().take().unwrap();
        assert!(
            source.last().unwrap().0 < 4096,
            "synthetic sequence wrapped"
        );
        let stable: std::collections::HashSet<_> = stationary
            .iter()
            .skip_while(|(_, _, seen)| *seen - quiet_since < 20_000_000)
            .chain(&stationary_snapshot)
            .filter_map(|(id, _, _)| *id)
            .collect();
        let marks = visual_probe::stats(&source, &dynamic);
        let expected_stationary_id = source
            .iter()
            .rev()
            .find(|(_, at)| *at <= quiet_since + 20_000_000)
            .unwrap()
            .0;
        let report = serde_json::json!({
            "scope": "owned WGC window and independent 33x1 software readback; no persisted pixels",
            "size": [first.width, first.height], "requested_fps": first.fps,
            "initial_route": route, "final_route": viewer_peer.route(), "unit": "100ns",
            "source_id_paint_qpc": source, "observer_id_wgc_seen": dynamic,
            "empty_polls": empty, "stationary_observations": stationary, "resumed_observations": resumed,
            "stationary_expected_id": expected_stationary_id, "stationary_snapshot": stationary_snapshot,
            "input_feedback_sequence_injected_seen": input_feedback,
            "observer_statistics": marks, "viewer_status": timed_status,
            "host_status": std::iter::from_fn(||host_reports.try_recv().ok()).collect::<Vec<_>>(),
        });
        let report_path = root.join("visual-cadence.json");
        std::fs::write(&report_path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        assert!(marks["distinct_matched_pictures"].as_u64().unwrap() > 0);
        assert!(
            stationary_snapshot
                .iter()
                .any(|(id, _, _)| *id == Some(expected_stationary_id)),
            "fresh idle snapshot did not show the expected source marker; report={}",
            report_path.display()
        );
        assert_eq!(
            stable,
            std::collections::HashSet::from([expected_stationary_id]),
            "the stationary viewer must show the last stable source marker; report={}",
            report_path.display()
        );
        assert!(
            resumed
                .iter()
                .any(|(id, _, _)| id.is_some_and(|id| id > expected_stationary_id)),
            "the viewer did not show an updated picture after motion resumed; report={}",
            report_path.display()
        );
        assert!(
            input_feedback.len() == 32
                && input_feedback
                    .iter()
                    .all(|(_, injected, seen)| seen.is_some_and(|seen| seen >= *injected)),
            "at least one owned click did not produce a matching picture; report={}",
            report_path.display()
        );
        println!("visual cadence {}: {marks}", report_path.display());
        viewport.close();
        while let Some(result) = video_jobs.join_next().await {
            assert!(result.unwrap().is_ok());
        }
        return;
    }
    if audio {
        let video_generation = first.generation;
        media_commands
            .send(video::Command::RetryAudio)
            .await
            .unwrap();
        loop {
            let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
            if report.audio && report.audio_generation >= 2 {
                assert_eq!(
                    report.generation, video_generation,
                    "retrying sound must preserve the video pipeline"
                );
                break;
            }
        }
    }
    assert_eq!(first.fps, request.fps);
    assert!(
        first.width <= request.max_width
            && first.height <= request.max_height
            && first.bitrate <= request.bitrate
    );
    let viewport = fixture::Viewer::find();
    viewport.cover_source();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let clicks = fixture
        .input
        .clicks
        .load(std::sync::atomic::Ordering::Acquire);
    viewport.click((first.width, first.height), (0.5, 0.5));
    loop {
        let status = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
        if status.input_blocked == Some(foldvia_protocol::input::InputBlockReason::WindowOccluded) {
            break;
        }
    }
    assert_eq!(
        fixture
            .input
            .clicks
            .load(std::sync::atomic::Ordering::Acquire),
        clicks,
        "occluded source received a click"
    );
    println!("occluded window input explicitly blocked without ending video");
    let blocked_reports = viewer_trace.len();
    viewport.resize();
    fixture.expose();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut input_latency = Vec::new();
    let mut input_setup = Vec::new();
    for index in 0..16 {
        assert!(
            video_jobs.try_join_next().is_none(),
            "video ended before input sample {index}"
        );
        let fraction = [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)][index % 4];
        let before = fixture
            .input
            .clicks
            .load(std::sync::atomic::Ordering::Acquire);
        let prepare = Instant::now();
        let started = viewport.click((first.width, first.height), fraction);
        input_setup.push(started.duration_since(prepare).as_micros());
        while fixture
            .input
            .clicks
            .load(std::sync::atomic::Ordering::Acquire)
            == before
        {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "real viewer→QUIC/Noise→source input timed out; video task: {:?}, input={}, source_visible={:?}, last_viewer={:?}",
                video_jobs.try_join_next(),
                viewport.input_state(),
                fixture.visible_at_samples(),
                viewer_trace.last()
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        fixture.assert_click(fraction);
        let elapsed = started.elapsed().as_micros();
        println!("input sample {index}: {elapsed} us");
        input_latency.push(elapsed);
    }
    input_latency.sort_unstable();
    input_setup.sort_unstable();
    println!(
        "16 real viewer→encrypted reliable channel→source mouse clicks: p50={} us, p95={} us (local loopback including both native message loops and test polling; excludes per-sample local focus setup)",
        input_latency[8], input_latency[15]
    );
    println!(
        "per-sample foreground setup p95={} us (test preparation; separate from input delivery)",
        input_setup[15]
    );
    let source = root.join("source.bin");
    let uploaded = root.join("uploaded.bin");
    let download = root.join("download.bin");
    let payload = vec![0x6au8; 2 * 1024 * 1024 + 73];
    tokio::fs::write(&source, &payload).await.unwrap();
    let transfer_start = Instant::now();
    let file_stage = std::sync::atomic::AtomicU8::new(0);
    let text_stage = std::sync::atomic::AtomicU8::new(0);
    let download_progress = foldvia_core::files::Transfer::default();
    let mut host_trace = Vec::new();
    let clipboard_bytes = 2 * foldvia_protocol::clipboard::MAX_TEXT_BYTES;
    {
        let transfer_file = async {
            files
                .upload(&source, uploaded.to_str().unwrap().into())
                .await
                .unwrap();
            file_stage.store(1, std::sync::atomic::Ordering::Relaxed);
            files
                .download_monitored(
                    uploaded.to_str().unwrap().into(),
                    &download,
                    &download_progress,
                )
                .await
                .unwrap();
            file_stage.store(2, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                Sha256::digest(tokio::fs::read(&download).await.unwrap()),
                Sha256::digest(&payload)
            );
        };

        let transfer_text = async {
            let pattern = "中文😀x";
            let text = pattern.repeat(foldvia_protocol::clipboard::MAX_TEXT_BYTES / pattern.len());
            let text = format!(
                "{}{}",
                text,
                "x".repeat(foldvia_protocol::clipboard::MAX_TEXT_BYTES - text.len())
            );
            let (host_done, host_ack) = oneshot::channel();
            let (viewer_done, viewer_ack) = oneshot::channel();
            host_text
                .send(SendText {
                    text: zeroize::Zeroizing::new(text.clone()),
                    completed: host_done,
                })
                .await
                .unwrap();
            viewer_text
                .send(SendText {
                    text: zeroize::Zeroizing::new(text.clone()),
                    completed: viewer_done,
                })
                .await
                .unwrap();
            text_stage.store(1, std::sync::atomic::Ordering::Relaxed);
            let host = host_texts.recv().await.unwrap();
            text_stage.store(2, std::sync::atomic::Ordering::Relaxed);
            let viewer = viewer_texts.recv().await.unwrap();
            text_stage.store(3, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(*host.text, text);
            assert_eq!(*viewer.text, text);
            host.stored.send(()).unwrap();
            viewer.stored.send(()).unwrap();
            host_ack.await.unwrap().unwrap();
            viewer_ack.await.unwrap().unwrap();
            text_stage.store(4, std::sync::atomic::Ordering::Relaxed);
        };
        let transfer = async {
            tokio::join!(transfer_file, transfer_text);
        };
        tokio::pin!(transfer);
        let transfer_deadline = tokio::time::sleep(Duration::from_secs(15));
        tokio::pin!(transfer_deadline);
        loop {
            tokio::select! {
                _=&mut transfer=>break,
                result=video_jobs.join_next()=>panic!("video failed during file transfer: {result:?}"),
                result=clipboard_jobs.join_next()=>panic!("clipboard failed during video/file transfer: {result:?}"),
                status=viewer_reports.recv()=>{viewer_trace.push(status.unwrap());},
                status=host_reports.recv()=>{host_trace.push(status.unwrap());},
                _=&mut transfer_deadline=>panic!(
                    "combined load exceeded 15 s: file_stage={} (0 upload / 1 download / 2 complete), download={:?}, text_stage={} (0 enqueue / 1 host receive / 2 viewer receive / 3 ack / 4 complete), current route={:?} generation={}, host={:?}, viewer={:?}, host_quic={:?}, viewer_quic={:?}",
                    file_stage.load(std::sync::atomic::Ordering::Relaxed),
                    download_progress.progress(),
                    text_stage.load(std::sync::atomic::Ordering::Relaxed),
                    viewer_peer.route(), viewer_peer.path_generation(), host_trace.last(), viewer_trace.last(),
                    host_peer.connection.stats(), viewer_peer.connection.stats()
                ),
            }
        }
    }
    let transfer_ms = transfer_start.elapsed().as_secs_f64() * 1000.0;
    println!("video/file/duplex-text transfer completed in {transfer_ms:.3} ms");
    assert!(
        viewer_trace[blocked_reports..]
            .iter()
            .any(|s| s.input_blocked.is_none()),
        "input never recovered"
    );
    fixture.resize();
    let resized = loop {
        let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
        if report.generation > first.generation
            && report.width != first.width
            && report.presented > first.presented
        {
            break report;
        }
    };
    viewport.minimize();
    tokio::time::sleep(Duration::from_millis(500)).await;
    viewport.restore();
    let resumed = loop {
        let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
        if report.generation > resized.generation && report.presented >= resized.presented + 60 {
            break report;
        }
    };
    for _ in 0..5 {
        viewport.minimize();
        tokio::time::sleep(Duration::from_millis(80)).await;
        viewport.restore();
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let recovered = loop {
        let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
        if report.generation > resumed.generation
            && report.presented >= resumed.presented + 60
            && (!live || !audio || report.audio)
        {
            break report;
        }
    };
    if live {
        let audio_before = audio_probe.as_ref().map(|probe| probe.signal_packets());
        let alternative = fixture::SourceWindow::open_sized(780, 480);
        let alternative_source = Source::Window(WindowId::from_raw(alternative.raw).unwrap());
        host_options.send_replace(video::Options {
            source: alternative_source.clone(),
            ..Default::default()
        });
        let small = foldvia_protocol::video::VideoRequest {
            max_width: 480,
            max_height: 270,
            fps: 24,
            bitrate: 2_000_000,
        };
        viewer_options.send_replace(video::Options {
            request: small,
            ..Default::default()
        });
        let switched = loop {
            let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
            if report.generation > recovered.generation
                && report.width <= 480
                && report.height <= 270
                && report.fps == 24
                && report.presented > recovered.presented + 12
            {
                break report;
            }
        };
        if audio {
            assert!(switched.audio);
            assert_eq!(
                switched.audio_generation, recovered.audio_generation,
                "source/quality changes restarted independent audio"
            );
        }
        // Rapid local intent is coalesced; the final value must be negotiated.
        for fps in [30, 40, 50, 60, 45] {
            viewer_options.send_replace(video::Options {
                request: foldvia_protocol::video::VideoRequest { fps, ..request },
                ..Default::default()
            });
        }
        let final_request = foldvia_protocol::video::VideoRequest { fps: 45, ..request };
        let changed = loop {
            let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
            if report.generation > switched.generation
                && report.fps == 45
                && report.width > 480
                && report.presented > switched.presented + 12
            {
                break report;
            }
        };
        if audio {
            assert!(changed.audio);
            assert_eq!(changed.audio_generation, switched.audio_generation);
        }
        viewport.minimize();
        tokio::time::sleep(Duration::from_millis(400)).await;
        host_options.send_replace(video::Options {
            source: Source::from(&source_settings),
            ..Default::default()
        });
        viewer_options.send_replace(video::Options {
            request: small,
            ..Default::default()
        });
        tokio::time::sleep(Duration::from_millis(250)).await;
        viewport.restore();
        let restored = loop {
            let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
            if report.generation > changed.generation
                && report.fps == 24
                && report.width <= 480
                && report.presented > changed.presented + 12
                && (!audio || report.audio)
            {
                break report;
            }
        };
        // Same authorized connections and file service survive the switches.
        files
            .upload(
                &source,
                uploaded.with_extension("live").to_str().unwrap().into(),
            )
            .await
            .unwrap();
        assert!(host_peer.connection.close_reason().is_none());
        assert!(viewer_peer.connection.close_reason().is_none());
        viewer_options.send_replace(video::Options {
            request: final_request,
            ..Default::default()
        });
        loop {
            let report = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
            if report.generation > restored.generation
                && report.fps == 45
                && report.presented > restored.presented + 12
            {
                break;
            }
        }
        if let Some(before) = audio_before {
            assert!(
                audio_probe.as_ref().unwrap().signal_packets() > before,
                "owned audio signal did not progress across live changes"
            );
        }
        println!(
            "live switch: source/quality, coalesced preferences, paused changes, resumed video and existing authorized file channel passed"
        );
    }
    if !soak.is_zero() {
        let start = Instant::now();
        let mut checkpoint = start;
        let mut presented = recovered.presented;
        let probe = audio_probe
            .as_ref()
            .expect("soak requires the owned audio observer");
        let mut signals = probe.signal_packets();
        while start.elapsed() < soak {
            let status = next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
            assert_eq!(
                status.generation, recovered.generation,
                "unexpected video restart during soak"
            );
            assert!(
                status.audio,
                "audio failed during soak: {:?}",
                status.audio_status
            );
            // Retain bounded diagnostics; the soak does not need every status
            // sample from two hours of operation in its final JSON.
            if viewer_trace.len() > 256 {
                viewer_trace.drain(..128);
            }
            while let Ok(status) = host_reports.try_recv() {
                host_trace.push(status);
            }
            if host_trace.len() > 256 {
                host_trace.drain(..128);
            }
            if checkpoint.elapsed() >= Duration::from_secs(30) {
                assert!(status.presented > presented, "video stalled during soak");
                let observed = probe.signal_packets();
                let sound_packets = observed - signals;
                assert!(sound_packets >= 20, "owned audio disappeared during soak");
                println!(
                    "soak seconds={} presented={} sound_packets={} generation={}",
                    start.elapsed().as_secs(),
                    status.presented,
                    sound_packets,
                    status.generation
                );
                signals = observed;
                checkpoint = Instant::now();
                presented = status.presented;
            }
        }
        println!(
            "continuous audio/video hold completed: {} seconds",
            start.elapsed().as_secs()
        );
    }
    // Static content is valid indefinitely; it must not trigger a fake stall.
    fixture
        .animated
        .store(false, std::sync::atomic::Ordering::Release);
    let still_until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < still_until {
        next_status(&mut viewer_reports, &mut video_jobs, &mut viewer_trace).await;
    }
    viewport.close();
    while let Some(result) = video_jobs.join_next().await {
        assert_eq!(result.unwrap().unwrap(), video::VideoEnd::Stopped);
    }
    let sound = audio_probe.map(audio_probe::Probe::finish);
    if let Some(sound) = &sound {
        assert!(
            sound.signal_packets >= 20,
            "native playback did not deliver the owned 997-Hz signal: {}",
            serde_json::to_string(sound).unwrap()
        );
        assert!(
            viewer_trace.iter().any(|status| status.audio),
            "audio never reached negotiated ready state"
        );
    }
    // The fixture retains Peer Arcs independently of the production session
    // owner. Close the connection before joining auxiliary runtimes.
    viewer_peer
        .connection
        .close(0u32.into(), b"fixture complete");
    while let Some(result) = clipboard_jobs.join_next().await {
        assert_eq!(result.unwrap(), Ok(()));
    }
    while let Ok(report) = host_reports.try_recv() {
        host_trace.push(report);
    }
    assert!(host_trace.iter().all(|r| r.udp_overruns == 0));
    assert!(viewer_trace.iter().all(|r| r.udp_overruns == 0));
    let final_host = host_trace.last().unwrap();
    assert!(final_host.scheduled_frames >= 120);
    assert!(
        final_host.deadline_drops * 20 <= final_host.encoded_frames,
        "too many clean-path frame admission failures"
    );
    let report = serde_json::json!({"source":"own animated GDI fixture captured by production WGC", "network":"authenticated QUIC + independently encrypted native UDP on loopback", "startup_to_20_presentations_ms":startup_ms,"input_click_samples":input_latency.len(),"input_click_p50_us":input_latency[8],"input_click_p95_us":input_latency[15],"input_focus_setup_p95_us":input_setup[15],"input_latency_scope":"SendInput at own viewer to source WndProc; excludes per-sample focus setup; includes test polling","input_coordinate_tolerance_px":2,"input_polling_included":true,"file_roundtrip_bytes":payload.len()*2,"file_roundtrip_ms":transfer_ms,"initial_size":[first.width,first.height],"resized_size":[resized.width,resized.height],"generations":recovered.generation,"presented":recovered.presented,"rapid_visibility_cycles":5,"host_trace":host_trace,"viewer_trace":viewer_trace,"static_seconds":6,"gpu_readbacks":0});
    let mut report = report;
    report["initial_route"] = serde_json::to_value(route).unwrap();
    report["route"] = serde_json::to_value(host_peer.route()).unwrap();
    report["adaptive_paths"] = host_peer.adaptive_paths().into();
    report["concurrent_clipboard_bytes"] = clipboard_bytes.into();
    report["requested_video_profile"] = serde_json::to_value(request).unwrap();
    report["audio"] = serde_json::to_value(sound).unwrap();
    report["continuous_media_seconds"] = soak.as_secs().into();
    report["audio_source"] = if audio {
        "separately launched owned 997-Hz tone; production system capture excludes Foldvia process; native receiver measurement includes only this test's rendered audio; no saved samples".into()
    } else {
        serde_json::Value::Null
    };
    report["application_upload_limit_mbps"] = if audio {
        30.into()
    } else {
        serde_json::Value::Null
    };
    report["input_latency_samples_sorted_us"] = serde_json::to_value(&input_latency).unwrap();
    report["local_input_p95_budget_us"] = 100_000.into();
    report["occluded_input_block_and_recovery"] = true.into();
    report["clipboard_scope"] =
        "synthetic text through real encrypted runtime; no OS clipboard access".into();
    tokio::fs::create_dir_all(root.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(
        root.parent().unwrap().join(format!(
            "{}profile-{}x{}-{}fps.json",
            if audio {
                "relay-audio-"
            } else if route == foldvia_protocol::Route::Relay {
                "relay-"
            } else {
                ""
            },
            request.max_width,
            request.max_height,
            request.fps
        )),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .await
    .unwrap();
    println!("{report}");
    assert!(
        input_latency[15] < 100_000,
        "local viewer input P95 exceeded 100 ms: {} us",
        input_latency[15]
    );
    services.abort_all();
}
