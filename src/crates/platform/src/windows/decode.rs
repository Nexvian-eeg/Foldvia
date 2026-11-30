//! D3D11 decode keeps the native manager attached. Unsupported GPU formats fail
//! explicitly; it never renegotiates a software/system-memory output path.
use super::video::NativeCodec;
use super::{
    graphics::GraphicsDevice,
    mf::{self, Transform},
    video::{EncodedVideo, NativeOutput, VideoConfig, VideoError, compressed_sample, video_type},
};
use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Graphics::{Direct3D11::*, Dxgi::Common::*},
        Media::MediaFoundation::*,
    },
    core::Interface,
};
pub struct D3dDecoder {
    transform: Transform,
    device: ID3D11Device,
    config: VideoConfig,
    last_timestamp: Option<i64>,
    discontinuity: bool,
    h264_configured: bool,
}
impl D3dDecoder {
    pub fn open(
        graphics: &GraphicsDevice,
        config: VideoConfig,
        header: &[u8],
    ) -> Result<Self, VideoError> {
        config.validate()?;
        if header.len() > 16384 {
            return Err(VideoError::Configuration);
        }
        let h264_configured = if config.codec == super::video::Codec::H264 && !header.is_empty() {
            super::h264::validate(header, config, true)?
        } else {
            false
        };
        let mut errors = Vec::new();
        for transform in mf::decoder_candidates(graphics, config.codec, mf::Foundation::start()?)? {
            let name = transform.name.clone();
            match Self::configure(graphics, config, header, transform) {
                Ok(mut d) => {
                    d.h264_configured = h264_configured;
                    return Ok(d);
                }
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        Err(VideoError::Unsupported(errors.join("; ")))
    }
    fn configure(
        graphics: &GraphicsDevice,
        config: VideoConfig,
        header: &[u8],
        transform: Transform,
    ) -> Result<Self, VideoError> {
        let api: ICodecAPI = transform.mft.cast()?;
        mf::enable_low_latency(&api)?;
        let block = config.codec.coded_block();
        // Bound decoding before accepting any untrusted sequence header.
        mf::coded_limits(
            &api,
            config.width.div_ceil(block) * block,
            config.height.div_ceil(block) * block,
        )?;
        let input = video_type(config.codec.subtype(), config)?;
        unsafe {
            if !header.is_empty() {
                input.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, header)?;
            }
            transform.mft.SetInputType(0, &input, 0)?;
        }
        let output = video_type(MFVideoFormat_NV12, config)?;
        unsafe {
            transform.mft.SetOutputType(0, &output, 0)?;
            transform
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(Self {
            transform,
            device: graphics.device.clone(),
            config,
            last_timestamp: None,
            discontinuity: true,
            h264_configured: false,
        })
    }
    pub fn name(&self) -> &str {
        &self.transform.name
    }
    pub fn reset(&mut self) -> Result<(), VideoError> {
        unsafe {
            self.transform
                .mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            self.transform
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        self.discontinuity = true;
        self.last_timestamp = None;
        self.h264_configured = false;
        Ok(())
    }
    pub fn submit(&mut self, packet: &EncodedVideo) -> Result<(), VideoError> {
        let configured = if self.config.codec == super::video::Codec::H264 {
            super::h264::validate(&packet.data, self.config, !self.h264_configured)?
                || self.h264_configured
        } else {
            false
        };
        if self
            .last_timestamp
            .is_some_and(|p| packet.timestamp_100ns <= p)
        {
            return Err(VideoError::Configuration);
        }
        let sample = compressed_sample(
            &packet.data,
            packet.timestamp_100ns,
            self.config.fps,
            packet.key_frame,
            self.discontinuity,
        )?;
        match unsafe { self.transform.mft.ProcessInput(0, &sample, 0) } {
            Ok(()) => {
                self.last_timestamp = Some(packet.timestamp_100ns);
                self.discontinuity = false;
                self.h264_configured = configured;
                Ok(())
            }
            Err(e) if e.code() == MF_E_NOTACCEPTING => Err(VideoError::Backpressure),
            Err(e) => Err(e.into()),
        }
    }
    pub fn receive(&mut self) -> Result<Option<DecodedFrame<'_>>, VideoError> {
        let info = unsafe { self.transform.mft.GetOutputStreamInfo(0)? };
        if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
            return Err(VideoError::Unsupported(
                "decoder does not provide GPU samples".into(),
            ));
        }
        let mut output = NativeOutput(MFT_OUTPUT_DATA_BUFFER {
            pSample: ManuallyDrop::new(None),
            ..Default::default()
        });
        let mut status = 0;
        match unsafe {
            self.transform
                .mft
                .ProcessOutput(0, std::slice::from_mut(&mut output.0), &mut status)
        } {
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                self.renegotiate()?;
                return Ok(None);
            }
            result => result?,
        }
        let sample = output.0.pSample.take().ok_or(VideoError::Contract)?;
        let buffer: IMFDXGIBuffer =
            unsafe { sample.GetBufferByIndex(0)? }.cast().map_err(|_| {
                VideoError::Unsupported("decoder returned a system-memory sample".into())
            })?;
        let mut raw = std::ptr::null_mut();
        unsafe {
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
        }
        if raw.is_null() {
            return Err(VideoError::Contract);
        }
        let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
        let subresource = unsafe { buffer.GetSubresourceIndex()? };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut desc);
        }
        if desc.Format != DXGI_FORMAT_NV12
            || desc.Width < self.config.width
            || desc.Height < self.config.height
            || desc.Width > 16384
            || desc.Height > 16384
            || desc.MipLevels != 1
            || subresource >= desc.ArraySize
            || desc.BindFlags & D3D11_BIND_DECODER.0 as u32 == 0
            || desc.CPUAccessFlags != 0
            || unsafe { texture.GetDevice()? } != self.device
        {
            return Err(VideoError::Contract);
        }
        let timestamp_100ns = unsafe { sample.GetSampleTime()? };
        Ok(Some(DecodedFrame {
            texture,
            subresource,
            width: self.config.width,
            height: self.config.height,
            timestamp_100ns,
            _sample: sample,
            _decoder: self,
        }))
    }
    fn renegotiate(&mut self) -> Result<(), VideoError> {
        for i in 0..32 {
            let media = match unsafe { self.transform.mft.GetOutputAvailableType(0, i) } {
                Ok(m) => m,
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                Err(e) => return Err(e.into()),
            };
            if unsafe { media.GetGUID(&MF_MT_SUBTYPE)? } != MFVideoFormat_NV12 {
                continue;
            }
            validate_geometry(&media, self.config)?;
            unsafe {
                self.transform.mft.SetOutputType(0, &media, 0)?;
            }
            return Ok(());
        }
        Err(VideoError::Unsupported("NV12 GPU output media type".into()))
    }
}

fn validate_geometry(media: &IMFMediaType, config: VideoConfig) -> Result<(), VideoError> {
    let coded = unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE)? };
    let (width, height) = ((coded >> 32) as u32, coded as u32);
    // Bound native padding as well as logical size. The largest supported 4K
    // picture must fit its codec's coded block grid, rather than accepting an
    // arbitrary 16K allocation hidden behind a small display aperture.
    let block = config.codec.coded_block();
    if width < config.width
        || height < config.height
        || width > config.width.div_ceil(block) * block
        || height > config.height.div_ceil(block) * block
    {
        return Err(VideoError::Unsupported(format!(
            "decoder coded geometry {width}x{height}, negotiated {}x{}",
            config.width, config.height,
        )));
    }
    for attribute in [MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_GEOMETRIC_APERTURE] {
        let size = match unsafe { media.GetBlobSize(&attribute) } {
            Ok(n) => n as usize,
            Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => continue,
            Err(e) => return Err(e.into()),
        };
        if size != std::mem::size_of::<MFVideoArea>() {
            return Err(VideoError::Contract);
        }
        let mut bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
        let mut written = 0;
        unsafe {
            media.GetBlob(&attribute, &mut bytes, Some(&mut written))?;
        }
        if written as usize != bytes.len() {
            return Err(VideoError::Contract);
        }
        let area = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<MFVideoArea>()) };
        if area.OffsetX.value != 0
            || area.OffsetX.fract != 0
            || area.OffsetY.value != 0
            || area.OffsetY.fract != 0
            || area.Area.cx != config.width as i32
            || area.Area.cy != config.height as i32
        {
            return Err(VideoError::Unsupported(
                "decoder display aperture differs from negotiated picture".into(),
            ));
        }
        return Ok(());
    }
    if (width, height) != (config.width, config.height) {
        return Err(VideoError::Unsupported(
            "padded decoder surface has no display aperture".into(),
        ));
    }
    Ok(())
}
impl Drop for D3dDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .mft
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}
/// The MFT's tracked sample cannot return to its pool while a frame is borrowed.
/// This guard is thread-bound through the decoder's COM foundation owner.
pub struct DecodedFrame<'a> {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) subresource: u32,
    pub width: u32,
    pub height: u32,
    pub timestamp_100ns: i64,
    _sample: IMFSample,
    _decoder: &'a D3dDecoder,
}
impl DecodedFrame<'_> {
    pub(super) fn retain(&self) -> RetainedSample {
        RetainedSample {
            _sample: self._sample.clone(),
            _foundation: self._decoder.transform.foundation(),
        }
    }
    /// Borrows a decoder-pool surface for native GPU interop.
    ///
    /// # Safety
    /// Keep this frame alive until reads complete, or submit a GPU copy with
    /// synchronization that prevents the decoder from reusing the surface.
    pub unsafe fn native_surface(&self) -> (&ID3D11Texture2D, u32) {
        (&self.texture, self.subresource)
    }
}

pub(super) struct RetainedSample {
    _sample: IMFSample,
    _foundation: std::rc::Rc<mf::Foundation>,
}

#[cfg(test)]
mod tests {
    use super::super::video::Codec;
    use super::*;
    #[test]
    fn coded_padding_requires_matching_bounded_display_aperture() {
        let _foundation = mf::Foundation::start().unwrap();
        let config = VideoConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 12_000_000,
            codec: Codec::H264,
        };
        let media = video_type(MFVideoFormat_NV12, config).unwrap();
        assert!(validate_geometry(&media, config).is_ok());
        unsafe {
            media
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1088)
                .unwrap();
        }
        assert!(validate_geometry(&media, config).is_err());
        let set_aperture = |width: i32, height: i32, offset: i16| {
            let area = MFVideoArea {
                OffsetX: MFOffset {
                    value: offset,
                    fract: 0,
                },
                OffsetY: MFOffset::default(),
                Area: windows::Win32::Foundation::SIZE {
                    cx: width,
                    cy: height,
                },
            };
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    std::ptr::from_ref(&area).cast::<u8>(),
                    std::mem::size_of_val(&area),
                )
            };
            unsafe {
                media
                    .SetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes)
                    .unwrap();
            }
        };
        set_aperture(1920, 1080, 0);
        assert!(validate_geometry(&media, config).is_ok());
        set_aperture(1920, 1072, 0);
        assert!(validate_geometry(&media, config).is_err());
        set_aperture(1920, 1080, 1);
        assert!(validate_geometry(&media, config).is_err());
        set_aperture(1920, 1080, 0);
        unsafe {
            media
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 2160)
                .unwrap();
        }
        assert!(validate_geometry(&media, config).is_err());
        unsafe {
            media
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1088)
                .unwrap();
            media
                .SetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &[0; 8])
                .unwrap();
        }
        assert!(validate_geometry(&media, config).is_err());
    }
}
