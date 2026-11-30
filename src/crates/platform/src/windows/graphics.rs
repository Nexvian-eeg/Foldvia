//! D3D11 device and DXGI adapter infrastructure; capture is owned by WGC.
use windows::{
    Win32::{
        Foundation::{HMODULE, LUID},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dxgi::*,
        },
    },
    core::{Error, Interface},
};
pub(crate) fn physical_geometry(name: &[u16]) -> Result<(i32, i32, u32, u32), CaptureError> {
    use windows::{Win32::Graphics::Gdi::*, core::PCWSTR};
    if !name.contains(&0) {
        return Err(CaptureError::Display);
    }
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    if !unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) }
        .as_bool()
    {
        return Err(Error::from_thread().into());
    }
    let fields = (DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT).0;
    if mode.dmFields.0 & fields != fields
        || mode.dmPelsWidth == 0
        || mode.dmPelsHeight == 0
        || mode.dmPelsWidth > 16384
        || mode.dmPelsHeight > 16384
    {
        return Err(CaptureError::Format);
    }
    let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
    Ok((position.x, position.y, mode.dmPelsWidth, mode.dmPelsHeight))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayId {
    pub adapter_luid: i64,
    pub output: u32,
}
#[derive(Clone, Debug)]
pub struct Display {
    pub id: DisplayId,
    pub name: String,
    pub adapter: String,
    pub vendor: u32,
    pub device: u32,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub rotation: i32,
    pub(crate) monitor: windows::Win32::Graphics::Gdi::HMONITOR,
}
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("{operation}: {source}")]
    Operation {
        operation: &'static str,
        source: Error,
    },
    #[error("display is disconnected or unavailable")]
    Display,
    #[error("unsupported capture surface format or dimensions")]
    Format,
    #[error("capture wait must not exceed 250 ms")]
    Deadline,
    #[error("Windows capture does not support {0}")]
    Unsupported(&'static str),
    #[error("capture target has closed")]
    Closed,
    #[error("capture frame belongs to an obsolete format")]
    StaleFrame,
    #[error("capture GPU work is still pending")]
    Backpressure,
    #[error("capture state is unavailable")]
    State,
    #[error("capture is suspended: {0:?}")]
    Suspended(CaptureSuspendReason),
    #[error("capture target moved to adapter {0}; the GPU pipeline must be rebuilt")]
    AdapterChanged(i64),
    #[error(transparent)]
    Native(#[from] Error),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSuspendReason {
    Minimized,
    DesktopUnavailable,
}
pub(super) fn luid(value: LUID) -> i64 {
    ((value.HighPart as i64) << 32) | value.LowPart as i64
}
pub(super) fn native_luid(value: i64) -> LUID {
    LUID {
        LowPart: value as u32,
        HighPart: (value >> 32) as i32,
    }
}
fn utf16(value: &[u16]) -> String {
    String::from_utf16_lossy(&value[..value.iter().position(|v| *v == 0).unwrap_or(value.len())])
}
fn hardware_adapters(
    factory: &IDXGIFactory1,
) -> Result<Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)>, CaptureError> {
    let mut result = Vec::new();
    let mut index = 0;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e.into()),
        };
        index += 1;
        let desc = unsafe { adapter.GetDesc1()? };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            result.push((adapter, desc));
        }
    }
    Ok(result)
}
#[derive(Clone, Debug)]
pub struct GraphicsAdapter {
    pub luid: i64,
    pub name: String,
    pub vendor: u32,
    pub device: u32,
    pub dedicated_bytes: usize,
    pub shared_bytes: usize,
}
pub fn adapters() -> Result<Vec<GraphicsAdapter>, CaptureError> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    Ok(hardware_adapters(&factory)?
        .into_iter()
        .map(|(_, d)| GraphicsAdapter {
            luid: luid(d.AdapterLuid),
            name: utf16(&d.Description),
            vendor: d.VendorId,
            device: d.DeviceId,
            dedicated_bytes: d.DedicatedVideoMemory,
            shared_bytes: d.SharedSystemMemory,
        })
        .collect())
}
pub fn displays() -> Result<Vec<Display>, CaptureError> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut displays = Vec::new();
    for (adapter, info) in hardware_adapters(&factory)? {
        let mut output = 0;
        loop {
            let device = match unsafe { adapter.EnumOutputs(output) } {
                Ok(o) => o,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            let id = DisplayId {
                adapter_luid: luid(info.AdapterLuid),
                output,
            };
            output += 1;
            let desc = unsafe { device.GetDesc()? };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let (left, top, width, height) = physical_geometry(&desc.DeviceName)?;
            displays.push(Display {
                id,
                name: utf16(&desc.DeviceName),
                adapter: utf16(&info.Description),
                vendor: info.VendorId,
                device: info.DeviceId,
                left,
                top,
                width,
                height,
                rotation: desc.Rotation.0,
                monitor: desc.Monitor,
            });
        }
    }
    Ok(displays)
}
/// Shared native device for capture, color conversion and Media Foundation.
/// No WARP/software-device retry is performed on a failed hardware request.
pub struct GraphicsDevice {
    pub(crate) device: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    adapter_luid: i64,
}
impl GraphicsDevice {
    pub fn adapter_luid(&self) -> i64 {
        self.adapter_luid
    }
    pub fn open(adapter_luid: i64) -> Result<Self, CaptureError> {
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1()? };
        let adapter: IDXGIAdapter =
            unsafe { factory.EnumAdapterByLuid(native_luid(adapter_luid))? };
        if unsafe { adapter.cast::<IDXGIAdapter1>()?.GetDesc1()? }.Flags
            & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32
            != 0
        {
            return Err(CaptureError::Unsupported("software graphics adapters"));
        }
        let (mut device, mut context) = (None, None);
        // All output pointers are initialized Options, live for the native call.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.ok_or(CaptureError::Display)?;
        let context = context.ok_or(CaptureError::Display)?;
        let multithread: ID3D11Multithread = context.cast()?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
        Ok(Self {
            device,
            context,
            adapter_luid,
        })
    }
}
/// Reusable completion marker. Preserve S_FALSE instead of treating all
/// successful HRESULTs as completed GPU work.
pub(super) struct GpuCompletion {
    context: ID3D11DeviceContext,
    query: ID3D11Query,
}
impl GpuCompletion {
    pub fn new(graphics: &GraphicsDevice) -> Result<Self, Error> {
        let mut query = None;
        unsafe {
            graphics.device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                },
                Some(&mut query),
            )?;
        }
        Ok(Self {
            context: graphics.context.clone(),
            query: query
                .ok_or_else(|| Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))?,
        })
    }
    pub fn mark(&self) {
        unsafe {
            self.context.End(&self.query);
        }
    }
    pub fn ready(&self) -> Result<bool, Error> {
        let status = unsafe {
            (self.context.vtable().GetData)(
                self.context.as_raw(),
                self.query.as_raw(),
                std::ptr::null_mut(),
                0,
                0,
            )
        };
        if status == windows::Win32::Foundation::S_FALSE {
            return Ok(false);
        }
        status.ok()?;
        Ok(true)
    }
}
