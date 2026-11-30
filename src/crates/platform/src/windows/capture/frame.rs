use super::super::graphics::{GpuCompletion, GraphicsDevice};
use super::{
    CaptureError, CaptureTarget, Damage,
    mailbox::{NativeFrame, QueuedFrame, Shared},
    target::monitor_adapter,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Instant,
};
use windows::{
    Win32::{Graphics::Direct3D11::*, System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess},
    core::Interface,
};

pub(super) struct Runtime;
impl Runtime {
    pub fn start() -> Result<Rc<Self>, CaptureError> {
        unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
            )?;
        }
        Ok(Rc::new(Self))
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::System::WinRT::RoUninitialize();
        }
    }
}
struct PendingRead {
    source: Arc<NativeFrame>,
    completion: GpuCompletion,
}
struct Reads {
    free: Vec<GpuCompletion>,
    pending: Vec<PendingRead>,
}
pub(super) struct Lifetime {
    pub graphics: GraphicsDevice,
    pub revision: Cell<u64>,
    pub held: Cell<usize>,
    pub state: Arc<Shared>,
    source: CaptureTarget,
    automatic_adapter: bool,
    monitor: Cell<isize>,
    reads: RefCell<Reads>,
    _runtime: Rc<Runtime>,
}
impl Lifetime {
    pub fn new(
        graphics: GraphicsDevice,
        state: Arc<Shared>,
        runtime: Rc<Runtime>,
        source: CaptureTarget,
        automatic_adapter: bool,
    ) -> Result<Rc<Self>, CaptureError> {
        let free = (0..super::BUFFER_COUNT)
            .map(|_| GpuCompletion::new(&graphics))
            .collect::<Result<Vec<_>, _>>()?;
        let monitor = source.monitor()?.0 as isize;
        Ok(Rc::new(Self {
            graphics,
            revision: Cell::new(1),
            held: Cell::new(0),
            state,
            source,
            automatic_adapter,
            monitor: Cell::new(monitor),
            reads: RefCell::new(Reads {
                free,
                pending: Vec::with_capacity(super::BUFFER_COUNT as usize),
            }),
            _runtime: runtime,
        }))
    }
    pub fn refresh_status(&self) -> Result<(), CaptureError> {
        let suspension = match self.source.suspension() {
            Ok(s) => s,
            Err(CaptureError::Closed) => {
                self.state.closed();
                return Err(CaptureError::Closed);
            }
            Err(e) => return Err(e),
        };
        let mut retired = None;
        {
            let mut state = self.state.lock()?;
            if state.suspended != suspension {
                state.damage = Damage::Full;
            }
            state.suspended = suspension;
            if suspension.is_some() {
                retired = state.pending.take();
            }
        }
        drop(retired);
        if self.automatic_adapter {
            let monitor = self.source.monitor()?;
            if monitor.0 as isize != self.monitor.get() {
                let adapter = monitor_adapter(monitor)?;
                if adapter != self.graphics.adapter_luid() {
                    self.state.pause(false)?;
                    self.state.lock()?.adapter_change = Some(adapter);
                } else {
                    self.monitor.set(monitor.0 as isize);
                }
            }
        }
        Ok(())
    }
    pub fn reap(&self) -> Result<(), CaptureError> {
        let mut release = Vec::new();
        {
            let mut reads = self.reads.borrow_mut();
            let mut index = 0;
            while index < reads.pending.len() {
                if reads.pending[index].completion.ready()? {
                    let done = reads.pending.swap_remove(index);
                    reads.free.push(done.completion);
                    release.push(done.source);
                } else {
                    index += 1;
                }
            }
        }
        drop(release);
        Ok(())
    }
    pub fn idle(&self) -> bool {
        self.held.get() == 0 && self.reads.borrow().pending.is_empty()
    }
    pub fn has_gpu_reads(&self) -> bool {
        !self.reads.borrow().pending.is_empty()
    }
    pub fn release_after_stop(&self) {
        let pending = std::mem::take(&mut self.reads.borrow_mut().pending);
        drop(pending);
    }
}

/// A pool frame is returned only after both the caller and every submitted GPU
/// read have released it. The local runtime owner keeps this lease thread-bound.
pub struct CaptureFrame {
    pub(crate) texture: ID3D11Texture2D,
    native: Arc<NativeFrame>,
    owner: Rc<Lifetime>,
    revision: u64,
    info: FrameInfo,
}
#[derive(Clone, Copy, Debug)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub timestamp_100ns: i64,
    pub acquired_at: Instant,
    pub damage: Damage,
}
impl CaptureFrame {
    pub fn info(&self) -> FrameInfo {
        self.info
    }
    pub(super) fn open(
        queued: QueuedFrame,
        damage: Damage,
        owner: Rc<Lifetime>,
    ) -> Result<Option<Self>, CaptureError> {
        let access: IDirect3DDxgiInterfaceAccess = queued.native.frame.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        if desc.Format != windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.Usage != D3D11_USAGE_DEFAULT
            || desc.CPUAccessFlags != 0
            || desc.MipLevels != 1
            || desc.ArraySize != 1
            || desc.SampleDesc.Count != 1
            || unsafe { texture.GetDevice()? } != owner.graphics.device
            || queued.timestamp < 0
        {
            return Err(CaptureError::Format);
        }
        // ContentSize can advance before the compositor starts using resized
        // pool textures. Such a frame is clipped, even immediately after
        // Recreate. Never encode it as if it contained the complete new image.
        if desc.Width < queued.size.Width as u32 || desc.Height < queued.size.Height as u32 {
            return Ok(None);
        }
        owner.held.set(owner.held.get() + 1);
        let revision = owner.revision.get();
        Ok(Some(Self {
            texture,
            native: queued.native,
            owner,
            revision,
            info: FrameInfo {
                width: queued.size.Width as u32,
                height: queued.size.Height as u32,
                timestamp_100ns: queued.timestamp,
                acquired_at: queued.acquired,
                damage,
            },
        }))
    }
    pub(crate) fn gpu_read(&self) -> Result<GpuRead<'_>, CaptureError> {
        self.owner.refresh_status()?;
        if self.revision != self.owner.revision.get() {
            return Err(CaptureError::StaleFrame);
        }
        {
            let state = self.owner.state.lock()?;
            if state.closed || state.stopping {
                return Err(CaptureError::Closed);
            }
            if let Some(reason) = state.suspended {
                return Err(CaptureError::Suspended(reason));
            }
            if let Some(adapter) = state.adapter_change {
                return Err(CaptureError::AdapterChanged(adapter));
            }
            if let Some((operation, code)) = state.failure {
                return Err(CaptureError::Operation {
                    operation,
                    source: windows::core::Error::from_hresult(code),
                });
            }
        }
        self.owner.reap()?;
        let completion = self
            .owner
            .reads
            .borrow_mut()
            .free
            .pop()
            .ok_or(CaptureError::Backpressure)?;
        Ok(GpuRead {
            source: self,
            completion: Some(completion),
        })
    }
    /// Copy to a caller-owned texture on this device. No pixels reach the CPU.
    pub fn copy_to(&self, target: &ID3D11Texture2D) -> Result<(), CaptureError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            target.GetDesc(&mut desc);
        }
        if desc.Width != self.info.width
            || desc.Height != self.info.height
            || desc.MipLevels != 1
            || desc.ArraySize != 1
            || desc.SampleDesc.Count != 1
            || desc.CPUAccessFlags != 0
            || desc.Usage != D3D11_USAGE_DEFAULT
            || desc.Format != windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM
            || unsafe { target.GetDevice()? } != self.owner.graphics.device
        {
            return Err(CaptureError::Format);
        }
        let _read = self.gpu_read()?;
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: self.info.width,
            bottom: self.info.height,
            back: 1,
        };
        unsafe {
            self.owner.graphics.context.CopySubresourceRegion(
                target,
                0,
                0,
                0,
                0,
                &self.texture,
                0,
                Some(&region),
            );
        }
        Ok(())
    }
}
impl Drop for CaptureFrame {
    fn drop(&mut self) {
        self.owner.held.set(self.owner.held.get() - 1);
    }
}
pub(crate) struct GpuRead<'a> {
    source: &'a CaptureFrame,
    completion: Option<GpuCompletion>,
}
impl GpuRead<'_> {
    pub fn cancel(mut self) {
        if let Some(completion) = self.completion.take() {
            self.source.owner.reads.borrow_mut().free.push(completion);
        }
    }
}
impl Drop for GpuRead<'_> {
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            completion.mark();
            self.source
                .owner
                .reads
                .borrow_mut()
                .pending
                .push(PendingRead {
                    source: self.source.native.clone(),
                    completion,
                });
        }
    }
}
