//! Own WinRT activation interfaces within the initialized apartment lifetime.
//! The generated static-method caches outlive RoUninitialize; reopening capture
//! after the last MTA exits otherwise dereferences a stale factory on this OS.
use windows::{
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    core::{Interface, factory},
};

pub(super) fn supported() -> windows::core::Result<bool> {
    let factory: IGraphicsCaptureSessionStatics = factory::<GraphicsCaptureSession, _>()?;
    let mut supported = false;
    unsafe {
        (factory.vtable().IsSupported)(factory.as_raw(), &mut supported).ok()?;
    }
    Ok(supported)
}
pub(super) fn create_pool(
    device: &IDirect3DDevice,
    size: SizeInt32,
) -> windows::core::Result<Direct3D11CaptureFramePool> {
    let factory: IDirect3D11CaptureFramePoolStatics2 = factory::<Direct3D11CaptureFramePool, _>()?;
    let mut pool = std::ptr::null_mut();
    unsafe {
        (factory.vtable().CreateFreeThreaded)(
            factory.as_raw(),
            device.as_raw(),
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            super::BUFFER_COUNT,
            size,
            &mut pool,
        )
        .ok()?;
        if pool.is_null() {
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_POINTER,
            ));
        }
        Ok(Direct3D11CaptureFramePool::from_raw(pool))
    }
}
