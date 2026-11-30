//! The same GPU color/scale operation serves capture encoding and presentation.
use super::{graphics::GraphicsDevice, video::VideoError};
use std::{marker::PhantomData, mem::ManuallyDrop, rc::Rc};
use windows::{
    Win32::{
        Foundation::RECT,
        Graphics::{Direct3D11::*, Dxgi::Common::*},
    },
    core::Interface,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Conversion {
    Encode,
    Display,
}
impl Conversion {
    fn formats(self) -> (DXGI_FORMAT, DXGI_FORMAT) {
        match self {
            Self::Encode => (DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12),
            Self::Display => (DXGI_FORMAT_NV12, DXGI_FORMAT_B8G8R8A8_UNORM),
        }
    }
}
pub(super) struct VideoProcessor {
    graphics: ID3D11Device,
    immediate: ID3D11DeviceContext,
    scratch: Option<ID3D11Texture2D>,
    gpu_copies: u64,
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: (u32, u32),
    output: (u32, u32),
    conversion: Conversion,
    _thread: PhantomData<Rc<()>>,
}
impl VideoProcessor {
    pub fn new(
        graphics: &GraphicsDevice,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
        conversion: Conversion,
    ) -> Result<Self, VideoError> {
        if [input.0, input.1, output.0, output.1]
            .iter()
            .any(|v| *v == 0 || *v > 16384)
            || fps == 0
            || fps > 144
        {
            return Err(VideoError::Configuration);
        }
        let device: ID3D11VideoDevice = graphics.device.cast()?;
        let context: ID3D11VideoContext1 = graphics.context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { device.CreateVideoProcessorEnumerator(&desc)? };
        let (input_format, output_format) = conversion.formats();
        if unsafe { enumerator.CheckVideoProcessorFormat(input_format)? }
            & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32
            == 0
            || unsafe { enumerator.CheckVideoProcessorFormat(output_format)? }
                & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32
                == 0
        {
            return Err(VideoError::Unsupported(
                "GPU BGRA/NV12 video processing".into(),
            ));
        }
        let processor = unsafe { device.CreateVideoProcessor(&enumerator, 0)? };
        let rect = |size: (u32, u32)| RECT {
            left: 0,
            top: 0,
            right: size.0 as i32,
            bottom: size.1 as i32,
        };
        let source = rect(input);
        let target = rect(output);
        let destination = if conversion == Conversion::Display {
            let view = foldvia_protocol::input::Viewport::fit(input, output)
                .ok_or(VideoError::Configuration)?;
            RECT {
                left: view.left,
                top: view.top,
                right: view.left + view.width as i32,
                bottom: view.top + view.height as i32,
            }
        } else {
            target
        };
        let (input_color, output_color) = match conversion {
            Conversion::Encode => (
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            ),
            Conversion::Display => (
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            ),
        };
        unsafe {
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&destination));
            context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            context.VideoProcessorSetOutputBackgroundColor(
                &processor,
                false,
                &D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.0,
                            G: 0.0,
                            B: 0.0,
                            A: 1.0,
                        },
                    },
                },
            );
            context.VideoProcessorSetOutputAlphaFillMode(
                &processor,
                D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,
                0,
            );
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, input_color);
            context.VideoProcessorSetOutputColorSpace1(&processor, output_color);
        }
        Ok(Self {
            graphics: graphics.device.clone(),
            immediate: graphics.context.clone(),
            scratch: None,
            gpu_copies: 0,
            device,
            context,
            enumerator,
            processor,
            input,
            output,
            conversion,
            _thread: PhantomData,
        })
    }
    pub fn gpu_copy_count(&self) -> u64 {
        self.gpu_copies
    }
    pub fn input_size(&self) -> (u32, u32) {
        self.input
    }
    pub fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        source_index: u32,
        target: &ID3D11Texture2D,
        target_index: u32,
        frame: u32,
    ) -> Result<(), VideoError> {
        let (mut source_desc, mut target_desc) = (
            D3D11_TEXTURE2D_DESC::default(),
            D3D11_TEXTURE2D_DESC::default(),
        );
        unsafe {
            source.GetDesc(&mut source_desc);
            target.GetDesc(&mut target_desc);
        }
        let (input_format, output_format) = self.conversion.formats();
        let native = |d: &D3D11_TEXTURE2D_DESC, index: u32| {
            d.Usage == D3D11_USAGE_DEFAULT
                && d.CPUAccessFlags == 0
                && d.MipLevels == 1
                && d.SampleDesc.Count == 1
                && index < d.ArraySize
                && d.Width <= 16384
                && d.Height <= 16384
        };
        if !native(&source_desc, source_index)
            || !native(&target_desc, target_index)
            || source_desc.Width < self.input.0
            || source_desc.Height < self.input.1
            || (target_desc.Width, target_desc.Height) != self.output
            || source_desc.Format != input_format
            || target_desc.Format != output_format
            || source == target
            || unsafe { source.GetDevice()? } != self.graphics
            || unsafe { target.GetDevice()? } != self.graphics
        {
            return Err(VideoError::Configuration);
        }
        let eligible = (D3D11_BIND_RENDER_TARGET
            | D3D11_BIND_DECODER
            | D3D11_BIND_VIDEO_ENCODER
            | D3D11_BIND_UNORDERED_ACCESS)
            .0 as u32;
        // Shader-only desktop surfaces cannot be VP inputs. This is an explicit
        // GPU copy, never an uncompressed CPU readback or software conversion.
        let (source, source_index) =
            if source_desc.BindFlags != 0 && source_desc.BindFlags & eligible == 0 {
                if self.conversion != Conversion::Encode {
                    return Err(VideoError::Configuration);
                }
                if self.scratch.is_none() {
                    let desc = D3D11_TEXTURE2D_DESC {
                        ArraySize: 1,
                        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                        MiscFlags: 0,
                        CPUAccessFlags: 0,
                        ..source_desc
                    };
                    unsafe {
                        self.graphics
                            .CreateTexture2D(&desc, None, Some(&mut self.scratch))?;
                    }
                }
                let scratch = self.scratch.as_ref().ok_or(VideoError::Contract)?;
                unsafe {
                    self.immediate.CopySubresourceRegion(
                        scratch,
                        0,
                        0,
                        0,
                        0,
                        source,
                        source_index,
                        None,
                    );
                }
                self.gpu_copies += 1;
                (scratch, 0)
            } else {
                (source, source_index)
            };
        let mut input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        input_desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV {
            MipSlice: 0,
            ArraySlice: source_index,
        };
        let mut input = None;
        unsafe {
            self.device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input),
            )?;
        }
        let mut view = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC::default();
        if target_desc.ArraySize == 1 {
            view.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        } else {
            view.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
            view.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_VPOV {
                MipSlice: 0,
                FirstArraySlice: target_index,
                ArraySize: 1,
            };
        }
        let mut output = None;
        unsafe {
            self.device.CreateVideoProcessorOutputView(
                target,
                &self.enumerator,
                &view,
                Some(&mut output),
            )?;
        }
        let output = output.ok_or(VideoError::Contract)?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(input),
            ..Default::default()
        };
        let result = unsafe {
            self.context.VideoProcessorBlt(
                &self.processor,
                &output,
                frame,
                std::slice::from_ref(&stream),
            )
        };
        drop(stream.pInputSurface.take());
        result.map_err(|source| VideoError::Operation {
            operation: "VideoProcessorBlt",
            source,
        })?;
        Ok(())
    }
}
