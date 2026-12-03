//! Small native cursor overlay, independent of video decoding. Only stock static
//! cursors cross the wire as semantics. Custom/animated/inverting images retain
//! WGC composition, so an unsupported cursor never silently disappears.
use super::{capture::CaptureTarget, video::VideoError};
use foldvia_protocol::{
    input::Viewport,
    video::{CursorShape, CursorState},
};
use windows::{
    Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*},
    core::PCWSTR,
};

pub(super) fn handle(shape: CursorShape) -> Option<HCURSOR> {
    use CursorShape::*;
    let id = match shape {
        Arrow => IDC_ARROW,
        Text => IDC_IBEAM,
        Crosshair => IDC_CROSS,
        Hand => IDC_HAND,
        Help => IDC_HELP,
        NotAllowed => IDC_NO,
        Move => IDC_SIZEALL,
        ResizeHorizontal => IDC_SIZEWE,
        ResizeVertical => IDC_SIZENS,
        ResizeNortheast => IDC_SIZENESW,
        ResizeNorthwest => IDC_SIZENWSE,
        UpArrow => IDC_UPARROW,
        Embedded | Hidden | Wait | Progress => return None,
    };
    unsafe { LoadCursorW(None, id) }.ok()
}
/// Probe local stock images once at decoder negotiation. Unrepresentable
/// AND/XOR cursors remain composed at the host; other shapes stay independent.
pub fn capabilities() -> Vec<CursorShape> {
    [
        CursorShape::Arrow,
        CursorShape::Text,
        CursorShape::Crosshair,
        CursorShape::Hand,
        CursorShape::Help,
        CursorShape::NotAllowed,
        CursorShape::Move,
        CursorShape::ResizeHorizontal,
        CursorShape::ResizeVertical,
        CursorShape::ResizeNortheast,
        CursorShape::ResizeNorthwest,
        CursorShape::UpArrow,
    ]
    .into_iter()
    .filter(|shape| image(*shape).is_ok_and(|i| i.is_some()))
    .chain(Some(CursorShape::Hidden))
    .collect()
}
pub struct Sampler {
    target: CaptureTarget,
    bounds: Option<RECT>,
    updated: std::time::Instant,
}
impl Sampler {
    pub fn new(target: CaptureTarget) -> Self {
        Self {
            target,
            bounds: None,
            updated: std::time::Instant::now(),
        }
    }
    pub fn sample(&mut self) -> Option<CursorState> {
        if self.bounds.is_none()
            || matches!(self.target, CaptureTarget::Window(_))
            || self.updated.elapsed() >= std::time::Duration::from_secs(1)
        {
            self.bounds = super::input::bounds(self.target).ok();
            self.updated = std::time::Instant::now();
        }
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetCursorInfo(&mut info) }.ok()?;
        let bounds = self.bounds?;
        let position = Viewport {
            left: bounds.left,
            top: bounds.top,
            width: (bounds.right - bounds.left).try_into().ok()?,
            height: (bounds.bottom - bounds.top).try_into().ok()?,
        }
        .point(info.ptScreenPos.x, info.ptScreenPos.y, false);
        if info.flags != CURSOR_SHOWING || position.is_none() {
            return Some(CursorState {
                shape: CursorShape::Hidden,
                position: None,
            });
        }
        // Same-process loopback must not learn its own projected cursor as a new
        // host shape. Retain the last sample while above our native viewport.
        let hit = unsafe { GetAncestor(WindowFromPoint(info.ptScreenPos), GA_ROOTOWNER) };
        if let CaptureTarget::Window(id) = self.target
            && id.hwnd().ok() != Some(hit)
        {
            return Some(CursorState {
                shape: CursorShape::Hidden,
                position: None,
            });
        }
        let mut name = [0u16; 64];
        let len = unsafe { GetClassNameW(hit, &mut name) } as usize;
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hit, Some(&mut pid));
        }
        if pid == std::process::id() && String::from_utf16_lossy(&name[..len]) == "FoldviaGpuViewer"
        {
            return None;
        }
        let shape = [
            CursorShape::Arrow,
            CursorShape::Text,
            CursorShape::Crosshair,
            CursorShape::Hand,
            CursorShape::Help,
            CursorShape::NotAllowed,
            CursorShape::Move,
            CursorShape::ResizeHorizontal,
            CursorShape::ResizeVertical,
            CursorShape::ResizeNortheast,
            CursorShape::ResizeNorthwest,
            CursorShape::UpArrow,
        ]
        .into_iter()
        .find(|s| handle(*s) == Some(info.hCursor))
        .unwrap_or(CursorShape::Embedded);
        Some(CursorState { shape, position })
    }
}

struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}
struct Dc(HDC);
impl Drop for Dc {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}
struct Image {
    bitmap: Bitmap,
    size: SIZE,
    hotspot: POINT,
}
fn image(shape: CursorShape) -> Result<Option<Image>, VideoError> {
    let Some(cursor) = handle(shape) else {
        return Ok(None);
    };
    let mut icon = ICONINFO::default();
    unsafe {
        GetIconInfo(HICON(cursor.0), &mut icon)?;
    }
    let mask = Bitmap(icon.hbmMask);
    let _color = Bitmap(icon.hbmColor);
    let mut metadata = BITMAP::default();
    if unsafe {
        GetObjectW(
            mask.0.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(std::ptr::from_mut(&mut metadata).cast()),
        )
    } == 0
    {
        return Err(VideoError::Contract);
    }
    let (width, height) = (
        metadata.bmWidth,
        if icon.hbmColor.is_invalid() {
            metadata.bmHeight / 2
        } else {
            metadata.bmHeight
        },
    );
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n <= foldvia_protocol::MAX_FRAME_BYTES)
        .ok_or(VideoError::Contract)?;
    if width <= 0 || height <= 0 {
        return Err(VideoError::Contract);
    }
    let dc = Dc(unsafe { CreateCompatibleDC(None) });
    if dc.0.is_invalid() {
        return Err(windows::core::Error::from_thread().into());
    }
    let mut description = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let bitmap = Bitmap(unsafe {
        CreateDIBSection(Some(dc.0), &description, DIB_RGB_COLORS, &mut bits, None, 0)?
    });
    let previous = unsafe { SelectObject(dc.0, bitmap.0.into()) };
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), bytes) };
    pixels.fill(0);
    let draw = unsafe {
        DrawIconEx(
            dc.0,
            0,
            0,
            HICON(cursor.0),
            width,
            height,
            0,
            None,
            DI_NORMAL,
        )
    };
    unsafe {
        SelectObject(dc.0, previous);
    }
    draw?;
    // Modern color cursors carry premultiplied alpha. Legacy AND/XOR cursors
    // can be represented by alpha only when no pixel inverts the background.
    if !pixels.as_chunks::<4>().0.iter().any(|p| p[3] != 0) {
        let mask_bytes = (width as usize)
            .checked_mul(metadata.bmHeight as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|n| *n <= foldvia_protocol::MAX_FRAME_BYTES)
            .ok_or(VideoError::Contract)?;
        description.bmiHeader.biHeight = -metadata.bmHeight;
        let mut masks = vec![0u8; mask_bytes];
        if unsafe {
            GetDIBits(
                dc.0,
                mask.0,
                0,
                metadata.bmHeight as u32,
                Some(masks.as_mut_ptr().cast()),
                &mut description,
                DIB_RGB_COLORS,
            )
        } != metadata.bmHeight
        {
            return Err(VideoError::Contract);
        }
        for (pixel, mask) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(masks.as_chunks::<4>().0.iter())
        {
            if mask[0] != 0 {
                if pixel[..3].iter().any(|v| *v != 0) {
                    return Ok(None);
                }
                pixel.fill(0);
            } else {
                pixel[3] = 255;
            }
        }
    }
    Ok(Some(Image {
        bitmap,
        size: SIZE {
            cx: width,
            cy: height,
        },
        hotspot: POINT {
            x: icon.xHotspot as i32,
            y: icon.yHotspot as i32,
        },
    }))
}

pub(super) struct Overlay {
    window: HWND,
    shape: CursorShape,
    image: Option<Image>,
    state: CursorState,
    drawn: Option<(i32, i32, CursorShape)>,
}
impl Overlay {
    pub fn open(parent: HWND) -> Result<Self, VideoError> {
        let window = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                None,
                None,
            )?
        };
        Ok(Self {
            window,
            shape: CursorShape::Embedded,
            image: None,
            state: CursorState::default(),
            drawn: None,
        })
    }
    pub fn set(&mut self, state: CursorState) -> Result<bool, VideoError> {
        if state.shape != self.shape {
            self.image = image(state.shape)?;
            self.shape = state.shape;
        }
        let supported = matches!(state.shape, CursorShape::Hidden | CursorShape::Embedded)
            || self.image.is_some();
        self.state = state;
        Ok(supported)
    }
    pub fn refresh(&mut self, parent: HWND, source: (u32, u32)) -> Result<(), VideoError> {
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(parent, &mut rect)?;
        }
        let view = Viewport::fit(
            source,
            (rect.right.max(0) as u32, rect.bottom.max(0) as u32),
        );
        let mut local = POINT::default();
        let hover = unsafe { GetCursorPos(&mut local) }.is_ok()
            && matches!(unsafe { WindowFromPoint(local) }, hit if hit == parent || hit == self.window)
            && unsafe { ScreenToClient(parent, &mut local) }.as_bool()
            && view
                .and_then(|v| v.point(local.x, local.y, false))
                .is_some();
        let show = (!hover)
            .then_some(())
            .and(view)
            .zip(self.state.position)
            .zip(self.image.as_ref());
        if let Some(((view, point), image)) = show {
            let x = view.left + (point.x as i64 * (view.width - 1) as i64 / 65535) as i32
                - image.hotspot.x;
            let y = view.top + (point.y as i64 * (view.height - 1) as i64 / 65535) as i32
                - image.hotspot.y;
            let mut screen = POINT { x, y };
            if !unsafe { ClientToScreen(parent, &mut screen) }.as_bool() {
                return Err(windows::core::Error::from_thread().into());
            }
            let (x, y) = (screen.x, screen.y);
            let next = (x, y, self.shape);
            if self.drawn == Some(next) {
                return Ok(());
            }
            if self.drawn.is_none_or(|(_, _, shape)| shape != self.shape) {
                let dc = Dc(unsafe { CreateCompatibleDC(None) });
                if dc.0.is_invalid() {
                    return Err(windows::core::Error::from_thread().into());
                }
                let previous = unsafe { SelectObject(dc.0, image.bitmap.0.into()) };
                let result = unsafe {
                    UpdateLayeredWindow(
                        self.window,
                        None,
                        None,
                        Some(&image.size),
                        Some(dc.0),
                        Some(&POINT::default()),
                        COLORREF(0),
                        Some(&BLENDFUNCTION {
                            BlendOp: AC_SRC_OVER as u8,
                            BlendFlags: 0,
                            SourceConstantAlpha: 255,
                            AlphaFormat: AC_SRC_ALPHA as u8,
                        }),
                        ULW_ALPHA,
                    )
                };
                unsafe {
                    SelectObject(dc.0, previous);
                }
                result?;
            }
            unsafe {
                SetWindowPos(
                    self.window,
                    None,
                    x,
                    y,
                    image.size.cx,
                    image.size.cy,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOZORDER,
                )?;
            }
            self.drawn = Some(next);
        } else if self.drawn.take().is_some() {
            unsafe {
                let _ = ShowWindow(self.window, SW_HIDE);
            }
        }
        Ok(())
    }
}
impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_images_release_gdi_objects_and_custom_shapes_fall_back() {
        use windows::Win32::System::Threading::{
            GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources,
        };
        assert!(image(CursorShape::Embedded).unwrap().is_none());
        assert!(image(CursorShape::Wait).unwrap().is_none());
        let first = image(CursorShape::Arrow)
            .unwrap()
            .expect("stock arrow must have a representable alpha image");
        assert!(first.size.cx > 0 && first.size.cy > 0);
        drop(first);
        let before = unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        for _ in 0..100 {
            for shape in [
                CursorShape::Arrow,
                CursorShape::Hand,
                CursorShape::Text,
                CursorShape::Move,
            ] {
                drop(image(shape).unwrap());
            }
        }
        let after = unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) };
        assert!(
            after <= before + 1,
            "cursor GDI objects grew {before}->{after}"
        );
    }
    #[test]
    #[ignore = "requires interactive Windows desktop; opens only an owned synthetic viewport, never moves the user pointer"]
    fn native_overlay_moves_without_video_and_releases_windows() {
        let parent = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                windows::core::w!("Foldvia cursor fixture"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                20,
                20,
                400,
                300,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _parent = Window(parent);
        let mut overlay = Overlay::open(parent).unwrap();
        // Pick the opposite corner from the real local pointer; no SendInput.
        let mut local = POINT::default();
        unsafe {
            GetCursorPos(&mut local).unwrap();
            let _ = ScreenToClient(parent, &mut local);
        }
        for point in [
            foldvia_protocol::input::Point { x: 10000, y: 12000 },
            foldvia_protocol::input::Point { x: 50000, y: 48000 },
        ] {
            assert!(
                overlay
                    .set(CursorState {
                        shape: CursorShape::Arrow,
                        position: Some(point)
                    })
                    .unwrap()
            );
            // Hover suppression is a presentation policy, so exercise the raw
            // image upload away from the local pointer using an offscreen host.
            unsafe {
                SetWindowPos(
                    parent,
                    None,
                    -4000,
                    -4000,
                    400,
                    300,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
                .unwrap();
            }
            overlay.refresh(parent, (400, 300)).unwrap();
            assert!(unsafe { IsWindowVisible(overlay.window) }.as_bool());
            let mut rect = RECT::default();
            unsafe {
                GetWindowRect(overlay.window, &mut rect).unwrap();
            }
            assert!(rect.left < -3000 && rect.top < -3000);
        }
        let raw = overlay.window;
        overlay.set(CursorState::default()).unwrap();
        overlay.refresh(parent, (400, 300)).unwrap();
        assert!(!unsafe { IsWindowVisible(raw) }.as_bool());
        drop(overlay);
        assert!(!unsafe { IsWindow(Some(raw)) }.as_bool());
    }
}
