//! Media Foundation video decoding.
//!
//! # How a Media Foundation decoder is driven
//!
//! A decoder in MF is a *transform* (`IMFTransform`, "MFT"): compressed
//! samples go in with `ProcessInput`, decoded samples come out of
//! `ProcessOutput`. The transform is synchronous: it returns
//! `MF_E_NOTACCEPTING` when its input queue is full (the sample waits until
//! output has been pulled) and `MF_E_TRANSFORM_NEED_MORE_INPUT` when it has nothing to give.
//! `MF_E_TRANSFORM_STREAM_CHANGE` means the output format changed (e.g. the
//! real coded size became known) and must be negotiated again.
//!
//! Hardware acceleration is not a different decoder: the same Microsoft
//! decoder uses DXVA (the GPU's fixed-function decode block) when it is given
//! a D3D11 device through `MFT_MESSAGE_SET_D3D_MANAGER`. Its output samples
//! then wrap D3D11 textures instead of system memory.
//!
//! # Threading and COM
//!
//! MF objects are COM objects, so every thread that touches them must be in
//! a COM apartment. The engine never initialises COM on a thread: decoders
//! open on the application's thread (`Player::open`), which may be a UI
//! thread that has to become single-threaded later (`OleInitialize`, for
//! drag and drop, fails with `RPC_E_CHANGED_MODE` on a thread that joined
//! the multithreaded apartment). Instead [`ensure_com`] keeps the process's
//! multithreaded apartment (MTA) alive with `CoIncrementMTAUsage`: a thread
//! that has not initialised COM is then an implicit member of it, and a
//! thread that has (STA or MTA) keeps its own choice; the Microsoft
//! decoders work in either. The Microsoft H.264/HEVC decoders are
//! free-threaded but not re-entrant; `&mut self` on every decoder method
//! guarantees exclusive use, which is what makes the `Send` implementation
//! below sound.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use engine_codec::bitstream::AnnexBConverter;
use engine_codec::h264::SequenceParameters;
use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, VideoDecoder,
};
use engine_core::{Rational, rescale};
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{
    ColorInfo, ColorPrimaries, ColorRange, FrameData, MatrixCoefficients, PixelFormat, Plane,
    TransferFunction, VideoFrame,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage, CoTaskMemFree,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::d3d::{D3D11Surface, GpuContext, TexturePool};

/// 100-nanosecond units, the MF time base.
const HNS: Rational = match Rational::new(1, 10_000_000) {
    Some(r) => r,
    None => Rational::NANOSECOND,
};

/// A Media Foundation decoder backend, with or without D3D11 acceleration.
#[derive(Debug, Clone)]
pub(crate) struct MfBackend {
    hardware: bool,
    /// Shared device: decode into it and hand out GPU frames (zero-copy).
    /// `None`: each hardware decoder creates its own device and frames are
    /// read back into system memory.
    gpu: Option<GpuContext>,
}

impl MfBackend {
    pub(crate) const HARDWARE: Self = Self {
        hardware: true,
        gpu: None,
    };
    pub(crate) const SOFTWARE: Self = Self {
        hardware: false,
        gpu: None,
    };

    pub(crate) fn with_gpu(gpu: GpuContext) -> Self {
        Self {
            hardware: true,
            gpu: Some(gpu),
        }
    }
}

impl DecoderBackend for MfBackend {
    fn name(&self) -> &'static str {
        if self.hardware {
            "media-foundation-d3d11"
        } else {
            "media-foundation"
        }
    }

    fn kind(&self) -> BackendKind {
        if self.hardware {
            BackendKind::Hardware
        } else {
            BackendKind::Software
        }
    }

    fn supports(&self, codec: &CodecId) -> bool {
        subtype_of(codec).is_some()
    }

    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        let device = if self.hardware {
            match &self.gpu {
                Some(ctx) => Device::Shared(ctx.clone()),
                None => Device::Own,
            }
        } else {
            Device::None
        };
        Ok(Box::new(MfVideoDecoder::open(
            stream,
            device,
            options,
            self.name(),
        )?))
    }
}

/// Makes COM usable on this thread without changing its apartment.
///
/// The first call creates the process's multithreaded apartment and keeps
/// it for the rest of the process (`CoIncrementMTAUsage`), so threads that
/// have not initialised COM use it implicitly. A thread that has
/// initialised COM keeps its apartment: the engine never calls
/// `CoInitializeEx` on a thread it does not own, and needs it on none of
/// its own.
fn ensure_com() {
    static MTA: OnceLock<()> = OnceLock::new();
    MTA.get_or_init(|| {
        // SAFETY: CoIncrementMTAUsage has no memory-safety preconditions
        // and leaves the calling thread's apartment alone. The cookie is
        // never given to CoDecrementMTAUsage: the MTA lives as long as
        // Media Foundation (see `start_media_foundation`). On failure (out
        // of memory) a thread without COM gets CO_E_NOTINITIALIZED from the
        // calls that follow, which surface as decoder errors.
        let _ = unsafe { CoIncrementMTAUsage() };
    });
}

/// Starts Media Foundation for the rest of the process, once.
///
/// It is never shut down: `MFShutdown` (when the last user's reference
/// goes) throws away the platform's decoder registry cache, and the next
/// `MFTEnumEx` then reads it from the registry again, about 20 ms for
/// H.264 on every open.
fn start_media_foundation() -> windows::core::Result<()> {
    static STARTED: Mutex<bool> = Mutex::new(false);
    let mut started = STARTED.lock().unwrap_or_else(PoisonError::into_inner);
    if !*started {
        // SAFETY: MFStartup has no preconditions beyond COM being usable
        // on this thread (`ensure_com`, which every caller runs first).
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
        *started = true;
    }
    Ok(())
}

/// Starts Media Foundation ahead of the first decoder. Leaves the calling
/// thread's COM apartment alone.
pub(crate) fn prewarm() -> windows::core::Result<()> {
    ensure_com();
    start_media_foundation()
}

/// Which D3D11 device a decoder uses.
enum Device {
    /// Software decoding.
    None,
    /// The process-wide device ([`GpuContext::shared`]), but frames are
    /// read back to system memory.
    Own,
    /// The application's device; frames stay on the GPU.
    Shared(GpuContext),
}

/// Where the decoder's output lives and how it is laid out.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OutputLayout {
    format: PixelFormat,
    /// Coded (allocated) height in rows; the chroma plane starts after it.
    coded_height: u32,
    /// Visible size.
    width: u32,
    height: u32,
    /// Row pitch to assume for buffers that are not `IMF2DBuffer`.
    default_stride: Option<u32>,
    /// What the decoder reports about colours (from the bitstream).
    color: ColorInfo,
}

struct MfVideoDecoder {
    // Field order is drop order: the transform must be released before the
    // device it renders into.
    transform: IMFTransform,
    /// `None` for a decoder created directly (see `find_decoder`).
    activate: Option<IMFActivate>,
    _gpu: Option<GpuContext>,
    /// Hand out D3D11 textures (copied into this pool) instead of copying
    /// to system memory.
    gpu_pool: Option<TexturePool>,

    backend: &'static str,
    converter: AnnexBConverter,
    time_base: Rational,
    output: Option<OutputLayout>,
    /// Input samples the decoder has refused so far (see `feed`).
    pending: VecDeque<IMFSample>,
    scratch: Vec<u8>,
    /// The output sample of a decoder that wants samples from us (the
    /// software decoders), kept for the next `ProcessOutput`. A 4K NV12
    /// buffer is 12 MB; allocating one per call costs page faults on every
    /// frame and on every call that finds no frame ready.
    spare_output: Option<IMFSample>,
    /// `send_eof` was called: no more packets.
    draining: bool,
    /// The drain command went to the decoder (after the last pending sample).
    drain_sent: bool,
    /// Visible size declared by the container, used when MF reports none.
    container_size: (u32, u32),
}

// SAFETY: the decoder exclusively owns its COM objects (none are shared or
// handed out), every method takes `&mut self`, and every entry point joins
// COM first (`ensure_com`). The Microsoft decoder MFTs and D3D11 devices are
// free-threaded, so moving them to another thread between calls is allowed.
unsafe impl Send for MfVideoDecoder {}

impl std::fmt::Debug for MfVideoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MfVideoDecoder")
            .field("backend", &self.backend)
            .field("output", &self.output)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

fn mf_err(backend: &'static str, context: &str, e: &windows::core::Error) -> DecodeError {
    DecodeError::Backend {
        backend,
        message: format!("{context}: {e}"),
    }
}

impl MfVideoDecoder {
    fn open(
        stream: &StreamInfo,
        device: Device,
        options: &DecoderOptions,
        backend: &'static str,
    ) -> Result<Self> {
        ensure_com();
        let codec = &stream.codec.codec;
        let Some(subtype) = subtype_of(codec) else {
            return Err(DecodeError::Unsupported(format!(
                "{codec} via Media Foundation"
            )));
        };
        let extra = stream.codec.extra_data.as_deref();
        let converter = match codec {
            CodecId::H264 => {
                check_h264_profile(extra)?;
                if !matches!(device, Device::None) {
                    check_h264_hardware_limits(extra)?;
                }
                AnnexBConverter::from_extra_data(extra, false)?
            }
            CodecId::Hevc => AnnexBConverter::from_extra_data(extra, true)?,
            // VP8, VP9 and AV1 samples go to the decoder as stored: whole
            // frames (VP8/VP9, superframes included) or temporal units of
            // size-delimited OBUs (AV1), as both MP4 and Matroska store them.
            _ => AnnexBConverter::passthrough(),
        };
        let video =
            stream.codec.video().copied().ok_or_else(|| {
                DecodeError::InvalidData("video stream without dimensions".into())
            })?;

        start_media_foundation().map_err(|e| mf_err(backend, "MFStartup", &e))?;
        let (transform, activate) = find_decoder(subtype, codec, backend)?;

        let (gpu, gpu_output) = match device {
            Device::None => (None, false),
            Device::Own => {
                let ctx = GpuContext::shared()
                    .map_err(|e| mf_err(backend, "D3D11 device (no GPU video support?)", &e))?;
                (Some(ctx), false)
            }
            Device::Shared(ctx) => (Some(ctx), true),
        };
        let gpu_pool = match (&gpu, gpu_output) {
            (Some(ctx), true) => Some(
                TexturePool::new(ctx.device()).map_err(|e| mf_err(backend, "texture pool", &e))?,
            ),
            _ => None,
        };
        if let Some(ctx) = &gpu {
            attach_device(&transform, ctx.manager(), backend)?;
        } else if let Some(threads) = options.threads {
            // Only the software decoder uses worker threads; with a device
            // the GPU does the work.
            set_worker_threads(&transform, threads.get());
        }

        let mut decoder = Self {
            transform,
            activate,
            _gpu: gpu,
            gpu_pool,
            backend,
            converter,
            time_base: stream.time_base,
            output: None,
            pending: VecDeque::new(),
            scratch: Vec::new(),
            spare_output: None,
            draining: false,
            drain_sent: false,
            container_size: (video.width, video.height),
        };
        decoder.set_input_type(subtype, video.width, video.height, stream.frame_rate)?;
        decoder.negotiate_output()?;
        // SAFETY: plain messages without pointer parameters.
        unsafe {
            decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .and_then(|()| {
                    decoder
                        .transform
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                })
        }
        .map_err(|e| mf_err(backend, "start streaming", &e))?;
        Ok(decoder)
    }

    fn set_input_type(
        &mut self,
        subtype: GUID,
        width: u32,
        height: u32,
        frame_rate: Option<Rational>,
    ) -> Result<()> {
        let backend = self.backend;
        let transform = &self.transform;
        let build = || -> windows::core::Result<()> {
            // SAFETY: all calls pass valid GUID references and owned COM pointers.
            unsafe {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                if width > 0 && height > 0 {
                    t.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        (u64::from(width) << 32) | u64::from(height),
                    )?;
                }
                if let Some(r) = frame_rate
                    && let (Ok(n), Ok(d)) = (u32::try_from(r.num()), u32::try_from(r.den()))
                {
                    t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(n) << 32) | u64::from(d))?;
                }
                t.SetUINT32(
                    &MF_MT_INTERLACE_MODE,
                    MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32,
                )?;
                transform.SetInputType(0, &t, 0)
            }
        };
        build().map_err(|e| {
            mf_err(
                backend,
                "SetInputType (codec or profile not supported?)",
                &e,
            )
        })
    }

    /// Picks NV12 (8-bit) or P010 (10-bit), in the decoder's order of preference.
    fn negotiate_output(&mut self) -> Result<()> {
        let backend = self.backend;
        for index in 0.. {
            // SAFETY: valid stream id 0; the returned type is an owned COM pointer.
            let t = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(t) => t,
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                Err(e) => return Err(mf_err(backend, "GetOutputAvailableType", &e)),
            };
            // SAFETY: reads attributes of an owned media type.
            let subtype = unsafe { t.GetGUID(&MF_MT_SUBTYPE) }
                .map_err(|e| mf_err(backend, "output subtype", &e))?;
            let format = if subtype == MFVideoFormat_NV12 {
                PixelFormat::Nv12
            } else if subtype == MFVideoFormat_P010 {
                PixelFormat::P010
            } else {
                continue;
            };
            // SAFETY: `t` is a type the transform just offered for stream 0.
            unsafe { self.transform.SetOutputType(0, &t, 0) }
                .map_err(|e| mf_err(backend, "SetOutputType", &e))?;
            self.output = Some(self.describe_output(&t, format));
            return Ok(());
        }
        Err(DecodeError::Unsupported(format!(
            "{backend}: decoder offers neither NV12 nor P010 output"
        )))
    }

    fn describe_output(&self, t: &IMFMediaType, format: PixelFormat) -> OutputLayout {
        // SAFETY: attribute reads on an owned media type; the aperture blob
        // is read into a correctly sized, properly aligned MFVideoArea.
        unsafe {
            let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let (coded_w, coded_h) = ((size >> 32) as u32, size as u32);
            let mut area = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut(
                (&raw mut area).cast::<u8>(),
                std::mem::size_of::<MFVideoArea>(),
            );
            let aperture = t
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
                .ok()
                .map(|()| (area.Area.cx as u32, area.Area.cy as u32))
                .filter(|&(w, h)| w > 0 && h > 0);
            let (width, height) = aperture.unwrap_or(if self.container_size.0 > 0 {
                self.container_size
            } else {
                (coded_w, coded_h)
            });
            OutputLayout {
                format,
                coded_height: coded_h.max(height),
                width: width.min(coded_w.max(width)),
                height,
                default_stride: t.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok(),
                color: media_type_color(t),
            }
        }
    }

    /// Wraps converted bytes in an MF sample with timing and keyframe flags.
    fn make_sample(&self, packet: &Packet) -> Result<IMFSample> {
        let backend = self.backend;
        let len = u32::try_from(self.scratch.len())
            .map_err(|_| DecodeError::InvalidData("packet larger than 4 GiB".into()))?;
        let scratch = &self.scratch;
        let build = || -> windows::core::Result<IMFSample> {
            // SAFETY: the buffer is locked for exactly `len` bytes, which we copy
            // from `scratch` (also `len` bytes) before unlocking.
            unsafe {
                let buffer = MFCreateMemoryBuffer(len)?;
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(scratch.as_ptr(), ptr, scratch.len());
                buffer.Unlock()?;
                buffer.SetCurrentLength(len)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                if let Some(pts) = packet.pts.or(packet.dts) {
                    sample.SetSampleTime(rescale(pts, packet.time_base, HNS))?;
                }
                if let Some(d) = packet.duration {
                    sample.SetSampleDuration(rescale(d, packet.time_base, HNS))?;
                }
                if packet.is_keyframe {
                    sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
                }
                Ok(sample)
            }
        };
        build().map_err(|e| mf_err(backend, "create input sample", &e))
    }

    /// Hands pending input samples to the decoder until it refuses one
    /// (`MF_E_NOTACCEPTING`: its queue is full until output is taken), then,
    /// after end of stream, the drain command. Returns whether anything
    /// went in.
    ///
    /// Refused samples wait here rather than making us pull output to make
    /// room: frames pulled early would have to be kept somewhere, and GPU
    /// frames hold the decoder's pooled textures. With all of them held,
    /// the Microsoft decoders block inside `ProcessOutput` instead of
    /// reporting an empty pool, and decoding deadlocks.
    fn feed(&mut self) -> Result<bool> {
        let mut fed = false;
        while let Some(sample) = self.pending.front() {
            // SAFETY: `sample` is a valid owned sample for input stream 0.
            match unsafe { self.transform.ProcessInput(0, sample, 0) } {
                Ok(()) => {
                    self.pending.pop_front();
                    fed = true;
                }
                Err(e) if e.code() == MF_E_NOTACCEPTING => return Ok(fed),
                Err(e) => {
                    // A bad sample is dropped so it does not block the rest.
                    self.pending.pop_front();
                    return Err(mf_err(self.backend, "ProcessInput", &e));
                }
            }
        }
        if self.draining && !self.drain_sent {
            self.drain_sent = true;
            // SAFETY: plain messages without pointer parameters.
            unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                    .and_then(|()| self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))
            }
            .map_err(|e| mf_err(self.backend, "drain", &e))?;
            fed = true;
        }
        Ok(fed)
    }

    /// Runs `ProcessOutput` until it yields a frame or needs more input.
    fn pull(&mut self) -> Result<Option<VideoFrame>> {
        let backend = self.backend;
        loop {
            // SAFETY: GetOutputStreamInfo has no preconditions for stream 0.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                .map_err(|e| mf_err(backend, "GetOutputStreamInfo", &e))?;
            let provides = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            // Reused only if still large enough (the format may have
            // changed), emptied of the last frame's flags and length. The
            // decoder sets the sample time of every frame it writes.
            let spare = self.spare_output.take().filter(|s| {
                // SAFETY: plain calls on our own sample and its buffer.
                unsafe {
                    s.GetBufferByIndex(0).is_ok_and(|b| {
                        b.GetMaxLength().is_ok_and(|len| len >= info.cbSize)
                            && b.SetCurrentLength(0).is_ok()
                    }) && s.DeleteAllItems().is_ok()
                }
            });
            let own_sample = if provides {
                None
            } else if spare.is_some() {
                spare
            } else {
                let alloc = || -> windows::core::Result<IMFSample> {
                    // SAFETY: creates an owned sample with a buffer of the size
                    // the transform asked for.
                    unsafe {
                        let s = MFCreateSample()?;
                        let b = MFCreateMemoryBuffer(info.cbSize.max(1))?;
                        s.AddBuffer(&b)?;
                        Ok(s)
                    }
                };
                Some(alloc().map_err(|e| mf_err(backend, "allocate output sample", &e))?)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(own_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: `buffers` is a valid one-element array. Afterwards we
            // take ownership of whatever sample/event pointers it holds
            // exactly once, so every reference is released.
            let (result, sample) = unsafe {
                let r = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let sample = ManuallyDrop::take(&mut buffers[0].pSample);
                drop(ManuallyDrop::take(&mut buffers[0].pEvents));
                (r, sample)
            };
            // Our own sample comes back whatever the result; keep it for
            // the next call. A frame made from it is a copy (`to_frame`).
            if !provides {
                self.spare_output.clone_from(&sample);
            }
            match result {
                Ok(()) => match sample {
                    Some(s) => return self.to_frame(&s).map(Some),
                    None => continue,
                },
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.negotiate_output()?,
                // Every pooled surface is held by a frame downstream. Report
                // "no output yet"; the caller retries once frames are dropped.
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(None),
                Err(e) => return Err(mf_err(backend, "ProcessOutput", &e)),
            }
        }
    }

    /// Turns a decoded sample into a frame: a GPU surface when frames stay
    /// on the GPU, otherwise a copy in system memory.
    fn to_frame(&self, sample: &IMFSample) -> Result<VideoFrame> {
        let backend = self.backend;
        let out = self.output.ok_or_else(|| DecodeError::Backend {
            backend,
            message: "output not negotiated".into(),
        })?;
        // SAFETY: reads the sample time of an owned sample.
        let pts = unsafe { sample.GetSampleTime() }.ok();
        let data = if let Some(pool) = &self.gpu_pool {
            FrameData::Gpu(Arc::new(surface_from_sample(sample, pool, out, backend)?))
        } else {
            FrameData::Cpu(read_sample_planes(sample, &out, backend)?)
        };
        Ok(VideoFrame {
            pts: pts.map(|t| rescale(t, HNS, self.time_base)),
            time_base: self.time_base,
            width: out.width,
            height: out.height,
            format: out.format,
            color: out.color,
            data,
        })
    }
}

/// The colour attributes of a decoder's output type, which the Microsoft
/// decoders fill in from the bitstream (VUI / sequence header). Values
/// are MF's own enumerations (`MFVideoPrimaries`, `MFVideoTransferFunction`,
/// `MFVideoTransferMatrix`, `MFNominalRange`), not H.273 code points.
fn media_type_color(t: &IMFMediaType) -> ColorInfo {
    // SAFETY: attribute reads on an owned media type.
    let get = |key: &GUID| unsafe { t.GetUINT32(key) }.unwrap_or(0);
    ColorInfo {
        primaries: match get(&MF_MT_VIDEO_PRIMARIES) {
            2 => ColorPrimaries::Bt709,
            4 => ColorPrimaries::Bt601Pal,
            5 | 6 => ColorPrimaries::Bt601Ntsc,
            9 => ColorPrimaries::Bt2020,
            13 => ColorPrimaries::DisplayP3,
            _ => ColorPrimaries::Unspecified,
        },
        transfer: match get(&MF_MT_TRANSFER_FUNCTION) {
            5 | 13 => TransferFunction::Bt709,
            7 => TransferFunction::Srgb,
            1 => TransferFunction::Linear,
            15 => TransferFunction::Pq,
            16 => TransferFunction::Hlg,
            _ => TransferFunction::Unspecified,
        },
        matrix: match get(&MF_MT_YUV_MATRIX) {
            1 => MatrixCoefficients::Bt709,
            2 => MatrixCoefficients::Bt601,
            4 | 5 => MatrixCoefficients::Bt2020Ncl,
            _ => MatrixCoefficients::Unspecified,
        },
        range: match get(&MF_MT_VIDEO_NOMINAL_RANGE) {
            1 => ColorRange::Full,
            2 => ColorRange::Limited,
            _ => ColorRange::Unspecified,
        },
        ..ColorInfo::default()
    }
}

/// Copies the D3D11 texture slice behind a decoded sample into a texture of
/// `pool`; the sample (and with it the decoder's slice) can then be released.
fn surface_from_sample(
    sample: &IMFSample,
    pool: &TexturePool,
    layout: OutputLayout,
    backend: &'static str,
) -> Result<D3D11Surface> {
    // SAFETY: COM calls on owned pointers. GetResource writes an owned,
    // AddRef'd ID3D11Texture2D pointer into `raw`, which `from_raw` adopts
    // exactly once.
    let (texture, subresource) = unsafe {
        let buffer = sample
            .GetBufferByIndex(0)
            .map_err(|e| mf_err(backend, "output buffer", &e))?;
        let dxgi: IMFDXGIBuffer = buffer
            .cast()
            .map_err(|e| mf_err(backend, "output is not a D3D11 surface", &e))?;
        let mut raw = std::ptr::null_mut();
        dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
            .map_err(|e| mf_err(backend, "IMFDXGIBuffer::GetResource", &e))?;
        if raw.is_null() {
            return Err(DecodeError::Backend {
                backend,
                message: "decoder returned a null texture".into(),
            });
        }
        let texture = ID3D11Texture2D::from_raw(raw);
        let subresource = dxgi
            .GetSubresourceIndex()
            .map_err(|e| mf_err(backend, "GetSubresourceIndex", &e))?;
        (texture, subresource)
    };
    let texture = pool
        .copy(&texture, subresource)
        .map_err(|e| mf_err(backend, "copy decoded picture", &e))?;
    Ok(D3D11Surface { texture, layout })
}

/// Copies a decoded sample (system memory or D3D11 texture) into tightly
/// packed planes. For a D3D11 sample, MF performs the GPU readback.
pub(crate) fn read_sample_planes(
    sample: &IMFSample,
    out: &OutputLayout,
    backend: &'static str,
) -> Result<Vec<Plane>> {
    ensure_com();
    // SAFETY: the buffer stays locked while we read from it, and every
    // read stays within `rows * pitch` bytes of the locked region, whose
    // size we verify against the reported buffer length when available.
    unsafe {
        let buffer = sample
            .GetBufferByIndex(0)
            .map_err(|e| mf_err(backend, "output buffer", &e))?;
        if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
            let mut scan0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            let mut start = std::ptr::null_mut();
            let mut len = 0u32;
            b2.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut start,
                &mut len,
            )
            .map_err(|e| mf_err(backend, "Lock2DSize", &e))?;
            let r = copy_planes(scan0, pitch, Some(len as usize), out);
            let _ = b2.Unlock2D();
            r
        } else if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
            let mut scan0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            b2.Lock2D(&mut scan0, &mut pitch)
                .map_err(|e| mf_err(backend, "Lock2D", &e))?;
            let r = copy_planes(scan0, pitch, None, out);
            let _ = b2.Unlock2D();
            r
        } else {
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer
                .Lock(&mut ptr, None, Some(&mut len))
                .map_err(|e| mf_err(backend, "Lock", &e))?;
            let pitch = out.default_stride.map_or(
                (out.width as usize * out.format.bytes_per_sample()) as i32,
                |s| s as i32,
            );
            let r = copy_planes(ptr, pitch, Some(len as usize), out);
            let _ = buffer.Unlock();
            r
        }
    }
}

/// Copies the visible part of an NV12/P010 picture into tightly packed planes.
///
/// # Safety
///
/// `scan0` must point to a locked buffer holding at least `len` bytes if
/// `len` is given, or `coded_height * 3 / 2` rows of `pitch` bytes otherwise.
pub(crate) unsafe fn copy_planes(
    scan0: *const u8,
    pitch: i32,
    len: Option<usize>,
    out: &OutputLayout,
) -> Result<Vec<Plane>> {
    let bad = |m: &str| DecodeError::Backend {
        backend: "media-foundation",
        message: m.to_owned(),
    };
    if scan0.is_null() || pitch <= 0 {
        return Err(bad(
            "decoder returned an unusable buffer (null or bottom-up)",
        ));
    }
    let pitch = pitch as usize;
    // Luma rows in the buffer: derived from its length when known (a D3D11
    // surface can be taller than the coded size), else the coded height.
    let luma_rows = match len {
        Some(l) => (l / pitch) * 2 / 3,
        None => out.coded_height as usize,
    };
    let sizes = out.format.plane_sizes(out.width, out.height);
    let (y_bytes, y_rows) = sizes[0];
    let (c_bytes, c_rows) = sizes[1];
    if y_bytes > pitch || y_rows > luma_rows {
        return Err(bad("decoded buffer smaller than the picture"));
    }
    let chroma_offset = luma_rows * pitch;
    if let Some(l) = len
        && chroma_offset + c_rows * pitch > l + (pitch - c_bytes)
    {
        return Err(bad("decoded buffer too short for the chroma plane"));
    }
    let copy = |offset: usize, row_bytes: usize, rows: usize| -> Plane {
        let mut data = Vec::with_capacity(row_bytes * rows);
        for r in 0..rows {
            // SAFETY: bounds were checked above against the locked region.
            let row =
                unsafe { std::slice::from_raw_parts(scan0.add(offset + r * pitch), row_bytes) };
            data.extend_from_slice(row);
        }
        Plane {
            data,
            stride: row_bytes,
        }
    };
    Ok(vec![
        copy(0, y_bytes, y_rows),
        copy(chroma_offset, c_bytes, c_rows),
    ])
}

impl VideoDecoder for MfVideoDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        ensure_com();
        if self.draining {
            return Err(DecodeError::InvalidData(
                "packet sent after end of stream".into(),
            ));
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        let converted = self
            .converter
            .convert(&packet.data, packet.is_keyframe, &mut scratch);
        self.scratch = scratch;
        converted?;
        let sample = self.make_sample(packet)?;
        self.pending.push_back(sample);
        self.feed()?;
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        ensure_com();
        loop {
            if let Some(f) = self.pull()? {
                return Ok(Some(f));
            }
            // No output: hand over input the decoder refused earlier, then
            // ask again. Done when nothing more goes in.
            if !self.feed()? {
                return Ok(None);
            }
        }
    }

    fn send_eof(&mut self) -> Result<()> {
        ensure_com();
        self.draining = true;
        // The drain command follows the last refused packet (see `feed`).
        self.feed()?;
        Ok(())
    }

    fn flush(&mut self) {
        ensure_com();
        self.pending.clear();
        // SAFETY: plain messages without pointer parameters.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if self.drain_sent {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
        }
        self.draining = false;
        self.drain_sent = false;
    }
}

impl Drop for MfVideoDecoder {
    fn drop(&mut self) {
        ensure_com();
        // SAFETY: ends streaming and lets the activation object release the
        // transform's resources; the COM pointers themselves are released by
        // their own Drop afterwards, in field order.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Some(activate) = &self.activate {
                let _ = activate.ShutdownObject();
            }
        }
    }
}

/// Instantiates the decoder for `subtype`. The H.264 decoder that ships
/// with Windows is created directly: enumerating decoders costs some 40 ms
/// the first time in a process, and for H.264 it finds that one decoder
/// anyway. Everything else (and H.264 if that fails) is enumerated:
/// the system's synchronous decoder MFTs in their preferred order. The
/// activation object is `None` for a decoder created directly.
fn find_decoder(
    subtype: GUID,
    codec: &CodecId,
    backend: &'static str,
) -> Result<(IMFTransform, Option<IMFActivate>)> {
    if subtype == MFVideoFormat_H264 {
        // SAFETY: creates an in-process COM object; the result is owned.
        let direct = unsafe {
            CoCreateInstance::<_, IMFTransform>(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
        };
        if let Ok(t) = direct {
            return Ok((t, None));
        }
    }
    let (t, activate) = enumerate_decoders(subtype, codec, backend)?;
    Ok((t, Some(activate)))
}

/// Finds and instantiates the system's synchronous decoder MFT for `subtype`.
fn enumerate_decoders(
    subtype: GUID,
    codec: &CodecId,
    backend: &'static str,
) -> Result<(IMFTransform, IMFActivate)> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: MFTEnumEx fills `array` with `count` owned IMFActivate pointers
    // allocated with CoTaskMemAlloc. We take each element out exactly once
    // (so each is released) and then free the array.
    let activates: Vec<IMFActivate> = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut array,
            &mut count,
        )
        .map_err(|e| mf_err(backend, "MFTEnumEx", &e))?;
        if array.is_null() {
            Vec::new()
        } else {
            let slice = std::slice::from_raw_parts_mut(array, count as usize);
            let list = slice.iter_mut().filter_map(Option::take).collect();
            CoTaskMemFree(Some(array.cast_const().cast()));
            list
        }
    };
    let mut last_error = None;
    for activate in activates {
        // SAFETY: activating a registered MFT; the result is an owned pointer.
        match unsafe { activate.ActivateObject::<IMFTransform>() } {
            Ok(t) => return Ok((t, activate)),
            Err(e) => last_error = Some(e),
        }
    }
    Err(DecodeError::Unsupported(match last_error {
        Some(e) => format!("{backend}: decoder could not be activated: {e}"),
        None => match store_extension(codec) {
            Some(package) => format!(
                "{backend}: no {codec} decoder installed \
                 (it comes with the \"{package}\" from the Microsoft Store)"
            ),
            None => format!("{backend}: no {codec} decoder installed"),
        },
    }))
}

/// The Media Foundation subtype for a codec this backend handles.
fn subtype_of(codec: &CodecId) -> Option<GUID> {
    Some(match codec {
        CodecId::H264 => MFVideoFormat_H264,
        CodecId::Hevc => MFVideoFormat_HEVC,
        CodecId::Av1 => MFVideoFormat_AV1,
        CodecId::Vp9 => MFVideoFormat_VP90,
        CodecId::Vp8 => MFVideoFormat_VP80,
        _ => return None,
    })
}

/// The Microsoft Store package that installs the decoder for `codec`, for
/// codecs Windows does not ship with.
fn store_extension(codec: &CodecId) -> Option<&'static str> {
    match codec {
        CodecId::Hevc => Some("HEVC Video Extensions"),
        CodecId::Av1 => Some("AV1 Video Extension"),
        CodecId::Vp9 | CodecId::Vp8 => Some("VP9 Video Extensions"),
        _ => None,
    }
}

/// The Microsoft H.264 decoder (software and DXVA) handles 8-bit 4:2:0 only:
/// Baseline, Main and High. Higher profiles are refused up front with a
/// clear reason, instead of failing on the first decoded frame.
fn check_h264_profile(extra_data: Option<&[u8]>) -> Result<()> {
    // AVCDecoderConfigurationRecord: version 1, then AVCProfileIndication.
    let profile = match extra_data {
        Some([1, profile, ..]) => *profile,
        _ => return Ok(()),
    };
    let name = match profile {
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4 Predictive",
        44 => "CAVLC 4:4:4 Intra",
        _ => return Ok(()),
    };
    Err(DecodeError::Unsupported(format!(
        "H.264 {name} profile (only 8-bit 4:2:0 is supported)"
    )))
}

/// Refuses H.264 streams whose frame size or decoded picture buffer exceeds
/// level 5.2, so the registry hands them to a software decoder.
///
/// DXVA's H.264 profiles are specified up to level 5.1/5.2. The Microsoft
/// decoder does not refuse a stream beyond that: a level 6 stream with 16
/// reference frames at 3840x2160 (a DPB of 518 400 macroblocks, 2.8 times
/// what level 5.2 allows) decodes on the GPU with corrupted pictures that
/// differ from run to run, the same in the Windows player. LAV Filters
/// refuses such streams for hardware decoding too. See ADR 0025.
///
/// Only the out-of-band SPS (`avcC`) is checked; an Annex B stream without
/// extra data passes. An `avcC` whose SPS cannot be parsed passes as
/// well: the decoder itself is the authority on what it cannot read.
fn check_h264_hardware_limits(extra_data: Option<&[u8]>) -> Result<()> {
    let Some(sps) = extra_data.and_then(|e| SequenceParameters::from_avcc(e).ok()) else {
        return Ok(());
    };
    if sps.fits_level_5_2_memory() {
        return Ok(());
    }
    Err(DecodeError::Unsupported(format!(
        "H.264 level {}.{} {}x{} with a {}-frame picture buffer exceeds the \
         level 5.2 limits of hardware decoders",
        sps.level_idc / 10,
        sps.level_idc % 10,
        sps.width_mbs * 16,
        sps.height_mbs * 16,
        sps.dpb_frames(),
    )))
}

/// Sets the number of worker threads of a software decoder. Best effort:
/// a decoder without `ICodecAPI` or without the property keeps its default.
fn set_worker_threads(transform: &IMFTransform, threads: usize) {
    let Ok(threads) = u32::try_from(threads) else {
        return;
    };
    let Ok(api) = transform.cast::<ICodecAPI>() else {
        return;
    };
    let value = VARIANT::from(threads);
    // SAFETY: passes a valid GUID reference and a VARIANT that outlives the
    // call; the decoder copies the value.
    let _ = unsafe { api.SetValue(&CODECAPI_AVDecNumWorkerThreads, &value) };
}

/// Hands the D3D11 device to the decoder, enabling DXVA decoding.
fn attach_device(
    transform: &IMFTransform,
    manager: &IMFDXGIDeviceManager,
    backend: &'static str,
) -> Result<()> {
    // SAFETY: reads/writes attributes and passes a live COM pointer as the
    // message parameter, as MFT_MESSAGE_SET_D3D_MANAGER requires; the
    // transform takes its own reference.
    unsafe {
        let attrs = transform
            .GetAttributes()
            .map_err(|e| mf_err(backend, "GetAttributes", &e))?;
        if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
            return Err(DecodeError::Unsupported(format!(
                "{backend}: decoder is not D3D11-aware"
            )));
        }
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .map_err(|e| {
                mf_err(
                    backend,
                    "SET_D3D_MANAGER (no DXVA support for this stream?)",
                    &e,
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_profiles_beyond_high_are_refused() {
        let avcc = |profile: u8| vec![1, profile, 0, 30, 0xff, 0xe1];
        for ok in [66, 77, 100] {
            assert!(check_h264_profile(Some(&avcc(ok))).is_ok(), "{ok}");
        }
        for bad in [110, 122, 244, 44] {
            assert!(
                matches!(
                    check_h264_profile(Some(&avcc(bad))),
                    Err(DecodeError::Unsupported(_))
                ),
                "{bad}"
            );
        }
        // Annex B or missing configuration: nothing to check.
        assert!(check_h264_profile(Some(&[0, 0, 0, 1, 0x67])).is_ok());
        assert!(check_h264_profile(None).is_ok());
    }
}
