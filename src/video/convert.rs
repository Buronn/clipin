//! GPU color conversion and scaling: BGRA desktop texture to NV12.
//!
//! Uses the D3D11 video processor, which runs on the GPU's fixed-function
//! video hardware. The output textures are handed to the hardware encoder
//! without ever touching system memory.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

/// How many NV12 textures rotate between the converter and the encoder.
/// Hardware encoders keep a few frames in flight; this must exceed that.
const OUTPUT_POOL: usize = 8;

pub struct VideoConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_view: Option<(usize, ID3D11VideoProcessorInputView)>,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next_output: usize,
}

impl VideoConverter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: (u32, u32),
        crop: RECT,
        output: (u32, u32),
        fps: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("device has no video support (ID3D11VideoDevice)")?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .context("context has no video support (ID3D11VideoContext)")?;

        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
            .context("CreateVideoProcessorEnumerator failed")?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .context("CreateVideoProcessor failed")?;

        let dest_rect = RECT {
            left: 0,
            top: 0,
            right: output.0 as i32,
            bottom: output.1 as i32,
        };
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&crop));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dest_rect));
        }

        // Full-range RGB in, limited-range BT.709 YCbCr out (what players expect).
        if let Ok(context1) = video_context.cast::<ID3D11VideoContext1>() {
            unsafe {
                context1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                context1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            }
        } else {
            // Bitfield: Usage:1 RGB_Range:1 YCbCr_Matrix:1 YCbCr_xvYCC:1 Nominal_Range:2
            let input_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let output_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            unsafe {
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input_space);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &output_space);
            }
        }

        let mut outputs = Vec::with_capacity(OUTPUT_POOL);
        for _ in 0..OUTPUT_POOL {
            let texture = create_nv12_texture(device, output.0, output.1)?;
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &enumerator,
                    &view_desc,
                    Some(&mut view),
                )
            }
            .context("CreateVideoProcessorOutputView failed")?;
            outputs.push((
                texture,
                view.context("CreateVideoProcessorOutputView returned no view")?,
            ));
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            input_view: None,
            outputs,
            next_output: 0,
        })
    }

    /// Changes the part of the input that is converted. The size must not
    /// change: the output keeps its dimensions.
    pub fn set_crop(&self, crop: RECT) {
        unsafe {
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&crop),
            );
        }
    }

    /// Converts `input` into the next NV12 texture of the pool and returns it.
    pub fn convert(&mut self, input: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        let input_view = self.input_view_for(input)?;
        let (output_texture, output_view) = &self.outputs[self.next_output];
        self.next_output = (self.next_output + 1) % self.outputs.len();

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let result = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("VideoProcessorBlt failed")?;
        Ok(output_texture.clone())
    }

    fn input_view_for(&mut self, input: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let key = input.as_raw() as usize;
        if let Some((cached_key, view)) = &self.input_view
            && *cached_key == key
        {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )
        }
        .context("CreateVideoProcessorInputView failed")?;
        let view = view.context("CreateVideoProcessorInputView returned no view")?;
        self.input_view = Some((key, view.clone()));
        Ok(view)
    }
}

fn create_nv12_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .with_context(|| format!("cannot create NV12 texture {width}x{height}"))?;
    texture.context("CreateTexture2D returned no texture")
}

/// A rectangle covering a whole texture of `size`.
pub fn full_rect(size: (u32, u32)) -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: size.0 as i32,
        bottom: size.1 as i32,
    }
}

/// Output size for a capture of `input` scaled to at most `max_height`
/// lines, keeping the aspect ratio. Both dimensions are even (required by
/// 4:2:0 chroma subsampling).
pub fn scaled_size(input: (u32, u32), max_height: Option<u32>) -> (u32, u32) {
    let (w, h) = input;
    let target_h = match max_height {
        Some(limit) if limit > 0 && limit < h => limit,
        _ => h,
    };
    let target_w = ((u64::from(w) * u64::from(target_h) + u64::from(h) / 2) / u64::from(h)) as u32;
    (even(target_w.max(2)), even(target_h.max(2)))
}

fn even(value: u32) -> u32 {
    value & !1
}
