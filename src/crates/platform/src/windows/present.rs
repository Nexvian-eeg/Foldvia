//! A native video viewport. Decode, conversion, swapchain and sample leases have
//! one thread owner; no decoded pixels cross the CPU or the Slint model.
use super::{
    decode::{D3dDecoder, RetainedSample},
    graphics::{GpuCompletion, GraphicsDevice, displays},
    processor::{Conversion, VideoProcessor},
    video::{EncodedVideo, VideoConfig, VideoError},
};
use std::{
    cell::RefCell,
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::*,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::WaitForSingleObject},
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{Interface, PCWSTR, w},
};
unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if unsafe { super::viewer_input::message(hwnd, message, wparam, lparam) } {
        return LRESULT(0);
    }
    if message == WM_DESTROY {
        unsafe {
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
struct DpiContext(DPI_AWARENESS_CONTEXT);
impl DpiContext {
    fn physical_pixels() -> Result<Self, VideoError> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(Self(previous))
    }
}
impl Drop for DpiContext {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}
struct NativeWindow {
    handle: HWND,
    input: Box<RefCell<super::viewer_input::ViewerInput>>,
    _dpi: DpiContext,
}
impl NativeWindow {
    fn open(title: &str, source: (u32, u32)) -> Result<Self, VideoError> {
        let dpi = DpiContext::physical_pixels()?;
        let instance = unsafe { GetModuleHandleW(None)? };
        static CLASS: OnceLock<Result<u16, i32>> = OnceLock::new();
        let registered = CLASS.get_or_init(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: HINSTANCE(instance.0),
                lpszClassName: w!("FoldviaGpuViewer"),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassW(&class) };
            if atom == 0 {
                Err(windows::core::Error::from_thread().code().0)
            } else {
                Ok(atom)
            }
        });
        registered
            .as_ref()
            .map_err(|code| windows::core::Error::from_hresult(windows::core::HRESULT(*code)))?;
        let title = title.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let handle = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("FoldviaGpuViewer"),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1280,
                800,
                None,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )?
        };
        let input = Box::new(RefCell::new(super::viewer_input::ViewerInput::new(source)));
        unsafe {
            SetWindowLongPtrW(
                handle,
                GWLP_USERDATA,
                std::ptr::from_ref(input.as_ref()) as isize,
            );
            // Physical keys go to the remote IME; the local window must not
            // consume them into a second composition/character stream.
            windows::Win32::UI::Input::Ime::ImmAssociateContext(
                handle,
                windows::Win32::UI::Input::Ime::HIMC::default(),
            );
        }
        Ok(Self {
            handle,
            input,
            _dpi: dpi,
        })
    }
    fn size(&self) -> Result<(u32, u32), VideoError> {
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(self.handle, &mut rect)?;
        }
        Ok((
            (rect.right - rect.left).max(0) as u32,
            (rect.bottom - rect.top).max(0) as u32,
        ))
    }
}
impl Drop for NativeWindow {
    fn drop(&mut self) {
        if unsafe { IsWindow(Some(self.handle)) }.as_bool() {
            let _ = unsafe { DestroyWindow(self.handle) };
        }
    }
}
struct LatencyHandle(HANDLE);
impl Drop for LatencyHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewState {
    Visible,
    Minimized,
    Closed,
}
pub struct VideoPresenter {
    cursor: Option<super::cursor::Overlay>,
    decoder: D3dDecoder,
    chain: IDXGISwapChain2,
    latency: LatencyHandle,
    graphics: GraphicsDevice,
    processor: VideoProcessor,
    completion: GpuCompletion,
    pending: Option<RetainedSample>,
    pending_present: Option<i64>,
    target: Option<ID3D11Texture2D>,
    size: (u32, u32),
    config: VideoConfig,
    permit: bool,
    frame: u32,
    decoded: u64,
    // Release native GPU resources before destroying the HWND/DPI context.
    window: NativeWindow,
}
impl VideoPresenter {
    pub fn open(title: &str, config: VideoConfig, header: &[u8]) -> Result<Self, VideoError> {
        let window = NativeWindow::open(title, (config.width, config.height))?;
        let monitor = unsafe { MonitorFromWindow(window.handle, MONITOR_DEFAULTTONEAREST) };
        let adapter = displays()?
            .into_iter()
            .find(|d| d.monitor == monitor)
            .ok_or(VideoError::Configuration)?;
        let graphics = GraphicsDevice::open(adapter.id.adapter_luid)?;
        let size = window.size()?;
        let device: IDXGIDevice = graphics.device.cast()?;
        let factory: IDXGIFactory2 = unsafe { device.GetAdapter()?.GetParent()? };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
            ..Default::default()
        };
        let chain: IDXGISwapChain2 = unsafe {
            factory.CreateSwapChainForHwnd(&graphics.device, window.handle, &desc, None, None)?
        }
        .cast()?;
        unsafe {
            chain.SetMaximumFrameLatency(1)?;
            factory.MakeWindowAssociation(window.handle, DXGI_MWA_NO_ALT_ENTER)?;
        }
        let latency = unsafe { chain.GetFrameLatencyWaitableObject() };
        if latency.is_invalid() {
            return Err(VideoError::Contract);
        }
        // The handle must also close if decoder/processor creation fails.
        let latency = LatencyHandle(latency);
        let decoder = D3dDecoder::open(&graphics, config, header)?;
        let processor = VideoProcessor::new(
            &graphics,
            (config.width, config.height),
            size,
            config.fps,
            Conversion::Display,
        )?;
        let completion = GpuCompletion::new(&graphics)?;
        unsafe {
            let _ = ShowWindow(window.handle, SW_SHOW);
        }
        Ok(Self {
            cursor: super::cursor::Overlay::open(window.handle).ok(),
            decoder,
            window,
            chain,
            latency,
            graphics,
            processor,
            completion,
            pending: None,
            pending_present: None,
            target: None,
            size,
            config,
            permit: false,
            frame: 0,
            decoded: 0,
        })
    }
    pub fn events(&mut self) -> Result<ViewState, VideoError> {
        let mut message = MSG::default();
        for _ in 0..256 {
            if !unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                break;
            }
            if message.message == WM_QUIT {
                return Ok(ViewState::Closed);
            }
            unsafe {
                // Scan-code events already preserve the remote keyboard/IME.
                // Translate only Unicode packets, avoiding duplicate text for
                // ordinary physical key-down messages.
                if !matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN)
                    || message.wParam.0
                        == windows::Win32::UI::Input::KeyboardAndMouse::VK_PACKET.0 as usize
                {
                    let _ = TranslateMessage(&message);
                }
                DispatchMessageW(&message);
            }
        }
        if !unsafe { IsWindow(Some(self.window.handle)) }.as_bool() {
            return Ok(ViewState::Closed);
        }
        let size = self.window.size()?;
        if unsafe { IsIconic(self.window.handle) }.as_bool() || size.0 == 0 || size.1 == 0 {
            return Ok(ViewState::Minimized);
        }
        if size != self.size && self.gpu_idle()? && self.pending_present.is_none() {
            self.target = None;
            unsafe {
                self.chain.ResizeBuffers(
                    2,
                    size.0,
                    size.1,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                )?;
            }
            self.processor = VideoProcessor::new(
                &self.graphics,
                (self.config.width, self.config.height),
                size,
                self.config.fps,
                Conversion::Display,
            )?;
            self.size = size;
        }
        if let Some(cursor) = &mut self.cursor
            && let Err(error) =
                cursor.refresh(self.window.handle, (self.config.width, self.config.height))
        {
            eprintln!("Foldvia cursor overlay disabled: {error}");
            self.cursor = None;
            self.window.input.borrow_mut().cursor = foldvia_protocol::video::CursorShape::Embedded;
        }
        Ok(ViewState::Visible)
    }
    /// False requests exact WGC composition for an image the local overlay
    /// cannot represent. Cursor redraw never enters the decoded-frame counter.
    pub fn cursor(
        &mut self,
        state: foldvia_protocol::video::CursorState,
    ) -> Result<bool, VideoError> {
        let supported = match &mut self.cursor {
            Some(cursor) => cursor.set(state)?,
            None => false,
        };
        self.window.input.borrow_mut().cursor = if supported {
            state.shape
        } else {
            foldvia_protocol::video::CursorShape::Embedded
        };
        let mut point = POINT::default();
        if unsafe { GetCursorPos(&mut point) }.is_ok()
            && unsafe { WindowFromPoint(point) } == self.window.handle
        {
            unsafe {
                PostMessageW(
                    Some(self.window.handle),
                    WM_SETCURSOR,
                    WPARAM(self.window.handle.0 as usize),
                    LPARAM(HTCLIENT as isize),
                )?;
            }
        }
        Ok(supported)
    }
    pub fn cursor_available(&self) -> bool {
        self.cursor.is_some()
    }
    pub fn accept_files(&self, allowed: bool) {
        unsafe {
            windows::Win32::UI::Shell::DragAcceptFiles(self.window.handle, allowed);
        }
    }
    pub fn dropped_file(&self) -> Option<Result<std::path::PathBuf, String>> {
        self.window.input.borrow_mut().dropped.take()
    }
    pub fn input(&mut self) -> Result<Vec<foldvia_protocol::input::InputEvent>, VideoError> {
        let mut input = self.window.input.borrow_mut();
        if input.overflow {
            return Err(VideoError::Unsupported(
                "remote input queue exceeded; release session input".into(),
            ));
        }
        let mut text_bytes = 0;
        let count = input
            .queue
            .iter()
            .take(32)
            .take_while(|event| {
                if let foldvia_protocol::input::InputEvent::Text(text) = event {
                    text_bytes += text.len();
                }
                text_bytes <= 4096
            })
            .count();
        Ok(input.queue.drain(..count).collect())
    }
    fn gpu_idle(&mut self) -> Result<bool, VideoError> {
        if self.pending.is_some() {
            if !self.completion.ready()? {
                return Ok(false);
            }
            self.pending = None;
        }
        Ok(true)
    }
    pub fn submit(&mut self, packet: &EncodedVideo) -> Result<(), VideoError> {
        self.decoder.submit(packet)
    }
    pub fn reset(&mut self) -> Result<(), VideoError> {
        self.decoder.reset()
    }
    pub fn reconfigure(&mut self, config: VideoConfig, header: &[u8]) -> Result<(), VideoError> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.gpu_idle()? {
            if Instant::now() >= deadline {
                return Err(VideoError::Contract);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.pending_present = None;
        self.decoder = D3dDecoder::open(&self.graphics, config, header)?;
        self.processor = VideoProcessor::new(
            &self.graphics,
            (config.width, config.height),
            self.size,
            config.fps,
            Conversion::Display,
        )?;
        self.config = config;
        let mut input = self.window.input.borrow_mut();
        input.source = (config.width, config.height);
        input.queue.clear();
        input
            .queue
            .push_back(foldvia_protocol::input::InputEvent::ReleaseAll);
        Ok(())
    }
    /// Returns the codec timestamp of a submitted presentation. Queue depth is
    /// one; WAS_STILL_DRAWING retains this frame for a later nonblocking try.
    pub fn pump(&mut self) -> Result<Option<i64>, VideoError> {
        if !self.gpu_idle()? {
            return Ok(None);
        }
        if self.pending_present.is_none() {
            if !self.permit {
                match unsafe { WaitForSingleObject(self.latency.0, 0) } {
                    WAIT_OBJECT_0 => self.permit = true,
                    WAIT_TIMEOUT => return Ok(None),
                    _ => return Err(windows::core::Error::from_thread().into()),
                }
            }
            if let Some(frame) = self.decoder.receive()? {
                self.decoded += 1;
                let target = match &self.target {
                    Some(t) => t.clone(),
                    None => {
                        let target: ID3D11Texture2D = unsafe { self.chain.GetBuffer(0)? };
                        self.target = Some(target.clone());
                        target
                    }
                };
                self.processor.convert(
                    &frame.texture,
                    frame.subresource,
                    &target,
                    0,
                    self.frame,
                )?;
                self.pending = Some(frame.retain());
                self.completion.mark();
                self.pending_present = Some(frame.timestamp_100ns);
                self.frame = self.frame.wrapping_add(1);
                return Ok(None);
            }
        }
        if let Some(timestamp) = self.pending_present {
            let result = unsafe { self.chain.Present(0, DXGI_PRESENT_DO_NOT_WAIT) };
            if result == DXGI_ERROR_WAS_STILL_DRAWING {
                return Ok(None);
            }
            result.ok()?;
            self.pending_present = None;
            self.permit = false;
            return Ok(Some(timestamp));
        }
        Ok(None)
    }
    pub fn decoded_frames(&self) -> u64 {
        self.decoded
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    fn handles() -> u32 {
        let mut count = 0;
        unsafe {
            GetProcessHandleCount(GetCurrentProcess(), &mut count).unwrap();
        }
        count
    }
    #[test]
    #[ignore = "requires an interactive Windows desktop and native D3D11 swapchains"]
    fn actual_failed_viewport_initialization_releases_waitable_handles() {
        let config = VideoConfig {
            width: 256,
            height: 256,
            fps: 60,
            bitrate: 2_000_000,
            codec: super::super::video::Codec::H264,
        };
        let invalid_sps = [0, 0, 0, 1, 0x67, 0xff];
        for _ in 0..3 {
            assert!(matches!(
                VideoPresenter::open("Foldvia invalid video check", config, &invalid_sps),
                Err(VideoError::Bitstream)
            ));
        }
        let baseline = handles();
        for _ in 0..20 {
            assert!(matches!(
                VideoPresenter::open("Foldvia invalid video check", config, &invalid_sps),
                Err(VideoError::Bitstream)
            ));
        }
        let after = handles();
        assert!(
            after <= baseline + 2,
            "waitable handles grew from {baseline} to {after}"
        );
        println!("failed-viewer handles: {baseline} -> {after}; 20 rejected SPS configurations");
    }
}
