//! Hardware-only, low-latency Media Foundation encode. No CPU pixel readback.
use super::{
    capture::{CaptureError, CaptureFrame},
    graphics::GraphicsDevice,
    mf::{self, Transform},
    processor::{Conversion, VideoProcessor},
};
use bytes::Bytes;
use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};
use windows::{
    Win32::{Graphics::Direct3D11::*, Media::MediaFoundation::*, System::Variant::VARIANT},
    core::{GUID, Interface},
};
const MAX_PACKET: usize = 8 * 1024 * 1024;
#[cfg(test)]
#[path = "video_bench.rs"]
mod benchmark;
#[cfg(test)]
#[path = "desktop_check.rs"]
mod desktop_check;
pub use foldvia_protocol::video::VideoCodec as Codec;
pub(super) trait NativeCodec {
    fn subtype(self) -> GUID;
}
impl NativeCodec for Codec {
    fn subtype(self) -> GUID {
        match self {
            Self::H264 => MFVideoFormat_H264,
            Self::Av1 => MFVideoFormat_AV1,
        }
    }
}
/// Candidate discovery is followed by actual configuration on the viewer adapter.
pub fn decoder_capabilities() -> Result<Vec<Codec>, VideoError> {
    let mut available = Vec::new();
    for display in super::graphics::displays()? {
        let graphics = GraphicsDevice::open(display.id.adapter_luid)?;
        for codec in Codec::PREFERENCE {
            if !available.contains(&codec)
                && super::mf::decoder_candidates(&graphics, codec, super::mf::Foundation::start()?)
                    .is_ok_and(|c| !c.is_empty())
            {
                available.push(codec);
            }
        }
    }
    Ok(available)
}
#[derive(Clone, Copy, Debug)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub codec: Codec,
}
impl VideoConfig {
    pub(super) fn validate(self) -> Result<(), VideoError> {
        if self.width < 16
            || self.height < 16
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || self.width as u64 * self.height as u64 > 3840 * 2160
            || self.fps == 0
            || self.fps > 144
            || self.bitrate == 0
        {
            return Err(VideoError::Configuration);
        }
        Ok(())
    }
}
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error(transparent)]
    Capture(#[from] CaptureError),
    #[error("{operation}: {source}")]
    Operation {
        operation: &'static str,
        source: windows::core::Error,
    },
    #[error(transparent)]
    Native(#[from] windows::core::Error),
    #[error("invalid video configuration")]
    Configuration,
    #[error("native codec violated its buffer or processing contract")]
    Contract,
    #[error("hardware video path unavailable: {0}")]
    Unsupported(String),
    #[error("encoder input queue is full")]
    Backpressure,
    #[error("compressed video violates the negotiated codec configuration")]
    Bitstream,
}
pub struct EncodedVideo {
    pub data: Bytes,
    pub timestamp_100ns: i64,
    pub key_frame: bool,
}
pub(super) struct NativeOutput(pub MFT_OUTPUT_DATA_BUFFER);
impl Drop for NativeOutput {
    fn drop(&mut self) {
        drop(self.0.pSample.take());
        drop(self.0.pEvents.take());
    }
}
struct LockedBuffer {
    buffer: IMFMediaBuffer,
    data: *mut u8,
    length: u32,
    maximum: u32,
}
impl LockedBuffer {
    fn open(buffer: IMFMediaBuffer) -> Result<Self, VideoError> {
        let mut data = std::ptr::null_mut();
        let (mut max, mut length) = (0, 0);
        unsafe {
            buffer.Lock(&mut data, Some(&mut max), Some(&mut length))?;
        }
        let guard = Self {
            buffer,
            data,
            length,
            maximum: max,
        };
        if data.is_null() || length > max || length as usize > MAX_PACKET {
            return Err(VideoError::Contract);
        }
        Ok(guard)
    }
    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.data, self.length as usize) }
    }
}
impl Drop for LockedBuffer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}
pub struct HardwareEncoder {
    // Transform/allocator hold references to the native manager and its GPU.
    allocator: IMFVideoSampleAllocatorEx,
    api: ICodecAPI,
    converter: VideoProcessor,
    transform: Transform,
    config: VideoConfig,
    input_credits: u32,
    output_credits: u32,
    frame: u32,
    last_timestamp: Option<i64>,
}
impl HardwareEncoder {
    pub fn open(
        graphics: &GraphicsDevice,
        input_width: u32,
        input_height: u32,
        config: VideoConfig,
    ) -> Result<Self, VideoError> {
        config.validate()?;
        let foundation = mf::Foundation::start()?;
        let mut errors = Vec::new();
        for transform in mf::candidates(graphics, config.codec, foundation)? {
            let name = transform.name.clone();
            match Self::configure(graphics, input_width, input_height, config, transform) {
                Ok(e) => return Ok(e),
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        Err(VideoError::Unsupported(errors.join("; ")))
    }
    fn configure(
        graphics: &GraphicsDevice,
        input_width: u32,
        input_height: u32,
        config: VideoConfig,
        transform: Transform,
    ) -> Result<Self, VideoError> {
        let api: ICodecAPI = transform.mft.cast()?;
        mf::enable_low_latency(&api)?;
        for (property, value) in [
            (CODECAPI_AVEncCommonRateControlMode, 0u32),
            (CODECAPI_AVEncMPVDefaultBPictureCount, 0u32),
            (CODECAPI_AVEncMPVGOPSize, config.fps),
            (CODECAPI_AVEncCommonMeanBitRate, config.bitrate),
        ] {
            // Optional encoder knobs differ by vendor; probe support before
            // setting, and never hide a genuine SetValue failure.
            if unsafe { api.GetValue(&property) }.is_ok() {
                unsafe {
                    api.SetValue(&property, &VARIANT::from(value))?;
                }
            }
        }
        let output = video_type(config.codec.subtype(), config)?;
        unsafe {
            output.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate)?;
            transform.mft.SetOutputType(0, &output, 0)?;
        }
        let input = video_type(MFVideoFormat_NV12, config)?;
        unsafe {
            input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            transform.mft.SetInputType(0, &input, 0)?;
        }
        let allocator: IMFVideoSampleAllocatorEx = unsafe {
            let mut out = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut out)?;
            if out.is_null() {
                return Err(VideoError::Contract);
            }
            IMFVideoSampleAllocatorEx::from_raw(out)
        };
        let attributes = mf::attributes()?;
        unsafe {
            attributes.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
            allocator.SetDirectXManager(&transform.manager)?;
            allocator.InitializeSampleAllocatorEx(3, 4, &attributes, &input)?;
        }
        let converter = VideoProcessor::new(
            graphics,
            (input_width, input_height),
            (config.width, config.height),
            config.fps,
            Conversion::Encode,
        )?;
        unsafe {
            transform
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(Self {
            allocator,
            api,
            converter,
            transform,
            config,
            input_credits: 0,
            output_credits: 0,
            frame: 0,
            last_timestamp: None,
        })
    }
    pub fn name(&self) -> &str {
        &self.transform.name
    }
    pub fn gpu_copy_count(&self) -> u64 {
        self.converter.gpu_copy_count()
    }
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), VideoError> {
        if bitrate == 0 {
            return Err(VideoError::Configuration);
        }
        unsafe {
            self.api
                .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate))?;
        }
        self.config.bitrate = bitrate;
        Ok(())
    }
    pub fn request_keyframe(&self) -> Result<(), VideoError> {
        unsafe {
            self.api
                .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
        }
        Ok(())
    }
    pub fn submit(&mut self, frame: &CaptureFrame, timestamp_100ns: i64) -> Result<(), VideoError> {
        let info = frame.info();
        // WGC can expose a padded surface. Bind the processing rectangle to
        // actual content, never to undefined pixels outside ContentSize.
        if (info.width, info.height) != self.converter.input_size() {
            return Err(VideoError::Configuration);
        }
        let read = frame.gpu_read().map_err(|e| {
            if matches!(e, CaptureError::Backpressure) {
                VideoError::Backpressure
            } else {
                e.into()
            }
        })?;
        let result = self.submit_texture(&frame.texture, timestamp_100ns);
        if matches!(&result, Err(VideoError::Backpressure)) {
            read.cancel();
        }
        result
    }
    fn submit_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp_100ns: i64,
    ) -> Result<(), VideoError> {
        if timestamp_100ns < 0
            || self
                .last_timestamp
                .is_some_and(|previous| timestamp_100ns <= previous)
        {
            return Err(VideoError::Configuration);
        }
        self.events()?;
        if self.input_credits == 0 {
            return Err(VideoError::Backpressure);
        }
        let sample = unsafe { self.allocator.AllocateSample() }.map_err(|e| {
            if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY {
                VideoError::Backpressure
            } else {
                e.into()
            }
        })?;
        let buffer: IMFDXGIBuffer = unsafe { sample.GetBufferByIndex(0)? }.cast()?;
        let mut resource = std::ptr::null_mut();
        unsafe {
            buffer.GetResource(&ID3D11Texture2D::IID, &mut resource)?;
        }
        if resource.is_null() {
            return Err(VideoError::Contract);
        }
        let target = unsafe { ID3D11Texture2D::from_raw(resource) };
        let index = unsafe { buffer.GetSubresourceIndex()? };
        self.converter
            .convert(texture, 0, &target, index, self.frame)?;
        unsafe {
            sample.SetSampleTime(timestamp_100ns)?;
            sample.SetSampleDuration(10_000_000 / self.config.fps as i64)?;
            self.transform
                .mft
                .ProcessInput(0, &sample, 0)
                .map_err(|source| VideoError::Operation {
                    operation: "MFT ProcessInput",
                    source,
                })?;
        }
        self.input_credits -= 1;
        self.last_timestamp = Some(timestamp_100ns);
        self.frame = self.frame.wrapping_add(1);
        Ok(())
    }
    fn events(&mut self) -> Result<bool, VideoError> {
        let events = self.transform.events.as_ref().ok_or(VideoError::Contract)?;
        let mut drained = false;
        for _ in 0..64 {
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(drained),
                Err(e) => return Err(e.into()),
            };
            unsafe {
                event.GetStatus()?.ok()?;
            }
            match unsafe { event.GetType()? } {
                t if t == METransformNeedInput.0 as u32 => {
                    self.input_credits = self
                        .input_credits
                        .checked_add(1)
                        .filter(|v| *v <= 16)
                        .ok_or(VideoError::Contract)?;
                }
                t if t == METransformHaveOutput.0 as u32 => {
                    self.output_credits = self
                        .output_credits
                        .checked_add(1)
                        .filter(|v| *v <= 16)
                        .ok_or(VideoError::Contract)?;
                }
                t if t == METransformDrainComplete.0 as u32 => drained = true,
                _ => {}
            }
        }
        Err(VideoError::Contract)
    }
    pub fn receive(&mut self) -> Result<Option<EncodedVideo>, VideoError> {
        self.events()?;
        let Some(sample) = self.output()? else {
            return Ok(None);
        };
        let timestamp_100ns = unsafe { sample.GetSampleTime()? };
        let key_frame = match unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) } {
            Ok(v) => v != 0,
            Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => false,
            Err(e) => return Err(e.into()),
        };
        let locked = LockedBuffer::open(unsafe { sample.ConvertToContiguousBuffer()? })?;
        if locked.length == 0 {
            return Err(VideoError::Contract);
        }
        Ok(Some(EncodedVideo {
            data: Bytes::copy_from_slice(locked.bytes()),
            timestamp_100ns,
            key_frame,
        }))
    }
    fn output(&mut self) -> Result<Option<IMFSample>, VideoError> {
        if self.output_credits == 0 {
            return Ok(None);
        }
        let info = unsafe { self.transform.mft.GetOutputStreamInfo(0)? };
        let provided = info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;
        let sample = if provided {
            None
        } else {
            if info.cbSize == 0 || info.cbSize as usize > MAX_PACKET {
                return Err(VideoError::Contract);
            }
            let sample = unsafe { MFCreateSample()? };
            unsafe {
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
            }
            Some(sample)
        };
        let mut output = NativeOutput(MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        });
        let mut status = 0;
        let result = unsafe {
            self.transform
                .mft
                .ProcessOutput(0, std::slice::from_mut(&mut output.0), &mut status)
        };
        // An asynchronous HaveOutput event permits exactly one call,
        // including a call that reports a stream-format change.
        self.output_credits -= 1;
        if let Err(e) = result {
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                let output = unsafe { self.transform.mft.GetOutputAvailableType(0, 0)? };
                if unsafe { output.GetGUID(&MF_MT_SUBTYPE)? } != self.config.codec.subtype()
                    || unsafe { output.GetUINT64(&MF_MT_FRAME_SIZE)? }
                        != ((self.config.width as u64) << 32) | self.config.height as u64
                {
                    return Err(VideoError::Contract);
                }
                unsafe {
                    self.transform.mft.SetOutputType(0, &output, 0)?;
                }
                return Ok(None);
            }
            return Err(e.into());
        }
        Ok(Some(output.0.pSample.take().ok_or(VideoError::Contract)?))
    }
    fn drain(&mut self) -> Result<(), VideoError> {
        unsafe {
            self.transform
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        // The session's worker has a 3 s shutdown envelope. Reserve at most 2 s
        // for the native completion protocol, leaving time for final releases.
        // Flush alone discards output but does not establish DrainComplete for
        // queued hardware work. Release the allocator only after that boundary.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let drained = self.events()?;
            while self.output_credits != 0 {
                drop(self.output()?);
            }
            if drained {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(VideoError::Contract);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    pub fn sequence_header(&self) -> Result<Vec<u8>, VideoError> {
        let output = unsafe { self.transform.mft.GetOutputCurrentType(0)? };
        let size = match unsafe { output.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
            Ok(n) => n,
            Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        if size > 16384 {
            return Err(VideoError::Contract);
        }
        let mut bytes = vec![0; size as usize];
        unsafe {
            output.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None)?;
        }
        Ok(bytes)
    }
    /// Stop asynchronous work before releasing native sample/GPU owners.
    /// Normal worker shutdown and reconfiguration propagate this result.
    pub fn close(&mut self) -> Result<(), VideoError> {
        if !self.transform.is_open() {
            return Ok(());
        }
        let mut result = self.drain();
        unsafe {
            for message in [MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_END_STREAMING] {
                if let Err(error) = self.transform.mft.ProcessMessage(message, 0)
                    && result.is_ok()
                {
                    result = Err(error.into());
                }
            }
        }
        if let Err(error) = self.transform.shutdown()
            && result.is_ok()
        {
            result = Err(error.into());
        }
        result
    }
}
impl Drop for HardwareEncoder {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("Foldvia encoder close failed ({}): {error}", self.name());
        }
    }
}
pub(super) fn video_type(subtype: GUID, config: VideoConfig) -> Result<IMFMediaType, VideoError> {
    let t = unsafe { MFCreateMediaType()? };
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT64(
            &MF_MT_FRAME_SIZE,
            ((config.width as u64) << 32) | config.height as u64,
        )?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((config.fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
    }
    Ok(t)
}
pub(super) fn compressed_sample(
    data: &[u8],
    timestamp: i64,
    fps: u32,
    key: bool,
    discontinuity: bool,
) -> Result<IMFSample, VideoError> {
    if data.is_empty() || data.len() > MAX_PACKET || timestamp < 0 || fps == 0 {
        return Err(VideoError::Configuration);
    }
    let sample = unsafe { MFCreateSample()? };
    let buffer = unsafe { MFCreateMemoryBuffer(data.len() as u32)? };
    let locked = LockedBuffer::open(buffer.clone())?;
    if data.len() > locked.maximum as usize {
        return Err(VideoError::Contract);
    }
    unsafe { std::slice::from_raw_parts_mut(locked.data, data.len()) }.copy_from_slice(data);
    drop(locked);
    unsafe {
        buffer.SetCurrentLength(data.len() as u32)?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(timestamp)?;
        sample.SetSampleDuration(10_000_000 / fps as i64)?;
        sample.SetUINT32(&MFSampleExtension_CleanPoint, key as u32)?;
        sample.SetUINT32(&MFSampleExtension_Discontinuity, discontinuity as u32)?;
    }
    Ok(sample)
}
#[cfg(test)]
mod tests {
    use super::super::graphics::displays;
    use super::*;
    use std::time::Duration;
    use windows::Win32::Graphics::Dxgi::Common::*;
    #[test]
    #[ignore = "requires a real Windows GPU hardware encoder"]
    fn actual_h264_gpu_encoder_and_dynamic_controls() {
        let display = displays().unwrap().into_iter().next().unwrap();
        let graphics = GraphicsDevice::open(display.id.adapter_luid).unwrap();
        let config = VideoConfig {
            width: 256,
            height: 256,
            fps: 30,
            bitrate: 2_000_000,
            codec: Codec::H264,
        };
        let mut encoder = HardwareEncoder::open(&graphics, 256, 256, config).unwrap();
        println!("hardware encoder: {}", encoder.name());
        let pixels = vec![0xff802040u32; 256 * 256];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 256,
            Height: 256,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: 256 * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe {
            graphics
                .device
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))
                .unwrap();
        }
        let texture = texture.unwrap();
        let start = std::time::Instant::now();
        let (mut sent, mut received) = (0, 0);
        let mut key = false;
        let mut packets = Vec::new();
        while start.elapsed() < Duration::from_secs(5) && received < 4 {
            if sent < 4 {
                match encoder.submit_texture(&texture, sent * 333333) {
                    Ok(()) => sent += 1,
                    Err(VideoError::Backpressure) => {}
                    Err(e) => panic!("encode input: {e}"),
                }
            }
            if let Some(packet) = encoder.receive().unwrap() {
                assert!(!packet.data.is_empty());
                assert!(packet.timestamp_100ns >= 0);
                key |= packet.key_frame;
                packets.push(packet);
                received += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(received, 4);
        assert!(key);
        encoder.set_bitrate(1_000_000).unwrap();
        encoder.request_keyframe().unwrap();
        let requested = std::time::Instant::now();
        let mut submitted = false;
        let mut forced = false;
        while requested.elapsed() < Duration::from_secs(3) && !forced {
            if !submitted {
                match encoder.submit_texture(&texture, 4 * 333333) {
                    Ok(()) => submitted = true,
                    Err(VideoError::Backpressure) => {}
                    Err(e) => panic!("forced frame input: {e}"),
                }
            }
            if let Some(packet) = encoder.receive().unwrap() {
                assert_eq!(packet.timestamp_100ns, 4 * 333333);
                assert!(packet.key_frame);
                packets.push(packet);
                forced = true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(forced, "keyframe request did not produce a real keyframe");
        assert_eq!(encoder.gpu_copy_count(), 5);
        let header = encoder.sequence_header().unwrap();
        let mut decoder =
            super::super::decode::D3dDecoder::open(&graphics, config, &header).unwrap();
        println!("GPU decoder: {}", decoder.name());
        let (mut index, mut decoded) = (0, 0);
        let decode_started = std::time::Instant::now();
        while decoded < packets.len() && decode_started.elapsed() < Duration::from_secs(5) {
            if index < packets.len() {
                match decoder.submit(&packets[index]) {
                    Ok(()) => index += 1,
                    Err(VideoError::Backpressure) => {}
                    Err(e) => panic!("decoder input: {e}"),
                }
            }
            if let Some(frame) = decoder.receive().unwrap() {
                assert_eq!(frame.timestamp_100ns, decoded as i64 * 333333);
                assert_eq!((frame.width, frame.height), (256, 256));
                // Verification-only readback of our own synthetic GPU image.
                // Production decoder output remains an owned native GPU lease.
                let (texture, slice) = unsafe { frame.native_surface() };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe {
                    texture.GetDesc(&mut desc);
                }
                desc.ArraySize = 1;
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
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
                        .CopySubresourceRegion(&staging, 0, 0, 0, 0, texture, slice, None);
                    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                    graphics
                        .context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                        .unwrap();
                    let luma = *((map.pData as *const u8).add(map.RowPitch as usize * 128 + 128));
                    graphics.context.Unmap(&staging, 0);
                    assert!((luma as i32 - 63).abs() <= 4, "decoded BT.709 luma: {luma}");
                }
                decoded += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(decoded, packets.len());
        let mut rendered_decoder =
            super::super::render::VideoDecoder::new(&graphics, config, &header, 128, 128).unwrap();
        let (mut submitted_count, mut rendered_count) = (0, 0);
        let render_started = std::time::Instant::now();
        while rendered_count < packets.len() && render_started.elapsed() < Duration::from_secs(5) {
            if submitted_count < packets.len() {
                match rendered_decoder.submit(&packets[submitted_count]) {
                    Ok(()) => submitted_count += 1,
                    Err(VideoError::Backpressure) => {}
                    Err(e) => panic!("render input: {e}"),
                }
            }
            if let Some(rendered) = rendered_decoder.receive().unwrap() {
                assert_eq!(rendered.size(), (128, 128));
                assert_eq!(rendered.timestamp_100ns, rendered_count as i64 * 333333);
                let texture = unsafe { rendered.native_texture() };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe {
                    texture.GetDesc(&mut desc);
                }
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut staging = None;
                unsafe {
                    graphics
                        .device
                        .CreateTexture2D(&desc, None, Some(&mut staging))
                        .unwrap();
                }
                let staging = staging.unwrap();
                unsafe {
                    graphics.context.CopyResource(&staging, texture);
                    let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                    graphics
                        .context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                        .unwrap();
                    let pixel = std::ptr::read_unaligned(
                        (map.pData as *const u8)
                            .add(map.RowPitch as usize * 64 + 64 * 4)
                            .cast::<[u8; 4]>(),
                    );
                    graphics.context.Unmap(&staging, 0);
                    for (actual, expected) in pixel.into_iter().zip([64, 32, 128, 255]) {
                        assert!(
                            (actual as i32 - expected).abs() <= 8,
                            "rendered BGRA: {pixel:?}"
                        );
                    }
                }
                rendered_count += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(rendered_count, packets.len());
        let mut bounded_decoder = super::super::decode::D3dDecoder::open(
            &graphics,
            VideoConfig {
                width: 128,
                height: 128,
                ..config
            },
            &[],
        )
        .unwrap();
        let mut rejected = false;
        for packet in &packets {
            if bounded_decoder.submit(packet).is_err() {
                rejected = true;
                break;
            }
            match bounded_decoder.receive() {
                Err(_) => {
                    rejected = true;
                    break;
                }
                Ok(Some(_)) => panic!("larger unnegotiated picture was decoded"),
                Ok(None) => {}
            }
        }
        assert!(rejected, "oversized codec picture was not rejected");
        let report = serde_json::json!({"scope":"real GPU synthetic texture -> Quick Sync H.264 -> D3D11 decoder -> GPU BGRA scaling; no desktop, network or UI", "encoder":encoder.name(),"decoder":decoder.name(),"width":256,"height":256,"frames":decoded,"forced_keyframe":forced,"gpu_input_copies":encoder.gpu_copy_count(),"encoded_bytes":packets.iter().map(|p|p.data.len()).sum::<usize>(),"bt709_luma_verified":true,"rendered_size":[128,128],"bt709_bgra_verified":true});
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../verification/hardware");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("h264-roundtrip.json"),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
        println!("{report}");
    }
}
