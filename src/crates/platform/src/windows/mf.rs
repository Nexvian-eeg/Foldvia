//! COM/MF initialization and native allocations have explicit, thread-bound owners.
use super::video::NativeCodec;
use super::{
    graphics::GraphicsDevice,
    video::{Codec, VideoError},
};
use std::{marker::PhantomData, rc::Rc, sync::Mutex};
use windows::{
    Win32::{
        Media::MediaFoundation::*,
        System::{
            Com::*,
            Variant::{VARIANT, VT_BOOL, VT_I4, VT_UI4},
        },
    },
    core::{GUID, Interface, PWSTR},
};
pub(super) struct Foundation {
    _thread: PhantomData<Rc<()>>,
}
// COM belongs to each calling thread, but MF and its asynchronous work queues
// belong to the process. Serialize the last shutdown with a subsequent startup
// and never shut MF down while another codec or tracked sample still owns it.
static FOUNDATION_USERS: Mutex<usize> = Mutex::new(0);
impl Foundation {
    pub fn start() -> Result<Rc<Self>, VideoError> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        let mut users = FOUNDATION_USERS.lock().unwrap_or_else(|e| e.into_inner());
        if *users == 0
            && let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
        {
            unsafe {
                CoUninitialize();
            }
            return Err(e.into());
        }
        *users += 1;
        Ok(Rc::new(Self {
            _thread: PhantomData,
        }))
    }
}
impl Drop for Foundation {
    fn drop(&mut self) {
        let mut users = FOUNDATION_USERS.lock().unwrap_or_else(|e| e.into_inner());
        *users -= 1;
        if *users == 0
            && let Err(error) = unsafe { MFShutdown() }
        {
            eprintln!("Foldvia media foundation shutdown failed: {error}");
        }
        drop(users);
        unsafe {
            CoUninitialize();
        }
    }
}
pub(super) struct Transform {
    pub mft: IMFTransform,
    pub events: Option<IMFMediaEventGenerator>,
    pub name: String,
    pub manager: IMFDXGIDeviceManager,
    activation: Activated,
    _foundation: Rc<Foundation>,
}
/// Own shutdown from the moment activation succeeds, including rejected and
/// partially configured candidates. Keep MF/COM alive until all native refs drop.
struct Activated(Option<IMFActivate>);
impl Activated {
    fn shutdown(&mut self) -> windows::core::Result<()> {
        match self.0.take() {
            Some(activation) => unsafe { activation.ShutdownObject() },
            None => Ok(()),
        }
    }
}
impl Drop for Activated {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("Foldvia codec shutdown failed: {error}");
        }
    }
}
impl Transform {
    pub fn is_open(&self) -> bool {
        self.activation.0.is_some()
    }
    pub fn foundation(&self) -> Rc<Foundation> {
        self._foundation.clone()
    }
    pub fn shutdown(&mut self) -> windows::core::Result<()> {
        // Encoder owners call this before releasing sample allocators or GPU
        // converters; Drop also covers discovery/configuration error paths.
        self.activation.shutdown()
    }
}
impl Drop for Transform {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("Foldvia codec shutdown failed ({}): {error}", self.name);
        }
    }
}
struct Activations {
    pointer: *mut Option<IMFActivate>,
    count: u32,
}
impl Drop for Activations {
    fn drop(&mut self) {
        if !self.pointer.is_null() {
            unsafe {
                for i in 0..self.count {
                    std::ptr::drop_in_place(self.pointer.add(i as usize));
                }
                CoTaskMemFree(Some(self.pointer.cast()));
            }
        }
    }
}
pub(super) fn attributes() -> Result<IMFAttributes, VideoError> {
    let mut a = None;
    unsafe {
        MFCreateAttributes(&mut a, 8)?;
    }
    a.ok_or(VideoError::Contract)
}
pub(super) fn enable_low_latency(api: &ICodecAPI) -> Result<(), VideoError> {
    // Hardware encoders commonly do not implement this optional property; probe
    // the transform capability instead of treating a missing feature as fatal.
    let Ok(current) = (unsafe { api.GetValue(&CODECAPI_AVLowLatencyMode) }) else {
        return Ok(());
    };
    // Microsoft documents VT_UI4 for its H.264 decoder and VT_BOOL for the
    // general codec property. Query this transform's actual variant contract.
    let enabled = match current.vt() {
        VT_BOOL => VARIANT::from(true),
        VT_UI4 => VARIANT::from(1u32),
        _ => return Err(VideoError::Contract),
    };
    unsafe {
        api.SetValue(&CODECAPI_AVLowLatencyMode, &enabled)?;
    }
    Ok(())
}
pub(super) fn coded_limits(api: &ICodecAPI, width: u32, height: u32) -> Result<(), VideoError> {
    for (property, value) in [
        (CODECAPI_AVDecVideoMaxCodedWidth, width),
        (CODECAPI_AVDecVideoMaxCodedHeight, height),
    ] {
        // The published property says VT_I4; the Windows H.264 transform
        // exposes VT_UI4. Read its contract once rather than retrying failures.
        let current = unsafe { api.GetValue(&property)? };
        let limit = match current.vt() {
            VT_UI4 => VARIANT::from(value),
            VT_I4 => VARIANT::from(i32::try_from(value).map_err(|_| VideoError::Configuration)?),
            _ => return Err(VideoError::Contract),
        };
        unsafe {
            api.SetValue(&property, &limit)?;
        }
    }
    Ok(())
}
pub(super) fn candidates(
    graphics: &GraphicsDevice,
    codec: Codec,
    foundation: Rc<Foundation>,
) -> Result<Vec<Transform>, VideoError> {
    enumerate(graphics, codec, foundation, true)
}
pub(super) fn decoder_candidates(
    graphics: &GraphicsDevice,
    codec: Codec,
    foundation: Rc<Foundation>,
) -> Result<Vec<Transform>, VideoError> {
    enumerate(graphics, codec, foundation, false)
}
fn enumerate(
    graphics: &GraphicsDevice,
    codec: Codec,
    foundation: Rc<Foundation>,
    encoder: bool,
) -> Result<Vec<Transform>, VideoError> {
    let attrs = attributes()?;
    unsafe {
        attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID, graphics.adapter_luid() as u64)?;
    }
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if encoder {
            codec.subtype()
        } else {
            MFVideoFormat_NV12
        },
    };
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if encoder {
            MFVideoFormat_NV12
        } else {
            codec.subtype()
        },
    };
    let mut list = Activations {
        pointer: std::ptr::null_mut(),
        count: 0,
    };
    unsafe {
        if encoder {
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &attrs,
                &mut list.pointer,
                &mut list.count,
            )?;
        } else {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut list.pointer,
                &mut list.count,
            )?;
        }
    }
    if list.pointer.is_null() && list.count != 0 {
        return Err(VideoError::Contract);
    }
    let mut result = Vec::new();
    let mut rejected = Vec::new();
    for i in 0..list.count {
        let activation = unsafe { &*list.pointer.add(i as usize) }
            .as_ref()
            .ok_or(VideoError::Contract)?;
        let name = allocated_string(activation, &MFT_FRIENDLY_NAME_Attribute)?;
        let opened = (|| {
            let mft: IMFTransform = unsafe { activation.ActivateObject()? };
            let activated = Activated(Some(activation.clone()));
            let attributes = unsafe { mft.GetAttributes()? };
            let asynchronous = match unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) } {
                Ok(v) => v != 0,
                Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => false,
                Err(e) => return Err(e.into()),
            };
            if asynchronous != encoder || unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE)? } != 1
            {
                return Err(VideoError::Unsupported(
                    "transform does not implement the requested D3D11 processing contract".into(),
                ));
            }
            unsafe {
                if asynchronous {
                    attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                }
                attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            }
            let mut token = 0;
            let mut manager = None;
            unsafe {
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            }
            let manager = manager.ok_or(VideoError::Contract)?;
            unsafe {
                manager.ResetDevice(&graphics.device, token)?;
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }
            let events = if asynchronous {
                Some(mft.cast()?)
            } else {
                None
            };
            Ok(Transform {
                mft,
                events,
                name: name.clone(),
                manager,
                activation: activated,
                _foundation: foundation.clone(),
            })
        })();
        match opened {
            Ok(t) => result.push(t),
            Err(e) => rejected.push(format!("{name}: {e}")),
        }
    }
    if result.is_empty() {
        return Err(VideoError::Unsupported(if rejected.is_empty() {
            "no registered D3D11 transform for this adapter, codec and processing model".into()
        } else {
            rejected.join("; ")
        }));
    }
    Ok(result)
}
fn allocated_string(attributes: &IMFAttributes, key: &GUID) -> Result<String, VideoError> {
    let mut value = PWSTR::null();
    let mut count = 0;
    unsafe {
        attributes.GetAllocatedString(key, &mut value, &mut count)?;
    }
    if value.is_null() {
        return Err(VideoError::Contract);
    }
    let string = if count <= 4096 {
        Some(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(value.0, count as usize)
        }))
    } else {
        None
    };
    unsafe {
        CoTaskMemFree(Some(value.0.cast()));
    }
    string.ok_or(VideoError::Contract)
}
