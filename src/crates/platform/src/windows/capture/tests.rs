//! Real WGC/D3D11 fixture. It creates only its own window; pixel readbacks are
//! restricted to that known test picture, never a user's desktop or application.
use super::*;
use std::sync::OnceLock;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::w,
};
#[path = "benchmark.rs"]
mod benchmark;
#[path = "quality.rs"]
mod quality;

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
struct TestWindow {
    hwnd: HWND,
    graphics: GraphicsDevice,
    chain: IDXGISwapChain1,
    view: Option<ID3D11RenderTargetView>,
}
impl TestWindow {
    fn new() -> Self {
        let instance = unsafe { GetModuleHandleW(None).unwrap() };
        static CLASS: OnceLock<u16> = OnceLock::new();
        let _ = CLASS.get_or_init(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: HINSTANCE(instance.0),
                lpszClassName: w!("FoldviaWgcHardwareCheck"),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassW(&class) };
            assert_ne!(atom, 0);
            atom
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("FoldviaWgcHardwareCheck"),
                w!("Foldvia WGC hardware verification"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                120,
                120,
                640,
                400,
                None,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )
            .unwrap()
        };
        let monitor = unsafe {
            windows::Win32::Graphics::Gdi::MonitorFromWindow(
                hwnd,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
            )
        };
        let graphics = GraphicsDevice::open(target::monitor_adapter(monitor).unwrap()).unwrap();
        let adapter = unsafe {
            graphics
                .device
                .cast::<IDXGIDevice>()
                .unwrap()
                .GetAdapter()
                .unwrap()
        };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent().unwrap() };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            ..Default::default()
        };
        let chain = unsafe {
            factory
                .CreateSwapChainForHwnd(&graphics.device, hwnd, &desc, None, None)
                .unwrap()
        };
        let mut fixture = Self {
            hwnd,
            graphics,
            chain,
            view: None,
        };
        fixture.make_view();
        fixture.draw([0.25, 0.5, 0.75, 1.0]);
        fixture
    }
    fn make_view(&mut self) {
        let buffer: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0).unwrap() };
        unsafe {
            self.graphics
                .device
                .CreateRenderTargetView(&buffer, None, Some(&mut self.view))
                .unwrap();
        }
    }
    fn messages(&self) {
        let mut message = MSG::default();
        while unsafe { PeekMessageW(&mut message, Some(self.hwnd), 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    fn draw(&self, color: [f32; 4]) {
        self.draw_with_sync(color, 0);
    }
    fn draw_with_sync(&self, color: [f32; 4], sync_interval: u32) {
        self.messages();
        unsafe {
            self.graphics
                .context
                .ClearRenderTargetView(self.view.as_ref().unwrap(), &color);
            self.chain
                .Present(sync_interval, DXGI_PRESENT(0))
                .ok()
                .unwrap();
        }
    }
    fn draw_bars(&self) {
        self.messages();
        let texture: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0).unwrap() };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        let context: ID3D11DeviceContext1 = self.graphics.context.cast().unwrap();
        let colors = [
            [0.12, 0.25, 0.5, 1.0],
            [0.75, 0.5, 0.25, 1.0],
            [0.1, 0.7, 0.3, 1.0],
            [0.3, 0.15, 0.8, 1.0],
            [0.9, 0.8, 0.2, 1.0],
            [0.2, 0.4, 0.9, 1.0],
            [0.6, 0.2, 0.3, 1.0],
            [0.5, 0.5, 0.5, 1.0],
        ];
        for (index, color) in colors.iter().enumerate() {
            let rect = RECT {
                left: desc.Width as i32 * index as i32 / 8,
                top: 0,
                right: desc.Width as i32 * (index as i32 + 1) / 8,
                bottom: desc.Height as i32,
            };
            unsafe {
                context.ClearView(self.view.as_ref().unwrap(), color, Some(&[rect]));
            }
        }
        unsafe {
            self.chain.Present(0, DXGI_PRESENT(0)).ok().unwrap();
        }
    }
    fn resize(&mut self, width: i32, height: i32) {
        self.view = None;
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                width,
                height,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .unwrap();
            self.chain
                .ResizeBuffers(2, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                .unwrap();
        }
        self.make_view();
        self.draw([0.25, 0.5, 0.75, 1.0]);
    }
    fn id(&self) -> WindowId {
        WindowId::from_raw(self.hwnd.0 as isize).unwrap()
    }
}
impl Drop for TestWindow {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.hwnd)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
    }
}

fn frame(capture: &mut WgcCapture, window: &TestWindow) -> CaptureFrame {
    frame_with_pump(capture, || window.messages())
}
fn frame_with_pump(capture: &mut WgcCapture, mut pump: impl FnMut()) -> CaptureFrame {
    let start = Instant::now();
    loop {
        pump();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "WGC did not produce a frame"
        );
        match capture.next(Duration::from_millis(20)).unwrap() {
            Some(CaptureEvent::Frame(frame)) => return frame,
            Some(CaptureEvent::SizeChanged { .. }) => {
                assert!(capture.complete_reconfigure().unwrap())
            }
            None => {}
            _ => panic!("unexpected capture state"),
        }
    }
}
fn center_pixel(frame: &CaptureFrame, graphics: &GraphicsDevice) -> [u8; 4] {
    let info = frame.info();
    let _read = frame.gpu_read().unwrap();
    texture_pixel(&frame.texture, info.width, info.height, graphics)
}
fn texture_pixel(
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
    graphics: &GraphicsDevice,
) -> [u8; 4] {
    texture_region(
        texture,
        D3D11_BOX {
            left: width / 2,
            top: height / 2,
            front: 0,
            right: width / 2 + 1,
            bottom: height / 2 + 1,
            back: 1,
        },
        graphics,
    )[0]
}
fn texture_region(
    texture: &ID3D11Texture2D,
    region: D3D11_BOX,
    graphics: &GraphicsDevice,
) -> Vec<[u8; 4]> {
    let width = region.right - region.left;
    let height = region.bottom - region.top;
    assert!(width > 0 && height > 0 && width as u64 * height as u64 <= 4_000_000);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut staging = None;
    unsafe {
        graphics
            .device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .unwrap();
    }
    let staging = staging.unwrap();
    unsafe {
        graphics
            .context
            .CopySubresourceRegion(&staging, 0, 0, 0, 0, texture, 0, Some(&region));
    }
    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        graphics
            .context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .unwrap();
        assert!(map.RowPitch >= width * 4 && !map.pData.is_null());
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            pixels.extend_from_slice(std::slice::from_raw_parts(
                map.pData
                    .cast::<u8>()
                    .add((y * map.RowPitch) as usize)
                    .cast::<[u8; 4]>(),
                width as usize,
            ));
        }
        graphics.context.Unmap(&staging, 0);
        pixels
    }
}
#[test]
fn dropped_frames_accumulate_all_dirty_regions() {
    let mut damage = Damage::Changed(DirtyRect {
        x: 10,
        y: 20,
        width: 10,
        height: 10,
    });
    damage.merge(Damage::Changed(DirtyRect {
        x: 100,
        y: 80,
        width: 5,
        height: 5,
    }));
    assert_eq!(
        damage,
        Damage::Changed(DirtyRect {
            x: 10,
            y: 20,
            width: 95,
            height: 65
        })
    );
    damage.merge(Damage::Unchanged);
    assert_eq!(
        damage,
        Damage::Changed(DirtyRect {
            x: 10,
            y: 20,
            width: 95,
            height: 65
        })
    );
    damage.merge(Damage::Full);
    assert_eq!(damage, Damage::Full);
}

#[test]
#[ignore = "real WGC window, native dirty regions/cursor/rate, GPU pixels, resize and closure"]
fn actual_wgc_window_lifecycle_and_quality() {
    let _timer = crate::RealtimeScheduling::acquire().unwrap();
    let mut window = TestWindow::new();
    let mut capture = WgcCapture::open(
        CaptureTarget::Window(window.id()),
        CaptureOptions::default(),
    )
    .unwrap();
    assert!(windows().unwrap().iter().any(|w| w.id == window.id()));
    let initial = frame(&mut capture, &window);
    assert_eq!(initial.info().damage, Damage::Full);
    let pixel = center_pixel(&initial, capture.graphics());
    for (actual, expected) in pixel.into_iter().zip([191, 128, 64, 255]) {
        assert!(
            (actual as i32 - expected).abs() <= 3,
            "captured fixture BGRA {pixel:?}"
        );
    }
    let first_size = (initial.info().width, initial.info().height);
    if capture.capabilities().cursor_control {
        capture.set_cursor(false).unwrap();
        capture.set_cursor(true).unwrap();
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let handles = || {
            let mut count = 0;
            unsafe {
                GetProcessHandleCount(GetCurrentProcess(), &mut count).unwrap();
            }
            count
        };
        let before = handles();
        for _ in 0..200 {
            capture.set_cursor(false).unwrap();
            capture.set_cursor(true).unwrap();
        }
        let after = handles();
        // One still-live capture; allow the two asynchronous frame-pool
        // notifications, not a handle per property change.
        assert!(
            after <= before + 2,
            "cursor composition toggles grew handles {before}->{after}"
        );
        println!("one live WGC capture, 200 cursor composition pairs: handles {before}->{after}");
    }
    window.resize(820, 500);
    let start = Instant::now();
    loop {
        window.messages();
        assert!(start.elapsed() < Duration::from_secs(3));
        if matches!(
            capture.next(Duration::from_millis(20)).unwrap(),
            Some(CaptureEvent::SizeChanged { .. })
        ) {
            break;
        }
    }
    assert!(
        !capture.complete_reconfigure().unwrap(),
        "resize invalidated an outstanding frame"
    );
    assert!(matches!(initial.gpu_read(), Err(CaptureError::StaleFrame)));
    drop(initial);
    while !capture.complete_reconfigure().unwrap() {
        assert!(start.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(1));
    }
    let resized = frame(&mut capture, &window);
    assert_ne!((resized.info().width, resized.info().height), first_size);
    assert_eq!(resized.info().damage, Damage::Full);
    let pixel = center_pixel(&resized, capture.graphics());
    assert!((pixel[0] as i32 - 191).abs() <= 3);
    drop(resized);
    unsafe {
        let _ = ShowWindow(window.hwnd, SW_MINIMIZE);
    }
    assert!(matches!(
        capture.next(Duration::ZERO).unwrap(),
        Some(CaptureEvent::Suspended(CaptureSuspendReason::Minimized))
    ));
    unsafe {
        let _ = ShowWindow(window.hwnd, SW_RESTORE);
    }
    window.draw([0.25, 0.5, 0.75, 1.0]);
    drop(frame(&mut capture, &window));
    let rate = 30u64;
    capture.set_frame_rate(Some(rate as u32)).unwrap();
    let before = capture.stats().unwrap();
    let started = Instant::now();
    let mut delivered = 0;
    let mut fresh = Vec::new();
    while started.elapsed() < Duration::from_secs(2) {
        let value = if delivered % 2 == 0 { 0.25 } else { 0.75 };
        window.draw([value, 0.5, 0.75, 1.0]);
        if let Some(CaptureEvent::Frame(frame)) = capture.next(Duration::from_millis(10)).unwrap() {
            fresh.push(frame.info().acquired_at.elapsed().as_micros() as u64);
            delivered += 1;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let after = capture.stats().unwrap();
    assert!(delivered >= 25, "capture rate unexpectedly collapsed");
    if capture.capabilities().frame_rate_control {
        assert!(
            after.received - before.received <= rate * 2 + 4,
            "native capture interval was not respected"
        );
    }
    fresh.sort_unstable();
    let report = serde_json::json!({"scope":"real owned D3D11 test window, WGC native API and GPU pixel readback of fixture only", "capabilities":capture.capabilities(),
        "first_size":first_size,"resized_size":capture.size(),"fixture_bgra_verified":true,"resize_lease_verified":true,"minimize_restore_verified":true,
        "target_fps":rate,"seconds":started.elapsed().as_secs_f64(),"delivered_frames":delivered,"native_frames":after.received-before.received,
        "mailbox_age_p95_us":fresh[(fresh.len()-1)*95/100],"stats":after});
    unsafe {
        DestroyWindow(window.hwnd).unwrap();
    }
    assert!(matches!(
        capture.next(Duration::from_millis(20)),
        Err(CaptureError::Closed)
    ));
    capture.stop().unwrap();
    let root =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../verification/hardware");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("wgc-window.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("{report}");
}
