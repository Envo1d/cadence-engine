//! Software H.264 and HEVC decoding through FFmpeg's libavcodec.
//!
//! # Why, and why optional
//!
//! Some streams cannot be decoded on the GPU (H.264 beyond level 5.2
//! picture memory, ADR 0025) and fall to a software decoder. Measured on a
//! 3840x2160 40 Mb/s file, libavcodec needs about half the CPU time of
//! Media Foundation's software decoder and a quarter of the pure-Rust
//! decoders (ADR 0026). The engine does not depend on FFmpeg (ADR 0002,
//! project rules): this crate is only built with the `ffmpeg` feature of
//! the `cadence` facade (on by default, can be turned off), links
//! FFmpeg's shared libraries (LGPL builds keep the engine's licence; see
//! [`is_lgpl`]), and registers an ordinary
//! [`DecoderBackend`] that the registry ranks before the platform's
//! software decoders. Hardware decoders still come first.
//!
//! # Building
//!
//! `ffmpeg-sys-next` generates bindings with bindgen at build time, so it
//! needs FFmpeg's headers and import libraries (`FFMPEG_DIR` pointing at a
//! "shared" build with `include/` and `lib/`, or pkg-config / vcpkg) and
//! libclang (`LIBCLANG_PATH`). At run time the FFmpeg DLLs / shared
//! objects must be found by the loader.
//!
//! # Safety
//!
//! The FFI is confined to [`Context`], which owns the codec context, a
//! packet and a frame and frees them on drop. Enum-typed fields of
//! `AVFrame` are read as plain integers: libavcodec may store values the
//! bindings' Rust enums do not list (the H.264 VUI carries any byte), and
//! materialising such a value as a Rust enum would be undefined behaviour.
#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::{CStr, c_int};
use std::path::{Path, PathBuf};
use std::ptr;

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::{ColorPrimaries, ColorRange, MatrixCoefficients, Rational, TransferFunction};
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{ColorInfo, FrameData, PixelFormat, Plane, VideoFrame};
use ffmpeg_sys_next as ff;

mod library;

use library::Api;
pub use library::LoadError;

const NAME: &str = "ffmpeg";

/// Decoding threads when [`DecoderOptions::threads`] is not set (fewer on
/// machines with fewer cores). Frame threading adds a frame of latency per
/// thread; past 16 it holds many 4K pictures for little gain.
pub const MAX_AUTO_THREADS: usize = 16;

/// Registers the FFmpeg backend. Call it **before** the platform backends:
/// the registry keeps hardware decoders first and, among software
/// decoders, the order of registration.
pub fn register(registry: &mut Registry) {
    registry.register(FfmpegBackend);
}

/// The FFmpeg in use, as [`load`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegInfo {
    /// The FFmpeg version string (e.g. `"7.1"`).
    pub version: String,
    /// The licence libavcodec was built under, as FFmpeg reports it: e.g.
    /// `"LGPL version 2.1 or later"`, `"GPL version 2 or later"` (built
    /// with `--enable-gpl`, as "full" builds with x264/x265 are) or
    /// `"nonfree and unredistributable"`.
    pub license: String,
    /// The folder it was loaded from; `None`: the system's search path.
    pub dir: Option<PathBuf>,
}

impl FfmpegInfo {
    /// Whether this is an LGPL build (ADR 0026).
    pub fn is_lgpl(&self) -> bool {
        self.license.starts_with("LGPL")
    }
}

fn info(api: &library::Api) -> FfmpegInfo {
    FfmpegInfo {
        version: api.version.clone(),
        license: api.license.clone(),
        dir: api.dir.clone(),
    }
}

/// Loads FFmpeg from the system's library search path (Windows: the
/// application's folder, the system folders, `PATH`). Decoders do this
/// themselves when the first one opens; call it to find out up front
/// whether FFmpeg is there. A failure is not remembered.
pub fn load() -> std::result::Result<FfmpegInfo, LoadError> {
    library::load(None).map(info)
}

/// Loads FFmpeg from `dir` (e.g. where the application lets the user put
/// it). Call it before the first decoder opens: once FFmpeg is loaded,
/// from anywhere, it stays loaded and this returns that one.
pub fn load_from(dir: &Path) -> std::result::Result<FfmpegInfo, LoadError> {
    library::load(Some(dir)).map(info)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FfmpegBackend;

fn codec_id(codec: &CodecId) -> Option<ff::AVCodecID> {
    match codec {
        CodecId::H264 => Some(ff::AVCodecID::AV_CODEC_ID_H264),
        CodecId::Hevc => Some(ff::AVCodecID::AV_CODEC_ID_HEVC),
        _ => None,
    }
}

impl DecoderBackend for FfmpegBackend {
    fn name(&self) -> &'static str {
        NAME
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        codec_id(codec).is_some()
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        let id = codec_id(&stream.codec.codec).ok_or_else(|| {
            DecodeError::Unsupported(format!("{NAME}: {} not enabled", stream.codec.codec))
        })?;
        let threads = options.threads_or(|| {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_AUTO_THREADS))
        });
        let api = library::api().map_err(|e| DecodeError::Unsupported(format!("{NAME}: {e}")))?;
        let ctx = Context::open(api, id, stream.codec.extra_data.as_deref(), threads)?;
        Ok(Box::new(FfmpegDecoder {
            ctx,
            time_base: stream.time_base,
            eof_sent: false,
            ready: VecDeque::new(),
        }))
    }
}

/// Owns the libavcodec objects of one decoder.
struct Context {
    api: &'static Api,
    codec: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
}

// SAFETY: the context is used by one thread at a time (`&mut self` on
// every decoder method); libavcodec contexts have no thread affinity, and
// its own worker threads are internal to the context.
unsafe impl Send for Context {}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: each pointer is null or owned by us; the free functions
        // accept null and reset the pointer. The codec context frees its
        // extradata (allocated with av_malloc).
        unsafe {
            (self.api.av_frame_free)(&mut self.frame);
            (self.api.av_packet_free)(&mut self.packet);
            (self.api.avcodec_free_context)(&mut self.codec);
        }
    }
}

fn av_error(api: &Api, context: &str, code: c_int) -> DecodeError {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: av_strerror writes at most `buf.len()` bytes, NUL-terminated.
    let message = unsafe {
        (api.av_strerror)(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    };
    DecodeError::Backend {
        backend: NAME,
        message: format!("{context}: {message} ({code})"),
    }
}

impl Context {
    fn open(
        api: &'static Api,
        id: ff::AVCodecID,
        extra: Option<&[u8]>,
        threads: usize,
    ) -> Result<Self> {
        // SAFETY: plain lookup; the returned codec is static.
        let decoder = unsafe { (api.avcodec_find_decoder)(id) };
        if decoder.is_null() {
            return Err(DecodeError::Unsupported(format!(
                "{NAME}: this FFmpeg build has no decoder for {id:?}"
            )));
        }
        // SAFETY: allocations; each result is checked before use, and
        // `ctx` frees whatever was allocated if a later step fails.
        let ctx = unsafe {
            Context {
                api,
                codec: (api.avcodec_alloc_context3)(decoder),
                packet: (api.av_packet_alloc)(),
                frame: (api.av_frame_alloc)(),
            }
        };
        if ctx.codec.is_null() || ctx.packet.is_null() || ctx.frame.is_null() {
            return Err(DecodeError::Backend {
                backend: NAME,
                message: "out of memory".into(),
            });
        }
        if let Some(extra) = extra.filter(|e| !e.is_empty()) {
            let size = c_int::try_from(extra.len())
                .map_err(|_| DecodeError::InvalidData("extra data too large".into()))?;
            let padding = ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;
            // SAFETY: the buffer is `len + padding` bytes from av_malloc;
            // we fill `len` bytes and zero the padding, as libavcodec
            // requires. The context takes ownership (freed by
            // avcodec_free_context).
            unsafe {
                let buf = (api.av_malloc)(extra.len() + padding).cast::<u8>();
                if buf.is_null() {
                    return Err(DecodeError::Backend {
                        backend: NAME,
                        message: "out of memory".into(),
                    });
                }
                ptr::copy_nonoverlapping(extra.as_ptr(), buf, extra.len());
                ptr::write_bytes(buf.add(extra.len()), 0, padding);
                (*ctx.codec).extradata = buf;
                (*ctx.codec).extradata_size = size;
            }
        }
        // SAFETY: field writes on our context before it is opened.
        unsafe {
            (*ctx.codec).thread_count = c_int::try_from(threads.max(1)).unwrap_or(1);
            (*ctx.codec).thread_type = ff::FF_THREAD_FRAME | ff::FF_THREAD_SLICE;
        }
        // SAFETY: `ctx.codec` was allocated for `decoder`; no options.
        let r = unsafe { (api.avcodec_open2)(ctx.codec, decoder, ptr::null_mut()) };
        if r < 0 {
            return Err(av_error(api, "avcodec_open2", r));
        }
        Ok(ctx)
    }

    /// Sends a packet (`None`: end of stream). `Ok(false)` means the
    /// decoder's input is full until frames are received.
    fn send(&mut self, packet: Option<&Packet>) -> Result<bool> {
        let r = match packet {
            None => {
                // SAFETY: a null packet starts draining.
                unsafe { (self.api.avcodec_send_packet)(self.codec, ptr::null()) }
            }
            Some(p) => {
                let size = c_int::try_from(p.data.len())
                    .map_err(|_| DecodeError::InvalidData("packet too large".into()))?;
                // SAFETY: av_new_packet allocates `size` bytes plus zeroed
                // padding in our packet; we copy exactly `size` bytes. The
                // decoder takes its own reference, and the unref returns
                // the packet to blank for the next call.
                unsafe {
                    let r = (self.api.av_new_packet)(self.packet, size);
                    if r < 0 {
                        return Err(av_error(self.api, "av_new_packet", r));
                    }
                    ptr::copy_nonoverlapping(p.data.as_ptr(), (*self.packet).data, p.data.len());
                    (*self.packet).pts = p.pts.unwrap_or(ff::AV_NOPTS_VALUE);
                    (*self.packet).dts = p.dts.unwrap_or(ff::AV_NOPTS_VALUE);
                    if p.is_keyframe {
                        (*self.packet).flags |= ff::AV_PKT_FLAG_KEY;
                    }
                    let r = (self.api.avcodec_send_packet)(self.codec, self.packet);
                    (self.api.av_packet_unref)(self.packet);
                    r
                }
            }
        };
        match r {
            0 => Ok(true),
            e if e == ff::AVERROR(ff::EAGAIN) => Ok(false),
            // Sending after the drain started: nothing more goes in.
            e if e == ff::AVERROR_EOF => Ok(true),
            // A damaged packet: report it, the decoder carries on.
            e => Err(av_error(self.api, "decode", e)),
        }
    }

    /// The next decoded frame, if one is ready.
    fn receive(&mut self, time_base: Rational) -> Result<Option<VideoFrame>> {
        // SAFETY: our context and frame; the frame is unreffed after we
        // copied its planes.
        let r = unsafe { (self.api.avcodec_receive_frame)(self.codec, self.frame) };
        if r == ff::AVERROR(ff::EAGAIN) || r == ff::AVERROR_EOF {
            return Ok(None);
        }
        if r < 0 {
            return Err(av_error(self.api, "decode", r));
        }
        // SAFETY: the frame was just filled by the decoder.
        let frame = unsafe { copy_frame(&*self.frame, time_base) };
        // SAFETY: releases the decoder's buffers referenced by the frame.
        unsafe { (self.api.av_frame_unref)(self.frame) };
        frame.map(Some)
    }

    fn flush(&mut self) {
        // SAFETY: plain call on an open context.
        unsafe { (self.api.avcodec_flush_buffers)(self.codec) };
    }
}

/// Reads an enum-typed `c_int` field without materialising the Rust enum.
macro_rules! raw_int {
    ($frame:expr, $field:ident) => {
        // SAFETY: the field is a C enum (an `int`) inside a live AVFrame.
        unsafe { ptr::addr_of!($frame.$field).cast::<c_int>().read() }
    };
}

/// Maps an `AVPixelFormat` value. YUVJ formats are the full-range
/// variants of the same layout.
fn pixel_format(value: c_int) -> Option<(PixelFormat, bool)> {
    use ff::AVPixelFormat as F;
    let is = |f: F| value == f as c_int;
    Some(if is(F::AV_PIX_FMT_YUV420P) {
        (PixelFormat::Yuv420p, false)
    } else if is(F::AV_PIX_FMT_YUVJ420P) {
        (PixelFormat::Yuv420p, true)
    } else if is(F::AV_PIX_FMT_YUV422P) {
        (PixelFormat::Yuv422p, false)
    } else if is(F::AV_PIX_FMT_YUVJ422P) {
        (PixelFormat::Yuv422p, true)
    } else if is(F::AV_PIX_FMT_YUV444P) {
        (PixelFormat::Yuv444p, false)
    } else if is(F::AV_PIX_FMT_YUVJ444P) {
        (PixelFormat::Yuv444p, true)
    } else if is(F::AV_PIX_FMT_YUV420P10LE) {
        (PixelFormat::Yuv420p10, false)
    } else if is(F::AV_PIX_FMT_YUV422P10LE) {
        (PixelFormat::Yuv422p10, false)
    } else if is(F::AV_PIX_FMT_YUV444P10LE) {
        (PixelFormat::Yuv444p10, false)
    } else if is(F::AV_PIX_FMT_YUV420P12LE) {
        (PixelFormat::Yuv420p12, false)
    } else if is(F::AV_PIX_FMT_YUV422P12LE) {
        (PixelFormat::Yuv422p12, false)
    } else if is(F::AV_PIX_FMT_YUV444P12LE) {
        (PixelFormat::Yuv444p12, false)
    } else {
        return None;
    })
}

/// Copies a decoded frame's visible planes into tightly packed buffers.
///
/// # Safety
///
/// `frame` must be a frame just returned by `avcodec_receive_frame`, so
/// that `data[i]` holds at least `height(i)` rows of `linesize[i]` bytes.
unsafe fn copy_frame(frame: &ff::AVFrame, time_base: Rational) -> Result<VideoFrame> {
    let (Ok(width), Ok(height)) = (u32::try_from(frame.width), u32::try_from(frame.height)) else {
        return Err(DecodeError::InvalidData("negative frame size".into()));
    };
    let (format, full_range) = pixel_format(frame.format).ok_or_else(|| {
        DecodeError::Unsupported(format!(
            "{NAME}: decoded pixel format {} has no engine equivalent",
            frame.format
        ))
    })?;
    let mut planes = Vec::with_capacity(3);
    for (i, (row_bytes, rows)) in format.plane_sizes(width, height).into_iter().enumerate() {
        let src = frame.data[i];
        let pitch = frame.linesize[i];
        if src.is_null() || pitch < 0 || (pitch as usize) < row_bytes {
            return Err(DecodeError::Backend {
                backend: NAME,
                message: format!("plane {i} missing or bottom-up"),
            });
        }
        let mut data = Vec::with_capacity(row_bytes * rows);
        for r in 0..rows {
            // SAFETY: row `r < rows` of plane `i` lies within the buffer
            // (caller's contract); `row_bytes <= pitch` was checked.
            let row = unsafe { std::slice::from_raw_parts(src.add(r * pitch as usize), row_bytes) };
            data.extend_from_slice(row);
        }
        planes.push(Plane {
            data,
            stride: row_bytes,
        });
    }
    let code = |v: c_int| u64::try_from(v).unwrap_or(2);
    let range = raw_int!(frame, color_range);
    let color = ColorInfo {
        // AVColorPrimaries, AVColorTransferCharacteristic and AVColorSpace
        // use the H.273 code points.
        primaries: ColorPrimaries::from_h273(code(raw_int!(frame, color_primaries))),
        transfer: TransferFunction::from_h273(code(raw_int!(frame, color_trc))),
        matrix: MatrixCoefficients::from_h273(code(raw_int!(frame, colorspace))),
        range: if full_range || range == ff::AVColorRange::AVCOL_RANGE_JPEG as c_int {
            ColorRange::Full
        } else if range == ff::AVColorRange::AVCOL_RANGE_MPEG as c_int {
            ColorRange::Limited
        } else {
            ColorRange::Unspecified
        },
        ..ColorInfo::default()
    };
    let pts = [frame.best_effort_timestamp, frame.pts]
        .into_iter()
        .find(|&t| t != ff::AV_NOPTS_VALUE);
    Ok(VideoFrame {
        pts,
        time_base,
        width,
        height,
        format,
        color,
        data: FrameData::Cpu(planes),
    })
}

struct FfmpegDecoder {
    ctx: Context,
    time_base: Rational,
    eof_sent: bool,
    /// Frames received to make room for a packet (see `send_packet`).
    ready: VecDeque<VideoFrame>,
}

impl std::fmt::Debug for FfmpegDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegDecoder")
            .field("eof_sent", &self.eof_sent)
            .finish_non_exhaustive()
    }
}

impl VideoDecoder for FfmpegDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if self.eof_sent {
            return Err(DecodeError::InvalidData(
                "packet sent after end of stream".into(),
            ));
        }
        if packet.data.is_empty() {
            return Ok(());
        }
        self.time_base = packet.time_base;
        // libavcodec refuses input only while decoded frames wait to be
        // received. Callers receive after every send, so this is rare; the
        // waiting frames are then kept here and the packet sent again.
        while !self.ctx.send(Some(packet))? {
            match self.ctx.receive(self.time_base)? {
                Some(f) => self.ready.push_back(f),
                None => {
                    return Err(DecodeError::Backend {
                        backend: NAME,
                        message: "decoder refused input with no frame waiting".into(),
                    });
                }
            }
        }
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        if let Some(f) = self.ready.pop_front() {
            return Ok(Some(f));
        }
        self.ctx.receive(self.time_base)
    }

    fn send_eof(&mut self) -> Result<()> {
        if !self.eof_sent {
            self.eof_sent = true;
            self.ctx.send(None)?;
        }
        Ok(())
    }

    fn flush(&mut self) {
        self.ctx.flush();
        self.ready.clear();
        self.eof_sent = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_with_version_and_license() {
        let info = load().unwrap_or_else(|e| panic!("{e}"));
        assert!(!info.version.is_empty());
        let l = &info.license;
        assert!(l.contains("GPL") || l.contains("nonfree"), "{l}");
        assert_eq!(info.is_lgpl(), l.starts_with("LGPL"));
        // Loaded once: asking for another folder returns the same one.
        assert_eq!(load_from(Path::new("/nonexistent")).ok(), Some(info));
    }

    #[test]
    fn pixel_formats_map() {
        use ff::AVPixelFormat as F;
        assert_eq!(
            pixel_format(F::AV_PIX_FMT_YUV420P as c_int),
            Some((PixelFormat::Yuv420p, false))
        );
        assert_eq!(
            pixel_format(F::AV_PIX_FMT_YUVJ420P as c_int),
            Some((PixelFormat::Yuv420p, true))
        );
        assert_eq!(pixel_format(F::AV_PIX_FMT_NV12 as c_int), None);
        assert_eq!(pixel_format(-1), None);
    }
}
