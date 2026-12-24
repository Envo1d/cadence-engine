//! Direct3D 11 backend.
//!
//! * [`VideoRenderer`] draws a frame into any BGRA render-target texture
//!   with the GPU video processor: YCbCr to RGB, scaling, letterboxing;
//!   or into an scRGB (`R16G16B16A16_FLOAT`) texture for an HDR display
//!   ([`VideoRenderer::set_hdr_output`]).
//! * [`WindowSurface`] owns a swap chain for a window and presents
//!   frames to it, as HDR on a display with Windows HDR on.
//! * [`OffscreenTarget`] is a BGRA texture that can be read back, for tests,
//!   thumbnails, or for handing to a UI framework that composites textures.
//!
//! Everything must use the device of the [`GpuContext`] that the decoder
//! uses (see `platform_windows::register_with_gpu`): a hardware-decoded frame
//! is a texture on that device, and textures cannot cross devices. Frames in system memory, and GPU frames of another kind, are
//! uploaded into a texture first.

use std::time::{Duration, Instant};

use engine_video::tonemap::{DEFAULT_HDR_PEAK_NITS, Eetf, SDR_WHITE_NITS, ToneMapper};
use engine_video::{
    ColorInfo, ColorRange, FrameData, MatrixCoefficients, PixelFormat, Rotation, TransferFunction,
    VideoFrame, ViewMode, to_semi_planar,
};
use platform_windows::{D3D11Surface, GpuContext};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CAPS,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_ROTATION,
    D3D11_VIDEO_PROCESSOR_ROTATION_90, D3D11_VIDEO_PROCESSOR_ROTATION_180,
    D3D11_VIDEO_PROCESSOR_ROTATION_270, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorEnumerator1, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_UNKNOWN, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGIOutput6, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::core::Interface;

use crate::d3d11_hdr::{HdrPass, INTERMEDIATE_FORMAT, PassOutput, SCRGB_NITS, Scene};
use crate::d3d11_view::ViewPass;
use crate::{ColorMatrix, Rect, RenderError, fit_rect};

type Result<T> = std::result::Result<T, RenderError>;

const fn d3d11_rotation(rotation: Rotation) -> D3D11_VIDEO_PROCESSOR_ROTATION {
    match rotation {
        Rotation::None => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
        Rotation::Cw90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
        Rotation::Cw180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
        Rotation::Cw270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
    }
}

/// Names the failing call in the error, e.g. `VideoProcessorBlt: ...`.
fn api(call: &'static str) -> impl Fn(windows::core::Error) -> RenderError {
    move |e| RenderError::Api(format!("{call}: {e}"))
}

/// Input views kept per renderer. A decoder pool has ~16-20 slices; views
/// are cheap but creating one per frame is avoidable work.
const VIEW_CACHE: usize = 32;

/// The video processor for one input/output size combination.
struct Processor {
    key: ProcessorKey,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// The driver can turn the picture (`FEATURE_CAPS_ROTATION`).
    can_rotate: bool,
    /// Whether the driver converts this input format and colour space to
    /// scRGB, for the HDR pass; checked on first use.
    hdr_support: Vec<((DXGI_FORMAT, DXGI_COLOR_SPACE_TYPE, Scene), bool)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ProcessorKey {
    input: (u32, u32),
    output: (u32, u32),
}

/// A texture that system-memory frames are copied into.
struct Upload {
    texture: ID3D11Texture2D,
    format: PixelFormat,
    size: (u32, u32),
    /// The CPU frame whose pixels the texture holds.
    source: Option<UploadedFrame>,
}

/// Where the pixels of an uploaded CPU frame lived, and its size and format.
///
/// Only a check on the host's word ([`VideoRenderer::draw_again`]): a new
/// frame can be allocated where a dropped one was, with the same timestamp
/// (a host building frames, a seek back), so this alone cannot tell that a
/// frame is the same.
#[derive(Clone, Copy, PartialEq, Eq)]
struct UploadedFrame {
    luma: usize,
    luma_len: usize,
    pts: Option<i64>,
    size: (u32, u32),
    format: PixelFormat,
}

impl UploadedFrame {
    fn of(frame: &VideoFrame) -> Option<Self> {
        let luma = frame.planes()?.first()?;
        Some(Self {
            luma: luma.data.as_ptr() as usize,
            luma_len: luma.data.len(),
            pts: frame.pts,
            size: (frame.width, frame.height),
            format: frame.format,
        })
    }
}

/// What the picture of the VR pass was drawn from.
#[derive(Clone, PartialEq)]
struct EyePicture {
    texture: ID3D11Texture2D,
    slice: u32,
    pts: Option<i64>,
    /// Pixels of the frame shown (left, top, right, bottom).
    source: Rect,
    rotation: Rotation,
    hdr: Option<HdrOutput>,
}

/// Draws decoded frames into BGRA textures with the D3D11 video processor.
pub struct VideoRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    /// Colour spaces as DXGI types (Windows 10+); without it only the
    /// BT.601/709 bitfield of `ID3D11VideoContext` is available.
    video_context1: Option<ID3D11VideoContext1>,
    /// Tone mapping of HDR pictures, created on the first one.
    hdr: Option<HdrPass>,
    /// Creating the HDR pass failed; HDR goes through the driver.
    hdr_failed: bool,
    /// The display an scRGB target is shown on (see
    /// [`set_hdr_output`](Self::set_hdr_output)).
    hdr_output: Option<HdrOutput>,
    processor: Option<Processor>,
    upload: Option<Upload>,
    /// Inside [`VideoRenderer::draw_again`].
    drawing_again: bool,
    /// GPU-to-GPU copy target for decoder slices the video processor
    /// does not accept directly.
    scratch: Option<ID3D11Texture2D>,
    copy_gpu_input: bool,
    inputs: Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorInputView)>,
    output: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    aspect: Option<f64>,
    rotation: Rotation,
    background: [f32; 3],
    view: ViewMode,
    /// Fill the target instead of fitting the picture into it.
    stretch: bool,
    /// Looks into VR pictures, created on the first one.
    view_pass: Option<ViewPass>,
    /// What the pass's picture holds; `None` when it is out of date.
    eye_picture: Option<EyePicture>,
}

impl std::fmt::Debug for VideoRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoRenderer")
            .field("processor", &self.processor.as_ref().map(|p| p.key))
            .field("cached_inputs", &self.inputs.len())
            .field("aspect", &self.aspect)
            .field("rotation", &self.rotation)
            .finish_non_exhaustive()
    }
}

impl VideoRenderer {
    /// A renderer on `gpu`'s device. Fails if the device has no video
    /// processor (it was not created with video support).
    pub fn new(gpu: &GpuContext) -> Result<Self> {
        let device = gpu.device().clone();
        // SAFETY: COM calls on a valid device; the results are owned.
        let (context, video_device, video_context) = unsafe {
            let context = device.GetImmediateContext()?;
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            (context, video_device, video_context)
        };
        let video_context1 = video_context.cast::<ID3D11VideoContext1>().ok();
        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            video_context1,
            hdr: None,
            hdr_failed: false,
            hdr_output: None,
            processor: None,
            upload: None,
            drawing_again: false,
            scratch: None,
            copy_gpu_input: false,
            inputs: Vec::new(),
            output: None,
            aspect: None,
            rotation: Rotation::None,
            background: [0.0; 3],
            view: ViewMode::default(),
            stretch: false,
            view_pass: None,
            eye_picture: None,
        })
    }

    /// The displayed width / height ratio, as shown (after the
    /// [rotation](Self::set_rotation)); `None` (the default) uses the
    /// frame's pixel size, i.e. square pixels. Set it from the stream's
    /// display size for anamorphic video.
    pub fn set_aspect_ratio(&mut self, aspect: Option<f64>) {
        self.aspect = aspect.filter(|a| a.is_finite() && *a > 0.0);
    }

    /// Turns the picture clockwise before it is fitted into the target,
    /// e.g. for portrait video from a phone. Drawing fails if the driver's
    /// video processor cannot rotate.
    pub fn set_rotation(&mut self, rotation: Rotation) {
        self.rotation = rotation;
    }

    /// How the frames are laid out and what of them to show: one eye of a
    /// stereo picture, or what a camera sees inside a VR picture. A VR view
    /// fills the whole target, black where the picture shows nothing. The
    /// aspect ratio and rotation stay those of the whole frame.
    pub fn set_view(&mut self, view: ViewMode) {
        self.view = view;
    }

    /// Describes the HDR display that `R16G16B16A16_FLOAT` targets are
    /// shown on, to draw them as scRGB light (BT.709 primaries, linear,
    /// 1.0 = 80 cd/m², as Windows composes HDR): HDR pictures keep their
    /// light, with highlights beyond the display's peak rolled off, and SDR
    /// pictures get the display's SDR white level. With `None` (the
    /// default) every target gets SDR, HDR pictures tone mapped.
    /// [`WindowSurface`] sets this itself.
    pub fn set_hdr_output(&mut self, output: Option<HdrOutput>) {
        self.hdr_output = output;
    }

    /// Colour of the bars around the picture (and of the whole target when
    /// there is no frame), linear 0..1 RGB. Black by default.
    pub fn set_background(&mut self, rgb: [f32; 3]) {
        self.background = rgb;
    }

    /// Draws `frame` centred and scaled to fit into `target`, a texture
    /// created with `D3D11_BIND_RENDER_TARGET` in a BGRA or RGBA format on
    /// this renderer's device. With `None`, fills the target with the
    /// background colour. Does not present or wait for the GPU.
    pub fn draw(&mut self, frame: Option<&VideoFrame>, target: &ID3D11Texture2D) -> Result<()> {
        self.drawing_again = false;
        self.draw_inner(frame, target)
    }

    /// Like [`draw`](Self::draw), for the frame the previous call drew,
    /// unchanged. A host shows one frame on every display refresh until
    /// the next is due (at 144 Hz, almost five times per frame of 30 fps
    /// video); for a frame in system memory, packing and uploading a 4K
    /// picture costs two 12 MB copies on the CPU each time. This skips
    /// them and draws from the texture already uploaded.
    ///
    /// The host knows when the frame changed (e.g. the player's
    /// `frames_shown`); the renderer cannot tell reliably. If `frame` is
    /// not at the address, size and format of the uploaded one, it is
    /// uploaded as by `draw`.
    pub fn draw_again(
        &mut self,
        frame: Option<&VideoFrame>,
        target: &ID3D11Texture2D,
    ) -> Result<()> {
        self.drawing_again = true;
        let r = self.draw_inner(frame, target);
        self.drawing_again = false;
        r
    }

    fn draw_inner(&mut self, frame: Option<&VideoFrame>, target: &ID3D11Texture2D) -> Result<()> {
        let out_size = texture_size(target);
        if out_size.0 == 0 || out_size.1 == 0 {
            return Ok(());
        }
        let Some(frame) = frame.filter(|f| f.width > 0 && f.height > 0) else {
            return self.clear(target);
        };
        let input = self.input_texture(frame)?;
        let aspect = out_size.0 as f32 / out_size.1 as f32;
        let Some(rays) = self.view.rays(aspect) else {
            return self.draw_flat(frame, input, target, self.stretch);
        };
        let format = if self.hdr_output.is_some() && texture_format(target) == INTERMEDIATE_FORMAT {
            INTERMEDIATE_FORMAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        let mut pass = match self.view_pass.take() {
            Some(p) => p,
            None => ViewPass::new(&self.device, &self.context)?,
        };
        let result = self
            .draw_eye(frame, input, &mut pass, format)
            .and_then(|()| pass.run(&rays, target, out_size));
        self.view_pass = Some(pass);
        result
    }

    /// Draws the shown eye's picture at its own size for the VR pass,
    /// unless the pass still has it from the previous draw of this frame
    /// (only the camera moved).
    fn draw_eye(
        &mut self,
        frame: &VideoFrame,
        input: (ID3D11Texture2D, u32),
        pass: &mut ViewPass,
        format: DXGI_FORMAT,
    ) -> Result<()> {
        let shown = self.rotation.apply((frame.width, frame.height));
        let (_, _, width, height) = self.view.eye_rect(shown);
        let (picture, new) = pass.picture((width, height), format)?;
        let wanted = EyePicture {
            texture: input.0.clone(),
            slice: input.1,
            pts: frame.pts,
            source: self.source_rect(frame),
            rotation: self.rotation,
            hdr: self.hdr_output.filter(|_| format == INTERMEDIATE_FORMAT),
        };
        if !new && self.drawing_again && self.eye_picture.as_ref() == Some(&wanted) {
            return Ok(());
        }
        self.eye_picture = None;
        self.draw_flat(frame, input, &picture, true)?;
        pass.picture_drawn();
        self.eye_picture = Some(wanted);
        Ok(())
    }

    /// The part of the frame, as stored (before the rotation), that the
    /// view shows.
    fn source_rect(&self, frame: &VideoFrame) -> Rect {
        let (w, h) = (frame.width, frame.height);
        let (left, top, width, height) = self.view.eye_rect(self.rotation.apply((w, h)));
        let (right, bottom) = (left + width, top + height);
        let (left, top, right, bottom) = match self.rotation {
            Rotation::None => (left, top, right, bottom),
            // Turned clockwise, the frame's left edge is on top and its
            // bottom edge on the left.
            Rotation::Cw90 => (top, h - right, bottom, h - left),
            Rotation::Cw180 => (w - right, h - bottom, w - left, h - top),
            Rotation::Cw270 => (w - bottom, left, w - top, right),
        };
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Draws the shown part of `frame`, whose pixels are in `input`,
    /// without a camera: fitted into `target`, or filling it with
    /// `stretch`.
    fn draw_flat(
        &mut self,
        frame: &VideoFrame,
        (texture, slice): (ID3D11Texture2D, u32),
        target: &ID3D11Texture2D,
        stretch: bool,
    ) -> Result<()> {
        let out_size = texture_size(target);
        let key = ProcessorKey {
            input: (frame.width, frame.height),
            output: out_size,
        };
        self.ensure_processor(key)?;
        let input = if self.copy_gpu_input && frame.is_gpu() {
            let (t, s) = self.copy_to_scratch(&texture, slice)?;
            self.input_view(&t, s)?
        } else {
            match self.input_view(&texture, slice) {
                Ok(v) => v,
                // A GPU frame's texture may carry bind flags the video
                // processor rejects as input. Copy the slice on the GPU
                // into a texture it accepts, from now on.
                Err(_) if frame.is_gpu() => {
                    self.copy_gpu_input = true;
                    let (t, s) = self.copy_to_scratch(&texture, slice)?;
                    self.input_view(&t, s)?
                }
                Err(e) => return Err(e),
            }
        };
        let color = frame.color.resolve(frame.width, frame.height);
        let stream_space = stream_color_space(&color);
        // The video processor converts to scRGB and our pass finishes:
        // tone mapping HDR pictures for an SDR target, fitting any picture
        // to an HDR display for an scRGB one. Without the pass (the driver
        // cannot convert this input to scRGB), the driver maps HDR to SDR,
        // or writes scRGB into an HDR target itself.
        let scrgb_out = self
            .hdr_output
            .filter(|_| texture_format(target) == INTERMEDIATE_FORMAT);
        let tone = ToneMapper::new(&color);
        let input_format = texture_format(&texture);
        let pass = pass_outputs(tone.as_ref(), color.transfer, scrgb_out)
            .into_iter()
            .find(|o| self.hdr_ready(input_format, stream_space, o.scene));
        let vp_target = match (&pass, &mut self.hdr) {
            (Some(o), Some(hdr)) => hdr.intermediate(out_size, o.scene.format())?,
            _ => target.clone(),
        };
        let output = self.output_view(&vp_target)?;
        let Some(p) = &self.processor else {
            return Err(RenderError::Api("video processor missing".into()));
        };

        if self.rotation != Rotation::None && !p.can_rotate {
            return Err(RenderError::Api(
                "the video processor cannot rotate the picture".into(),
            ));
        }
        let shown = self.rotation.apply((frame.width, frame.height));
        let aspect = self
            .aspect
            .unwrap_or(f64::from(shown.0) / f64::from(shown.1));
        let full = Rect {
            left: 0,
            top: 0,
            right: out_size.0,
            bottom: out_size.1,
        };
        let dest = if stretch {
            full
        } else {
            fit_rect(self.view.eye_aspect(aspect), out_size).unwrap_or(full)
        };
        let src = win_rect(self.source_rect(frame));
        let (dest, full) = (win_rect(dest), win_rect(full));
        // Without ID3D11VideoContext1, the colour space bitfield
        // (D3D11_VIDEO_PROCESSOR_COLOR_SPACE): bit 0 usage (0 = playback),
        // bit 1 RGB range (0 = full 0-255), bit 2 YCbCr matrix (0 = BT.601,
        // 1 = BT.709), bits 4-5 nominal range (1 = 16-235, 2 = 0-255).
        let matrix = match ColorMatrix::from_color(&color) {
            ColorMatrix::Bt601 => 0,
            _ => 1 << 2,
        };
        let nominal = if color.range == ColorRange::Full {
            2
        } else {
            1
        };
        let stream_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: matrix | (nominal << 4),
        };
        let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        let output_space = match &pass {
            Some(o) => o.scene.space(),
            None if scrgb_out.is_some() => DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
            None => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        };
        let background = self.background_color(pass.is_some());

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: every pointer passed is to a local that outlives the call;
        // the processor, views and target belong to this renderer's device.
        // `streams` holds one input view reference in a ManuallyDrop; it is
        // released below after the Blt has returned.
        let result = unsafe {
            let vc = &self.video_context;
            vc.VideoProcessorSetStreamFrameFormat(
                &p.processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            vc.VideoProcessorSetStreamAutoProcessingMode(&p.processor, 0, false);
            if let Some(vc1) = &self.video_context1 {
                vc1.VideoProcessorSetStreamColorSpace1(&p.processor, 0, stream_space);
                vc1.VideoProcessorSetOutputColorSpace1(&p.processor, output_space);
            } else {
                vc.VideoProcessorSetStreamColorSpace(&p.processor, 0, &stream_cs);
                vc.VideoProcessorSetOutputColorSpace(&p.processor, &output_cs);
            }
            vc.VideoProcessorSetStreamSourceRect(&p.processor, 0, true, Some(&src));
            vc.VideoProcessorSetStreamDestRect(&p.processor, 0, true, Some(&dest));
            vc.VideoProcessorSetStreamRotation(
                &p.processor,
                0,
                self.rotation != Rotation::None,
                d3d11_rotation(self.rotation),
            );
            vc.VideoProcessorSetOutputTargetRect(&p.processor, true, Some(&full));
            vc.VideoProcessorSetOutputBackgroundColor(&p.processor, false, &background);
            vc.VideoProcessorBlt(&p.processor, &output, 0, &streams)
                .map_err(api("VideoProcessorBlt"))
        };
        let [mut stream] = streams;
        // SAFETY: the view was moved into the ManuallyDrop above and is
        // dropped exactly once, here.
        unsafe { std::mem::ManuallyDrop::drop(&mut stream.pInputSurface) };
        result?;
        match (pass, &mut self.hdr) {
            (Some(output), Some(hdr)) => {
                let picture = [dest.left, dest.top, dest.right, dest.bottom].map(|v| v as f32);
                hdr.run(output, picture, self.background, target)
            }
            _ => Ok(()),
        }
    }

    /// Whether pictures of this input format and colour space can go
    /// through the pass (the video processor converts them into the
    /// intermediate picture in `output` space); creates it on first use.
    fn hdr_ready(
        &mut self,
        format: DXGI_FORMAT,
        space: DXGI_COLOR_SPACE_TYPE,
        scene: Scene,
    ) -> bool {
        let key = (format, space, scene);
        if self.hdr_failed || self.video_context1.is_none() {
            return false;
        }
        let Some(p) = &mut self.processor else {
            return false;
        };
        let known = p.hdr_support.iter().find(|(k, _)| *k == key);
        let supported = match known {
            Some(&(_, ok)) => ok,
            None => {
                let ok = p
                    .enumerator
                    .cast::<ID3D11VideoProcessorEnumerator1>()
                    .ok()
                    .and_then(|e| {
                        // SAFETY: a query on a live enumerator with plain values.
                        unsafe {
                            e.CheckVideoProcessorFormatConversion(
                                format,
                                space,
                                scene.format(),
                                scene.space(),
                            )
                        }
                        .ok()
                    })
                    .is_some_and(|b| b.as_bool());
                p.hdr_support.push((key, ok));
                ok
            }
        };
        if supported && self.hdr.is_none() {
            match HdrPass::new(&self.device, &self.context) {
                Ok(h) => self.hdr = Some(h),
                Err(_) => self.hdr_failed = true,
            }
        }
        supported && self.hdr.is_some()
    }

    /// Fills `target` with the background colour.
    fn clear(&mut self, target: &ID3D11Texture2D) -> Result<()> {
        let mut rtv = None;
        // SAFETY: the target is a render-target texture on this device;
        // `rtv` is a local out-parameter.
        unsafe {
            self.device
                .CreateRenderTargetView(target, None, Some(&mut rtv))
                .map_err(api("CreateRenderTargetView"))?;
        }
        let rtv = rtv.ok_or_else(|| RenderError::Api("no render target view".into()))?;
        let mut colour = self.background;
        if let Some(o) = self
            .hdr_output
            .filter(|_| texture_format(target) == INTERMEDIATE_FORMAT)
        {
            colour = colour.map(|c| c.powf(2.2) * o.sdr_white_nits / SCRGB_NITS);
        }
        let [r, g, b] = colour;
        // SAFETY: plain call with a live view and a local colour array.
        unsafe { self.context.ClearRenderTargetView(&rtv, &[r, g, b, 1.0]) };
        Ok(())
    }

    /// The background for the video processor. Black for the HDR pass,
    /// which draws the bars itself (drivers disagree on how a background
    /// colour maps to scRGB).
    fn background_color(&self, hdr: bool) -> D3D11_VIDEO_COLOR {
        let [r, g, b] = if hdr { [0.0; 3] } else { self.background };
        D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: r,
                    G: g,
                    B: b,
                    A: 1.0,
                },
            },
        }
    }

    /// The texture and array slice holding `frame` on this device.
    fn input_texture(&mut self, frame: &VideoFrame) -> Result<(ID3D11Texture2D, u32)> {
        if let FrameData::Gpu(surface) = &frame.data
            && let Some(d3d) = surface.as_any().downcast_ref::<D3D11Surface>()
        {
            // SAFETY: plain call; returns an owned reference to the device.
            let owner = unsafe { d3d.texture().GetDevice() }.ok();
            if owner.as_ref() == Some(&self.device) {
                return Ok((d3d.texture().clone(), d3d.subresource()));
            }
        }
        // A CPU frame drawn again: its pixels are already uploaded.
        if self.drawing_again
            && let Some(upload) = &self.upload
            && upload.source.is_some()
            && upload.source == UploadedFrame::of(frame)
        {
            return Ok((upload.texture.clone(), 0));
        }
        // System memory, a foreign GPU surface, or another device: upload.
        if frame.is_gpu() {
            let cpu = frame.to_cpu().map_err(RenderError::Frame)?;
            let uploaded = self.upload_frame(&cpu);
            // The downloaded copy is dropped here, so it identifies nothing.
            if let Some(upload) = &mut self.upload {
                upload.source = None;
            }
            return uploaded;
        }
        self.upload_frame(frame)
    }

    fn upload_frame(&mut self, frame: &VideoFrame) -> Result<(ID3D11Texture2D, u32)> {
        // Planar YUV textures need even dimensions.
        let size = (
            frame.width.next_multiple_of(2),
            frame.height.next_multiple_of(2),
        );
        // Any CPU layout becomes NV12 (8-bit) or P010 (deeper), the two
        // inputs every D3D11 video processor accepts.
        let packed = to_semi_planar(frame, size).map_err(RenderError::Frame)?;
        let (format, data) = (packed.format, packed.data);
        let reuse = self
            .upload
            .as_ref()
            .is_some_and(|u| u.format == format && u.size == size);
        if !reuse {
            let dxgi = match format {
                PixelFormat::P010 => DXGI_FORMAT_P010,
                _ => DXGI_FORMAT_NV12,
            };
            self.upload = Some(Upload {
                texture: create_input_texture(&self.device, dxgi, size)?,
                format,
                size,
                source: None,
            });
        }
        let Some(upload) = &mut self.upload else {
            return Err(RenderError::Api("upload texture missing".into()));
        };
        let pitch = packed.pitch;
        // SAFETY: `data` holds `size.1` luma rows plus `size.1 / 2` chroma
        // rows of `pitch` bytes, the layout D3D11 expects for a planar
        // NV12/P010 subresource; it outlives the call, which copies it.
        unsafe {
            self.context.UpdateSubresource(
                &upload.texture,
                0,
                None,
                data.as_ptr().cast(),
                pitch as u32,
                0,
            );
        }
        upload.source = UploadedFrame::of(frame);
        // Other pixels in the same texture.
        self.eye_picture = None;
        Ok((upload.texture.clone(), 0))
    }

    /// Copies `slice` of `texture` into a single texture without bind
    /// flags (GPU-side copy, no readback).
    fn copy_to_scratch(
        &mut self,
        texture: &ID3D11Texture2D,
        slice: u32,
    ) -> Result<(ID3D11Texture2D, u32)> {
        let mut src = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: GetDesc writes into the local `src`.
        unsafe { texture.GetDesc(&mut src) };
        let fits = self.scratch.as_ref().is_some_and(|t| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: as above.
            unsafe { t.GetDesc(&mut d) };
            (d.Width, d.Height, d.Format) == (src.Width, src.Height, src.Format)
        });
        if !fits {
            self.scratch = Some(create_input_texture(
                &self.device,
                src.Format,
                (src.Width, src.Height),
            )?);
        }
        let Some(scratch) = &self.scratch else {
            return Err(RenderError::Api("scratch texture missing".into()));
        };
        // SAFETY: both textures are on this device with the same size and
        // format; `slice` is a valid subresource of the source (mip 0).
        unsafe {
            self.context
                .CopySubresourceRegion(scratch, 0, 0, 0, 0, texture, slice, None);
        }
        Ok((scratch.clone(), 0))
    }

    fn ensure_processor(&mut self, key: ProcessorKey) -> Result<()> {
        if self.processor.as_ref().is_some_and(|p| p.key == key) {
            return Ok(());
        }
        // Views are tied to the enumerator they were created with.
        self.inputs.clear();
        self.output = None;
        self.processor = None;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: key.input.0,
            InputHeight: key.input.1,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: key.output.0,
            OutputHeight: key.output.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `desc` is a valid local; results are owned COM pointers.
        let (enumerator, processor) = unsafe {
            let enumerator = self
                .video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(api("CreateVideoProcessorEnumerator"))?;
            let processor = self
                .video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(api("CreateVideoProcessor"))?;
            (enumerator, processor)
        };
        let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
        // SAFETY: `caps` is a local the call fills in.
        let can_rotate = unsafe { enumerator.GetVideoProcessorCaps(&mut caps) }.is_ok()
            && caps.FeatureCaps & (D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32) != 0;
        self.processor = Some(Processor {
            key,
            enumerator,
            processor,
            can_rotate,
            hdr_support: Vec::new(),
        });
        Ok(())
    }

    fn input_view(
        &mut self,
        texture: &ID3D11Texture2D,
        slice: u32,
    ) -> Result<ID3D11VideoProcessorInputView> {
        if let Some((_, _, v)) = self
            .inputs
            .iter()
            .find(|(t, s, _)| t == texture && *s == slice)
        {
            return Ok(v.clone());
        }
        let Some(p) = &self.processor else {
            return Err(RenderError::Api("video processor missing".into()));
        };
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: slice,
                },
            },
        };
        let mut view = None;
        // SAFETY: `desc` and `view` are locals; the texture is on this device.
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(texture, &p.enumerator, &desc, Some(&mut view))
                .map_err(api("CreateVideoProcessorInputView"))?;
        }
        let view = view.ok_or_else(|| RenderError::Api("no input view".into()))?;
        if self.inputs.len() >= VIEW_CACHE {
            self.inputs.remove(0);
        }
        self.inputs.push((texture.clone(), slice, view.clone()));
        Ok(view)
    }

    fn output_view(&mut self, target: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView> {
        if let Some((t, v)) = &self.output
            && t == target
        {
            return Ok(v.clone());
        }
        let Some(p) = &self.processor else {
            return Err(RenderError::Api("video processor missing".into()));
        };
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: `desc` and `view` are locals; the target is on this device.
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(target, &p.enumerator, &desc, Some(&mut view))
                .map_err(api("CreateVideoProcessorOutputView"))?;
        }
        let view = view.ok_or_else(|| RenderError::Api("no output view".into()))?;
        self.output = Some((target.clone(), view.clone()));
        Ok(view)
    }

    /// Drops cached views of `target`-like resources, e.g. before a swap
    /// chain resizes its buffers (which requires all references released).
    fn release_output(&mut self) {
        self.output = None;
        if let Some(h) = &mut self.hdr {
            h.release_target();
        }
        if let Some(v) = &mut self.view_pass {
            v.release_target();
        }
    }
}

/// An HDR display, as [`VideoRenderer::set_hdr_output`] needs it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrOutput {
    /// The brightest light the display shows, cd/m² (its `MaxLuminance`).
    pub peak_nits: f32,
    /// The light Windows shows SDR white at on this display, cd/m² (the
    /// "SDR content brightness" setting).
    pub sdr_white_nits: f32,
}

/// The ways the pass can handle a picture, best first: `tone` is its
/// tone mapper (HDR pictures), `scrgb` the HDR display of an scRGB target.
/// Empty when no pass is needed (an SDR picture for an SDR target).
fn pass_outputs(
    tone: Option<&ToneMapper>,
    transfer: TransferFunction,
    scrgb: Option<HdrOutput>,
) -> Vec<PassOutput> {
    let sdr_white = scrgb.map(|o| o.sdr_white_nits);
    match tone {
        Some(t) => {
            let curve = scrgb.map_or(t.eetf(), |o| t.eetf_for(o.peak_nits));
            let pass = |scene| PassOutput {
                curve,
                scene,
                scene_nits: SCRGB_NITS,
                sdr_white,
            };
            // PQ is decoded in the shader when the driver can hand it over
            // undecoded; HLG has no RGB colour space in DXGI.
            if transfer == TransferFunction::Pq {
                vec![pass(Scene::Pq), pass(Scene::Linear)]
            } else {
                vec![pass(Scene::Linear)]
            }
        }
        None => scrgb
            .map(|o| PassOutput {
                curve: Eetf {
                    source_peak_pq: 1.0,
                    max_lum: 1.0,
                    knee_start: 1.0,
                },
                scene: Scene::Gamma,
                scene_nits: o.sdr_white_nits,
                sdr_white,
            })
            .into_iter()
            .collect(),
    }
}

fn create_input_texture(
    device: &ID3D11Device,
    format: DXGI_FORMAT,
    size: (u32, u32),
) -> Result<ID3D11Texture2D> {
    // No bind flags: some drivers (seen on AMD) refuse a video processor
    // input view on a texture bound as a shader resource. DECODER is the
    // fallback for drivers that insist on a binding.
    let mut last = None;
    for bind in [D3D11_BIND_FLAG(0), D3D11_BIND_DECODER] {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` and `texture` are locals; no initial data.
        match unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
            Ok(()) => {
                if let Some(t) = texture {
                    return Ok(t);
                }
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(
        || RenderError::Api("CreateTexture2D returned nothing".into()),
        RenderError::from,
    ))
}

fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc writes into the local `desc`.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

fn win_rect(r: Rect) -> RECT {
    let i = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    RECT {
        left: i(r.left),
        top: i(r.top),
        right: i(r.right),
        bottom: i(r.bottom),
    }
}

/// A window's swap chain plus a renderer that draws into it.
///
/// On a display with Windows HDR on, the swap chain is scRGB
/// (`R16G16B16A16_FLOAT`, linear BT.709) and HDR video is shown as HDR,
/// limited only by the display's peak; SDR video keeps the brightness
/// Windows gives SDR content. It follows the window: the display is
/// checked every second while rendering, so moving the window to another
/// display or switching HDR in Windows settings switches the swap chain.
pub struct WindowSurface {
    renderer: VideoRenderer,
    swapchain: IDXGISwapChain1,
    size: (u32, u32),
    /// HDR output allowed ([`set_hdr`](Self::set_hdr)).
    hdr_allowed: bool,
    /// The HDR display the swap chain is scRGB for, if any.
    hdr: Option<HdrOutput>,
    /// When the display was last looked at.
    checked: Option<Instant>,
}

impl std::fmt::Debug for WindowSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowSurface")
            .field("size", &self.size)
            .field("renderer", &self.renderer)
            .finish_non_exhaustive()
    }
}

impl WindowSurface {
    /// Creates a flip-model swap chain for `window` (a Win32 window) with
    /// back buffers of `width` x `height` pixels.
    pub fn new(
        gpu: &GpuContext,
        window: &impl HasWindowHandle,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let handle = window
            .window_handle()
            .map_err(|e| RenderError::Window(e.to_string()))?;
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return Err(RenderError::Window("not a Win32 window".into()));
        };
        let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
        let renderer = VideoRenderer::new(gpu)?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        // SAFETY: COM calls on owned pointers; `hwnd` is the live window the
        // caller borrowed for this call (a swap chain may outlive the borrow,
        // as long as the window exists, which the caller guarantees by
        // dropping the surface before destroying the window).
        let swapchain = unsafe {
            let dxgi: IDXGIDevice = renderer.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let swapchain =
                factory.CreateSwapChainForHwnd(&renderer.device, hwnd, &desc, None, None)?;
            // Alt+Enter fullscreen is the application's business.
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            swapchain
        };
        Ok(Self {
            renderer,
            swapchain,
            size: (desc.Width, desc.Height),
            hdr_allowed: true,
            hdr: None,
            checked: None,
        })
    }

    pub fn renderer_mut(&mut self) -> &mut VideoRenderer {
        &mut self.renderer
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Allows HDR output on HDR displays (the default) or keeps the swap
    /// chain SDR, with HDR video tone mapped. Takes effect at the next
    /// [`render`](Self::render).
    pub fn set_hdr(&mut self, allowed: bool) {
        if allowed != self.hdr_allowed {
            self.hdr_allowed = allowed;
            self.checked = None;
        }
    }

    /// The HDR display the swap chain currently outputs scRGB for; `None`
    /// while it is SDR.
    pub fn hdr_output(&self) -> Option<HdrOutput> {
        self.hdr
    }

    /// Resizes the back buffers (call on window resize). A zero size, as
    /// when minimised, is ignored.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || (width, height) == self.size {
            return Ok(());
        }
        // ResizeBuffers fails while anything references a back buffer.
        self.renderer.release_output();
        // SAFETY: no outstanding back-buffer references (released above).
        unsafe {
            self.swapchain.ResizeBuffers(
                0,
                width,
                height,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
        }
        self.size = (width, height);
        Ok(())
    }

    /// Draws `frame` (or the background with `None`) and presents it,
    /// waiting for vertical sync when `vsync` is set.
    pub fn render(&mut self, frame: Option<&VideoFrame>, vsync: bool) -> Result<()> {
        self.present(frame, vsync, false)
    }

    /// Like [`render`](Self::render), for the frame the previous call
    /// showed, unchanged: a frame in system memory is not uploaded again
    /// (see [`VideoRenderer::draw_again`]).
    pub fn render_again(&mut self, frame: Option<&VideoFrame>, vsync: bool) -> Result<()> {
        self.present(frame, vsync, true)
    }

    fn present(&mut self, frame: Option<&VideoFrame>, vsync: bool, again: bool) -> Result<()> {
        self.follow_display()?;
        // SAFETY: GetBuffer returns an owned reference to the back buffer.
        let back: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0)? };
        if again {
            self.renderer.draw_again(frame, &back)?;
        } else {
            self.renderer.draw(frame, &back)?;
        }
        drop(back);
        // SAFETY: plain call on an owned swap chain.
        unsafe {
            self.swapchain
                .Present(u32::from(vsync), DXGI_PRESENT(0))
                .ok()?;
        }
        Ok(())
    }
}

impl WindowSurface {
    /// Switches the swap chain between SDR and scRGB when the display
    /// under the window changes; at most once a second.
    fn follow_display(&mut self) -> Result<()> {
        if self
            .checked
            .is_some_and(|t| t.elapsed() < DISPLAY_CHECK_INTERVAL)
        {
            return Ok(());
        }
        self.checked = Some(Instant::now());
        let wanted = if self.hdr_allowed {
            match self.display_hdr() {
                Some(display) => display,
                // The window is on no display (minimised, off screen).
                None => return Ok(()),
            }
        } else {
            None
        };
        if wanted.is_some() != self.hdr.is_some() {
            let (format, space) = if wanted.is_some() {
                (INTERMEDIATE_FORMAT, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)
            } else {
                (
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                )
            };
            self.renderer.release_output();
            // SAFETY: no outstanding back-buffer references (released
            // above); the colour space call takes a plain value.
            unsafe {
                self.swapchain.ResizeBuffers(
                    0,
                    self.size.0,
                    self.size.1,
                    format,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                let chain: IDXGISwapChain3 = self.swapchain.cast()?;
                let support = chain.CheckColorSpaceSupport(space).unwrap_or(0);
                if support & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 != 0 {
                    chain.SetColorSpace1(space)?;
                } else if wanted.is_some() {
                    // Cannot present scRGB after all: back to SDR.
                    self.swapchain.ResizeBuffers(
                        0,
                        self.size.0,
                        self.size.1,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )?;
                    self.hdr_allowed = false;
                    self.hdr = None;
                    self.renderer.set_hdr_output(None);
                    return Ok(());
                }
            }
        }
        self.hdr = wanted;
        self.renderer.set_hdr_output(wanted);
        Ok(())
    }

    /// The display the window is on: `Some(None)` for an SDR display (or
    /// one whose description is unavailable), `None` when the window is on
    /// no display.
    fn display_hdr(&self) -> Option<Option<HdrOutput>> {
        // SAFETY: plain COM calls returning owned values.
        let output = unsafe { self.swapchain.GetContainingOutput() }.ok()?;
        let Ok(output) = output.cast::<IDXGIOutput6>() else {
            return Some(None);
        };
        // SAFETY: as above.
        let Ok(desc) = (unsafe { output.GetDesc1() }) else {
            return Some(None);
        };
        if desc.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            return Some(None);
        }
        let white = sdr_white_level(&desc.DeviceName).unwrap_or(SDR_WHITE_NITS);
        let peak = if desc.MaxLuminance > 0.0 {
            desc.MaxLuminance
        } else {
            DEFAULT_HDR_PEAK_NITS
        };
        Some(Some(HdrOutput {
            peak_nits: peak.max(white),
            sdr_white_nits: white,
        }))
    }
}

/// How often a [`WindowSurface`] looks at the display under the window.
const DISPLAY_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The SDR white level Windows uses on the display whose GDI name is
/// `device` (`\.DISPLAY1`), cd/m².
fn sdr_white_level(device: &[u16; 32]) -> Option<f32> {
    let (mut paths, mut modes) = (0u32, 0u32);
    // SAFETY: the counts are locals the call writes.
    unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) }
        .ok()
        .ok()?;
    let mut path_info = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
    let mut mode_info = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
    // SAFETY: the arrays hold as many elements as the counts say; the call
    // writes at most that many and updates the counts.
    unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_info.as_mut_ptr(),
            &mut modes,
            mode_info.as_mut_ptr(),
            None,
        )
    }
    .ok()
    .ok()?;
    path_info.truncate(paths as usize);
    let name_len = device.iter().position(|&c| c == 0).unwrap_or(device.len());
    for path in &path_info {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0; 32],
        };
        // SAFETY: the header starts a live struct of the size it states.
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != 0 {
            continue;
        }
        let name = &source.viewGdiDeviceName;
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        if name[..len] != device[..name_len] {
            continue;
        }
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            SDRWhiteLevel: 0,
        };
        // SAFETY: as above.
        if unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } != 0 {
            return None;
        }
        // In thousandths of 80 cd/m².
        return Some(white.SDRWhiteLevel as f32 / 1000.0 * SCRGB_NITS).filter(|&w| w > 0.0);
    }
    None
}

/// Converts frames to BGRA pixels in system memory with the GPU: the video
/// processor scales and converts into an offscreen texture, which is then
/// read back. For hosts that draw images rather than textures.
#[derive(Debug)]
pub struct FrameConverter {
    gpu: GpuContext,
    renderer: VideoRenderer,
    target: Option<OffscreenTarget>,
}

impl FrameConverter {
    pub fn new(gpu: &GpuContext) -> Result<Self> {
        Ok(Self {
            gpu: gpu.clone(),
            // The target has the picture's aspect; let the picture fill it.
            renderer: VideoRenderer {
                stretch: true,
                ..VideoRenderer::new(gpu)?
            },
            target: None,
        })
    }

    /// What to show of the frames (see [`VideoRenderer::set_view`]).
    pub fn set_view(&mut self, view: ViewMode) {
        self.renderer.set_view(view);
    }

    /// `frame` turned by `rotation` and scaled to exactly `width` x `height`
    /// (the size as shown: pass one with the display aspect ratio, e.g.
    /// from [`crate::output_size`]; for a view, one that suits it), as rows
    /// of `width * 4` BGRA bytes. Waits for the GPU.
    pub fn convert(
        &mut self,
        frame: &VideoFrame,
        rotation: Rotation,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>> {
        self.convert_inner(frame, rotation, (width, height), false)
    }

    /// Like [`convert`](Self::convert), for the frame the previous call
    /// converted, unchanged, at another size or after
    /// [`set_view`](Self::set_view): skips what was done already (see
    /// [`VideoRenderer::draw_again`]).
    pub fn convert_again(
        &mut self,
        frame: &VideoFrame,
        rotation: Rotation,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>> {
        self.convert_inner(frame, rotation, (width, height), true)
    }

    fn convert_inner(
        &mut self,
        frame: &VideoFrame,
        rotation: Rotation,
        (width, height): (u32, u32),
        again: bool,
    ) -> Result<Vec<u8>> {
        if width == 0 || height == 0 {
            return Err(RenderError::Frame("zero output size".into()));
        }
        if self
            .target
            .as_ref()
            .is_none_or(|t| t.size() != (width, height))
        {
            self.target = Some(OffscreenTarget::new(&self.gpu, width, height)?);
        }
        let Some(target) = &self.target else {
            return Err(RenderError::Api("offscreen target missing".into()));
        };
        self.renderer.set_rotation(rotation);
        if again {
            self.renderer.draw_again(Some(frame), target.texture())?;
        } else {
            self.renderer.draw(Some(frame), target.texture())?;
        }
        target.read_bgra()
    }
}

/// A render-target texture that can be read back to system memory: BGRA
/// ([`new`](Self::new)) or scRGB ([`new_scrgb`](Self::new_scrgb)).
pub struct OffscreenTarget {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    size: (u32, u32),
}

impl std::fmt::Debug for OffscreenTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OffscreenTarget")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl OffscreenTarget {
    pub fn new(gpu: &GpuContext, width: u32, height: u32) -> Result<Self> {
        Self::with_format(gpu, width, height, DXGI_FORMAT_B8G8R8A8_UNORM)
    }

    /// An scRGB (`R16G16B16A16_FLOAT`) target, drawn as for an HDR display
    /// once the renderer has [`set_hdr_output`](VideoRenderer::set_hdr_output);
    /// read it with [`read_scrgb`](Self::read_scrgb).
    pub fn new_scrgb(gpu: &GpuContext, width: u32, height: u32) -> Result<Self> {
        Self::with_format(gpu, width, height, INTERMEDIATE_FORMAT)
    }

    fn with_format(gpu: &GpuContext, width: u32, height: u32, format: DXGI_FORMAT) -> Result<Self> {
        let device = gpu.device();
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        let mut staging = None;
        // SAFETY: descriptors and out-pointers are locals; no initial data.
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
        }
        let missing = || RenderError::Api("CreateTexture2D returned nothing".into());
        // SAFETY: plain call on a valid device.
        let context = unsafe { device.GetImmediateContext()? };
        Ok(Self {
            context,
            texture: texture.ok_or_else(missing)?,
            staging: staging.ok_or_else(missing)?,
            size: (desc.Width, desc.Height),
        })
    }

    /// The render target, to pass to [`VideoRenderer::draw`] or to share
    /// with a compositor.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Copies a BGRA texture to system memory: `height` rows of
    /// `width * 4` bytes, B, G, R, A order. Waits for the GPU.
    pub fn read_bgra(&self) -> Result<Vec<u8>> {
        if texture_format(&self.texture) != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(RenderError::Api("not a BGRA target".into()));
        }
        self.read_bytes(4)
    }

    /// Copies an scRGB texture to system memory: R, G, B, A per pixel,
    /// row by row (1.0 = 80 cd/m²). Waits for the GPU.
    pub fn read_scrgb(&self) -> Result<Vec<[f32; 4]>> {
        if texture_format(&self.texture) != INTERMEDIATE_FORMAT {
            return Err(RenderError::Api("not an scRGB target".into()));
        }
        Ok(self
            .read_bytes(8)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|p| {
                let h = |i: usize| f16_to_f32(u16::from_le_bytes([p[i], p[i + 1]]));
                [h(0), h(2), h(4), h(6)]
            })
            .collect())
    }

    /// The texture's rows, `pixel` bytes per pixel.
    fn read_bytes(&self, pixel: usize) -> Result<Vec<u8>> {
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let mut out = Vec::with_capacity(w * h * pixel);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the staging texture is CPU-readable and mapped for the
        // duration of the copy; Map guarantees `RowPitch * height` readable
        // bytes at `pData`, and each row read is `w * pixel <= RowPitch`
        // bytes.
        unsafe {
            self.context.CopyResource(&self.staging, &self.texture);
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let base = mapped.pData.cast::<u8>().cast_const();
            for row in 0..h {
                let src =
                    std::slice::from_raw_parts(base.add(row * mapped.RowPitch as usize), w * pixel);
                out.extend_from_slice(src);
            }
            self.context.Unmap(&self.staging, 0);
        }
        Ok(out)
    }
}

/// An IEEE half-precision value as `f32`.
fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((h >> 10) & 0x1f);
    let mantissa = f32::from(h & 0x3ff);
    sign * match exponent {
        0 => mantissa * 2f32.powi(-24),
        31 if mantissa == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        e => (1.0 + mantissa / 1024.0) * 2f32.powi(e - 15),
    }
}

/// The DXGI colour space of a resolved colour description.
fn stream_color_space(c: &ColorInfo) -> DXGI_COLOR_SPACE_TYPE {
    let full = c.range == ColorRange::Full;
    match (c.transfer, c.matrix) {
        // DXGI has no full-range PQ YCbCr space.
        (TransferFunction::Pq, _) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
        (TransferFunction::Hlg, _) if full => DXGI_COLOR_SPACE_YCBCR_FULL_GHLG_TOPLEFT_P2020,
        (TransferFunction::Hlg, _) => DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020,
        (_, MatrixCoefficients::Bt2020Ncl) if full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
        (_, MatrixCoefficients::Bt2020Ncl) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020,
        (_, MatrixCoefficients::Bt601) if full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        (_, MatrixCoefficients::Bt601) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
        _ if full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        _ => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    }
}

fn texture_format(texture: &ID3D11Texture2D) -> DXGI_FORMAT {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc writes into the local `desc`.
    unsafe { texture.GetDesc(&mut desc) };
    desc.Format
}
