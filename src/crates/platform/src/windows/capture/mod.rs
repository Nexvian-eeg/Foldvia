//! Native Windows.Graphics.Capture. Three GPU pool buffers feed one latest-frame
//! mailbox. Resize is acknowledged after old leases and GPU reads are released.
mod frame;
mod mailbox;
mod native;
mod target;
#[cfg(test)]
mod tests;
use super::graphics::GraphicsDevice;
pub use super::graphics::{CaptureError, CaptureSuspendReason};
pub use frame::{CaptureFrame, FrameInfo};
use frame::{Lifetime, Runtime};
use mailbox::Shared;
use std::{
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
pub use target::{CaptureTarget, CaptureWindow, WindowId, windows};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        RectInt32, SizeInt32,
    },
    Win32::{
        Graphics::Dxgi::IDXGIDevice,
        System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice,
    },
    core::{IInspectable, Interface},
};
const BUFFER_COUNT: i32 = 3;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct NativeCapabilities {
    pub dirty_regions: bool,
    pub cursor_control: bool,
    pub frame_rate_control: bool,
}
impl NativeCapabilities {
    fn probe(session: &GraphicsCaptureSession) -> Result<Self, CaptureError> {
        fn supports<I: Interface>(session: &GraphicsCaptureSession) -> Result<bool, CaptureError> {
            match session.cast::<I>() {
                Ok(_) => Ok(true),
                Err(e) if e.code() == windows::Win32::Foundation::E_NOINTERFACE => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
        Ok(Self {
            dirty_regions: supports::<IGraphicsCaptureSession4>(session)?,
            cursor_control: supports::<IGraphicsCaptureSession2>(session)?,
            frame_rate_control: supports::<IGraphicsCaptureSession5>(session)?,
        })
    }
}
#[derive(Clone, Copy, Debug)]
pub struct CaptureOptions {
    pub cursor: bool,
    pub frame_rate: Option<u32>,
    pub adapter: Option<i64>,
}
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            cursor: true,
            frame_rate: Some(60),
            adapter: None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Damage {
    Full,
    Unchanged,
    Changed(DirtyRect),
}
impl Damage {
    fn from_native(rect: RectInt32, size: SizeInt32) -> Self {
        let (Some(right), Some(bottom)) = (
            rect.X.checked_add(rect.Width),
            rect.Y.checked_add(rect.Height),
        ) else {
            return Self::Full;
        };
        let (left, top) = (rect.X.max(0), rect.Y.max(0));
        let (right, bottom) = (right.min(size.Width), bottom.min(size.Height));
        if right <= left || bottom <= top {
            return Self::Unchanged;
        }
        Self::Changed(DirtyRect {
            x: left,
            y: top,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
        })
    }
    fn merge(&mut self, next: Self) {
        *self = match (*self, next) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::Unchanged, d) | (d, Self::Unchanged) => d,
            (Self::Changed(a), Self::Changed(b)) => {
                let x = a.x.min(b.x);
                let y = a.y.min(b.y);
                let right = (a.x + a.width as i32).max(b.x + b.width as i32);
                let bottom = (a.y + a.height as i32).max(b.y + b.height as i32);
                Self::Changed(DirtyRect {
                    x,
                    y,
                    width: (right - x) as u32,
                    height: (bottom - y) as u32,
                })
            }
        }
    }
}
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct CaptureStats {
    pub received: u64,
    pub replaced: u64,
    pub delivered: u64,
    pub clipped: u64,
}
pub enum CaptureEvent {
    Frame(CaptureFrame),
    SizeChanged { width: u32, height: u32 },
    AdapterChanged { adapter_luid: i64 },
    Suspended(CaptureSuspendReason),
}
pub struct WgcCapture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: Option<GraphicsCaptureSession>,
    projected: IDirect3DDevice,
    frame_token: Option<i64>,
    closed_token: Option<i64>,
    state: Arc<Shared>,
    capabilities: NativeCapabilities,
    size: SizeInt32,
    pending_size: Option<SizeInt32>,
    period: Duration,
    next_delivery: Instant,
    life: Rc<Lifetime>,
}
fn valid_size(size: SizeInt32) -> Result<(), CaptureError> {
    if size.Width <= 0 || size.Height <= 0 || size.Width > 16384 || size.Height > 16384 {
        return Err(CaptureError::Format);
    }
    Ok(())
}
fn period(rate: Option<u32>) -> Result<Duration, CaptureError> {
    match rate {
        Some(0) => Err(CaptureError::Format),
        Some(fps) => Ok(Duration::from_nanos(
            10_000_000u64.div_ceil(fps as u64) * 100,
        )),
        None => Ok(Duration::ZERO),
    }
}
impl WgcCapture {
    pub fn open(target: CaptureTarget, options: CaptureOptions) -> Result<Self, CaptureError> {
        let requested_period = period(options.frame_rate)?;
        let runtime = Runtime::start()?;
        if !native::supported()? {
            return Err(CaptureError::Unsupported("WGC in this Windows session"));
        }
        let item = target.item()?;
        let size = item.Size()?;
        valid_size(size)?;
        let adapter = match options.adapter {
            Some(adapter) => adapter,
            None => target::monitor_adapter(target.monitor()?)?,
        };
        let graphics = GraphicsDevice::open(adapter)?;
        let dxgi: IDXGIDevice = graphics.device.cast()?;
        let projected: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let pool = native::create_pool(&projected, size)?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(s) => s,
            Err(e) => {
                let _ = pool.Close();
                return Err(e.into());
            }
        };
        let capabilities = match NativeCapabilities::probe(&session) {
            Ok(c) => c,
            Err(e) => {
                let _ = session.Close();
                let _ = pool.Close();
                return Err(e);
            }
        };
        let state = Arc::new(Shared::new(capabilities));
        let life = match Lifetime::new(
            graphics,
            state.clone(),
            runtime,
            target,
            options.adapter.is_none(),
        ) {
            Ok(l) => l,
            Err(e) => {
                let _ = session.Close();
                let _ = pool.Close();
                return Err(e);
            }
        };
        let mut capture = Self {
            item,
            pool,
            session: Some(session),
            projected,
            frame_token: None,
            closed_token: None,
            state,
            capabilities,
            size,
            pending_size: None,
            period: requested_period,
            next_delivery: Instant::now(),
            life,
        };
        capture.set_cursor(options.cursor)?;
        capture.set_frame_rate(options.frame_rate)?;
        if capabilities.dirty_regions {
            capture
                .session()?
                .SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly)?;
        }
        let weak = Arc::downgrade(&capture.state);
        capture.frame_token =
            Some(capture.pool.FrameArrived(&TypedEventHandler::<
                Direct3D11CaptureFramePool,
                IInspectable,
            >::new(move |pool, _| {
                if let Some(state) = weak.upgrade()
                    && let Some(pool) = pool.as_ref()
                {
                    state.pump(pool);
                }
                Ok(())
            }))?);
        let weak = Arc::downgrade(&capture.state);
        capture.closed_token = Some(capture.item.Closed(&TypedEventHandler::<
            GraphicsCaptureItem,
            IInspectable,
        >::new(move |_, _| {
            if let Some(state) = weak.upgrade() {
                state.closed();
            }
            Ok(())
        }))?);
        capture.session()?.StartCapture()?;
        Ok(capture)
    }
    fn session(&self) -> Result<&GraphicsCaptureSession, CaptureError> {
        self.session.as_ref().ok_or(CaptureError::Closed)
    }
    pub fn graphics(&self) -> &GraphicsDevice {
        &self.life.graphics
    }
    pub fn size(&self) -> (u32, u32) {
        (self.size.Width as u32, self.size.Height as u32)
    }
    pub fn capabilities(&self) -> NativeCapabilities {
        self.capabilities
    }
    pub fn stats(&self) -> Result<CaptureStats, CaptureError> {
        Ok(self.state.lock()?.stats)
    }
    pub fn set_cursor(&mut self, capture: bool) -> Result<(), CaptureError> {
        if self.capabilities.cursor_control {
            self.session()?.SetIsCursorCaptureEnabled(capture)?;
        } else if !capture {
            return Err(CaptureError::Unsupported(
                "cursor exclusion on this Windows version",
            ));
        }
        Ok(())
    }
    pub fn set_frame_rate(&mut self, rate: Option<u32>) -> Result<(), CaptureError> {
        let requested = period(rate)?;
        if self.capabilities.frame_rate_control {
            self.session()?.SetMinUpdateInterval(TimeSpan {
                Duration: (requested.as_nanos() / 100) as i64,
            })?;
            self.period = Duration::ZERO;
        } else {
            self.session()?;
            self.period = requested;
        }
        self.next_delivery = Instant::now();
        Ok(())
    }
    pub fn poll_gpu(&self) -> Result<(), CaptureError> {
        self.life.reap()
    }
    pub fn next(&mut self, wait: Duration) -> Result<Option<CaptureEvent>, CaptureError> {
        self.session()?;
        if wait > Duration::from_millis(250) {
            return Err(CaptureError::Deadline);
        }
        let deadline = Instant::now() + wait;
        loop {
            self.life.reap()?;
            self.life.refresh_status()?;
            self.state.pump(&self.pool);
            let mut state = self.state.lock()?;
            if state.closed || state.stopping {
                return Err(CaptureError::Closed);
            }
            if let Some((operation, code)) = state.failure {
                return Err(CaptureError::Operation {
                    operation,
                    source: windows::core::Error::from_hresult(code),
                });
            }
            if let Some(adapter_luid) = state.adapter_change {
                return Ok(Some(CaptureEvent::AdapterChanged { adapter_luid }));
            }
            if let Some(reason) = state.suspended {
                return Ok(Some(CaptureEvent::Suspended(reason)));
            }
            if let Some(size) = self.pending_size {
                return Ok(Some(CaptureEvent::SizeChanged {
                    width: size.Width as u32,
                    height: size.Height as u32,
                }));
            }
            let now = Instant::now();
            if now >= self.next_delivery
                && let Some(queued) = state.pending.take()
            {
                let damage = std::mem::replace(&mut state.damage, Damage::Unchanged);
                drop(state);
                valid_size(queued.size)?;
                if queued.size != self.size {
                    let size = queued.size;
                    drop(queued);
                    self.life.revision.set(
                        self.life
                            .revision
                            .get()
                            .checked_add(1)
                            .ok_or(CaptureError::State)?,
                    );
                    self.state.pause(false)?;
                    self.pending_size = Some(size);
                    return Ok(Some(CaptureEvent::SizeChanged {
                        width: size.Width as u32,
                        height: size.Height as u32,
                    }));
                }
                let Some(frame) = CaptureFrame::open(queued, damage, self.life.clone())? else {
                    let mut state = self.state.lock()?;
                    state.stats.clipped += 1;
                    state.damage = Damage::Full;
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    continue;
                };
                self.state.lock()?.stats.delivered += 1;
                // Preserve cadence across small scheduler delays. A long stall
                // starts a fresh period instead of producing catch-up bursts.
                let next = self.next_delivery + self.period;
                self.next_delivery = if next > now { next } else { now + self.period };
                return Ok(Some(CaptureEvent::Frame(frame)));
            }
            if now >= deadline {
                return Ok(None);
            }
            if state.needs_pump() {
                drop(state);
                continue;
            }
            let mut until = deadline;
            if self.next_delivery > now {
                until = until.min(self.next_delivery);
            }
            if self.life.has_gpu_reads() {
                until = until.min(now + Duration::from_millis(1));
            }
            let (guard, _) = self
                .state
                .changed
                .wait_timeout(state, until.saturating_duration_since(now))
                .map_err(|_| CaptureError::State)?;
            drop(guard);
        }
    }
    /// The pipeline owner first drops old frames/encoders. No old GPU lease is
    /// invalidated to force progress through a resolution change.
    pub fn complete_reconfigure(&mut self) -> Result<bool, CaptureError> {
        self.session()?;
        let Some(size) = self.pending_size else {
            return Ok(true);
        };
        self.life.reap()?;
        if !self.life.idle() {
            return Ok(false);
        }
        self.pool.Recreate(
            &self.projected,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            BUFFER_COUNT,
            size,
        )?;
        self.size = size;
        self.pending_size = None;
        self.state.resume()?;
        self.state.pump(&self.pool);
        Ok(true)
    }
    pub fn stop(&mut self) -> Result<(), CaptureError> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        let mut failure = self.state.pause(true).err();
        let mut record = |result: windows::core::Result<()>| {
            if let Err(e) = result
                && failure.is_none()
            {
                failure = Some(e.into());
            }
        };
        if let Some(token) = self.frame_token.take() {
            record(self.pool.RemoveFrameArrived(token));
        }
        if let Some(token) = self.closed_token.take() {
            record(self.item.RemoveClosed(token));
        }
        record(session.Close());
        record(self.pool.Close());
        self.life.release_after_stop();
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }
}
impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
