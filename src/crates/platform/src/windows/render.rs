//! GPU presentation conversion. Leases prevent reuse while a consumer borrows
//! the output. UI backends must retain the lease through their GPU submission.
use super::{
    decode::{D3dDecoder, DecodedFrame, RetainedSample},
    graphics::{GpuCompletion, GraphicsDevice},
    processor::{Conversion, VideoProcessor},
    video::{EncodedVideo, VideoConfig, VideoError},
};
use windows::Win32::Graphics::{Direct3D11::*, Dxgi::Common::*};

/// Owns decode and conversion together. The decoder shuts down before a pending
/// GPU sample is released, so dropping this pipeline cannot recycle a sample
/// into a still-running transform.
pub struct VideoDecoder {
    decoder: D3dDecoder,
    renderer: BgraRenderer,
}
impl VideoDecoder {
    pub fn new(
        graphics: &GraphicsDevice,
        config: VideoConfig,
        header: &[u8],
        width: u32,
        height: u32,
    ) -> Result<Self, VideoError> {
        Ok(Self {
            decoder: D3dDecoder::open(graphics, config, header)?,
            renderer: BgraRenderer::new(graphics, config, width, height)?,
        })
    }
    pub fn name(&self) -> &str {
        self.decoder.name()
    }
    pub fn submit(&mut self, packet: &EncodedVideo) -> Result<(), VideoError> {
        self.decoder.submit(packet)
    }
    pub fn reset(&mut self) -> Result<(), VideoError> {
        self.decoder.reset()
    }
    pub fn receive(&mut self) -> Result<Option<BgraFrame<'_>>, VideoError> {
        if !self.renderer.poll()? {
            return Ok(None);
        }
        match self.decoder.receive()? {
            Some(frame) => self.renderer.convert(&frame).map(Some),
            None => Ok(None),
        }
    }
}

struct BgraRenderer {
    processor: VideoProcessor,
    target: ID3D11Texture2D,
    width: u32,
    height: u32,
    input: (u32, u32),
    frame: u32,
    completion: GpuCompletion,
    pending: Option<RetainedSample>,
}
impl BgraRenderer {
    pub fn new(
        graphics: &GraphicsDevice,
        config: VideoConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, VideoError> {
        config.validate()?;
        let processor = VideoProcessor::new(
            graphics,
            (config.width, config.height),
            (width, height),
            config.fps,
            Conversion::Display,
        )?;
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            ..Default::default()
        };
        let mut target = None;
        unsafe {
            graphics
                .device
                .CreateTexture2D(&desc, None, Some(&mut target))?;
        }
        Ok(Self {
            processor,
            target: target.ok_or(VideoError::Contract)?,
            width,
            height,
            input: (config.width, config.height),
            frame: 0,
            completion: GpuCompletion::new(graphics)?,
            pending: None,
        })
    }
    fn poll(&mut self) -> Result<bool, VideoError> {
        if !self.gpu_ready()? {
            return Ok(false);
        }
        self.pending = None;
        Ok(true)
    }
    fn gpu_ready(&self) -> Result<bool, VideoError> {
        if self.pending.is_none() {
            return Ok(true);
        }
        Ok(self.completion.ready()?)
    }
    fn convert(&mut self, frame: &DecodedFrame<'_>) -> Result<BgraFrame<'_>, VideoError> {
        if (frame.width, frame.height) != self.input {
            return Err(VideoError::Configuration);
        }
        self.processor.convert(
            &frame.texture,
            frame.subresource,
            &self.target,
            0,
            self.frame,
        )?;
        self.pending = Some(frame.retain());
        self.completion.mark();
        self.frame = self.frame.wrapping_add(1);
        Ok(BgraFrame {
            renderer: self,
            timestamp_100ns: frame.timestamp_100ns,
        })
    }
}
/// Holds the decoded sample and destination together. Neither pool can reuse a
/// texture until the consumer has completed submission and releases this frame.
pub struct BgraFrame<'a> {
    renderer: &'a BgraRenderer,
    pub timestamp_100ns: i64,
}
impl BgraFrame<'_> {
    /// Polls GPU conversion completion without mapping or copying pixels.
    pub fn is_ready(&self) -> Result<bool, VideoError> {
        self.renderer.gpu_ready()
    }
    pub fn size(&self) -> (u32, u32) {
        (self.renderer.width, self.renderer.height)
    }
    /// # Safety
    /// Keep this lease alive through all GPU reads and order the consumer's work
    /// before reuse. Holding a cloned COM pointer alone does not retain the lease.
    pub unsafe fn native_texture(&self) -> &ID3D11Texture2D {
        &self.renderer.target
    }
}
