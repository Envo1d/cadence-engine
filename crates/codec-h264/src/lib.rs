//! Software H.264 decoding through
//! [`oxideav-h264`](https://crates.io/crates/oxideav-h264), a pure-Rust,
//! `unsafe`-free implementation of ITU-T H.264.
//!
//! It decodes every profile from Constrained Baseline to High 4:4:4
//! Predictive: 8, 10 and 12 bit, 4:2:0, 4:2:2 and 4:4:4, progressive, PAFF
//! and MBAFF. Monochrome (4:0:0) and 14-bit streams have no matching
//! [`PixelFormat`] and are refused.
//!
//! The backend exists for what Media Foundation's H.264 decoder refuses:
//! High 10, High 4:2:2 and High 4:4:4 (ADR 0009). Register it **after** the
//! platform backends, so the system decoder keeps ordinary 8-bit 4:2:0
//! streams and this one only takes the rest (or everything on a machine
//! without the platform decoder).
//!
//! Pictures are reconstructed on up to [`MAX_AUTO_THREADS`] worker threads
//! (or [`DecoderOptions::threads`]); the library's output does not depend on
//! the thread count.

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{
    ColorInfo, ColorPrimaries, ColorRange, FrameData, MatrixCoefficients, PixelFormat, Plane,
    TransferFunction, VideoFrame,
};
use oxideav_core::{
    CodecParameters as OxParams, Decoder as _, ExecutionContext, Frame, Packet as OxPacket,
    PixelFormat as OxFormat, TimeBase,
};
use oxideav_h264::h264_decoder::H264CodecDecoder;

/// Worker threads when [`DecoderOptions::threads`] is not set (fewer on
/// machines with fewer cores). Frame threading stops scaling much past
/// eight for 1080p; more threads mostly hold more pictures in flight.
pub const MAX_AUTO_THREADS: usize = 8;

const NAME: &str = "oxideav-h264";

/// The packet time base handed to the library. Timestamps pass through it
/// unchanged; the engine keeps the stream's real time base itself.
const PASS_THROUGH: TimeBase = TimeBase::new(1, 1);

/// Appends the H.264 backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(H264Backend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct H264Backend;

impl DecoderBackend for H264Backend {
    fn name(&self) -> &'static str {
        NAME
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::H264
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        if stream.codec.codec != CodecId::H264 {
            return Err(DecodeError::Unsupported(format!(
                "{NAME} decodes H.264, not {}",
                stream.codec.codec
            )));
        }
        let threads = options.threads_or(|| {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_AUTO_THREADS))
        });
        let mut inner = H264CodecDecoder::new(oxideav_core::CodecId::new("h264"));
        inner.set_execution_context(&ExecutionContext::with_threads(threads.max(1)));
        // Matroska and MP4 carry an `avcC` record (version byte 1). Without
        // one, parameter sets arrive in band.
        if let Some(extra) = stream
            .codec
            .extra_data
            .as_deref()
            .filter(|e| e.first() == Some(&1))
        {
            inner.consume_extradata(extra).map_err(convert)?;
            if let (Some(chroma), Some(depth)) =
                (inner.avcc_chroma_format(), inner.avcc_bit_depth_luma())
            {
                check_layout(chroma, depth)?;
            }
        }
        Ok(Box::new(H264StreamDecoder {
            shape: None,
            inner,
            time_base: stream.time_base,
            threads,
        }))
    }
}

/// Refuses layouts with no [`PixelFormat`] up front, so the registry can try
/// another backend instead of failing on the first frame.
fn check_layout(chroma_format_idc: u8, bit_depth: u8) -> Result<()> {
    if chroma_format_idc == 0 {
        return Err(DecodeError::Unsupported(
            "monochrome (4:0:0) H.264 has no output pixel format".into(),
        ));
    }
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(DecodeError::Unsupported(format!(
            "{bit_depth}-bit H.264 has no output pixel format"
        )));
    }
    Ok(())
}

struct H264StreamDecoder {
    inner: H264CodecDecoder,
    /// Size, format and colour of the pictures coming out, from the last
    /// `StreamParams` event or the library's announced shape.
    shape: Option<Shape>,
    time_base: Rational,
    threads: usize,
}

impl std::fmt::Debug for H264StreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H264StreamDecoder")
            .field("shape", &self.shape)
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shape {
    width: u32,
    height: u32,
    format: PixelFormat,
    color: ColorInfo,
}

impl Shape {
    fn from_params(p: &OxParams) -> Result<Self> {
        let (Some(width), Some(height), Some(format)) = (p.width, p.height, p.pixel_format) else {
            return Err(backend("the decoder reported no picture size or format"));
        };
        Ok(Self {
            width,
            height,
            format: pixel_format(format)?,
            color: color(p),
        })
    }
}

impl VideoDecoder for H264StreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        self.time_base = packet.time_base;
        let mut p = OxPacket::new(0, PASS_THROUGH, packet.data.to_vec());
        if let Some(pts) = packet.pts {
            p = p.with_pts(pts);
        }
        if let Some(dts) = packet.dts {
            p = p.with_dts(dts);
        }
        self.inner.send_packet(&p).map_err(convert)
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        loop {
            match self.inner.receive_frame() {
                Ok(Frame::Video(vf)) => {
                    let shape = match self.shape {
                        Some(s) => s,
                        None => {
                            let params = self
                                .inner
                                .output_params()
                                .ok_or_else(|| backend("a picture came out before its shape"))?;
                            let s = Shape::from_params(&params)?;
                            self.shape = Some(s);
                            s
                        }
                    };
                    return frame(&vf, shape, self.time_base).map(Some);
                }
                // Announces the shape of the pictures that follow (a new SPS
                // with another size, chroma format or bit depth).
                Ok(Frame::StreamParams(params)) => self.shape = Some(Shape::from_params(&params)?),
                Ok(_) => continue,
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => return Ok(None),
                Err(e) => return Err(convert(e)),
            }
        }
    }

    fn send_eof(&mut self) -> Result<()> {
        // Outputs every picture still waiting in the reorder buffer.
        self.inner.flush().map_err(convert)
    }

    fn flush(&mut self) {
        // Drops pictures and references; the `avcC` parameter sets are
        // replayed by the library. A failure leaves a decoder that resyncs
        // on the next IDR, which is all a seek needs.
        let _ = self.inner.reset();
    }
}

fn pixel_format(f: OxFormat) -> Result<PixelFormat> {
    Ok(match f {
        OxFormat::Yuv420P => PixelFormat::Yuv420p,
        OxFormat::Yuv422P => PixelFormat::Yuv422p,
        OxFormat::Yuv444P => PixelFormat::Yuv444p,
        OxFormat::Yuv420P10Le => PixelFormat::Yuv420p10,
        OxFormat::Yuv422P10Le => PixelFormat::Yuv422p10,
        OxFormat::Yuv444P10Le => PixelFormat::Yuv444p10,
        OxFormat::Yuv420P12Le => PixelFormat::Yuv420p12,
        OxFormat::Yuv422P12Le => PixelFormat::Yuv422p12,
        OxFormat::Yuv444P12Le => PixelFormat::Yuv444p12,
        other => {
            return Err(DecodeError::Unsupported(format!(
                "H.264 output {other:?} has no matching pixel format"
            )));
        }
    })
}

/// The VUI colour description, as H.273 code points.
fn color(p: &OxParams) -> ColorInfo {
    let c = p.color_signal;
    ColorInfo {
        primaries: ColorPrimaries::from_h273(u64::from(c.primaries.code_point())),
        transfer: TransferFunction::from_h273(u64::from(c.transfer.code_point())),
        matrix: MatrixCoefficients::from_h273(u64::from(c.matrix.code_point())),
        range: match c.range {
            oxideav_core::ColorRange::Full => ColorRange::Full,
            oxideav_core::ColorRange::Limited => ColorRange::Limited,
            _ => ColorRange::Unspecified,
        },
        ..ColorInfo::default()
    }
}

/// Wraps the library's tightly packed planes (deep samples are little-endian
/// u16, value in the low bits, the layout of [`PixelFormat`]).
fn frame(vf: &oxideav_core::VideoFrame, shape: Shape, time_base: Rational) -> Result<VideoFrame> {
    let planes: Vec<Plane> = vf
        .image_planes()
        .iter()
        .take(3)
        .map(|p| Plane {
            data: p.data.clone(),
            stride: p.stride,
        })
        .collect();
    let frame = VideoFrame {
        pts: vf.pts,
        time_base,
        width: shape.width,
        height: shape.height,
        format: shape.format,
        data: FrameData::Cpu(planes),
        color: shape.color,
    };
    // Guards the layout assumptions above against a library change.
    if frame.visible_rows().is_none() {
        return Err(backend("decoded planes are smaller than the frame"));
    }
    Ok(frame)
}

fn backend(message: &str) -> DecodeError {
    DecodeError::Backend {
        backend: NAME,
        message: message.into(),
    }
}

fn convert(e: oxideav_core::Error) -> DecodeError {
    match e {
        oxideav_core::Error::Unsupported(m) => DecodeError::Unsupported(format!("H.264: {m}")),
        other => DecodeError::InvalidData(format!("H.264: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_without_a_pixel_format_are_refused() {
        assert!(check_layout(1, 8).is_ok());
        assert!(check_layout(2, 10).is_ok());
        assert!(check_layout(3, 12).is_ok());
        assert!(check_layout(0, 8).is_err());
        assert!(check_layout(1, 14).is_err());
    }

    #[test]
    fn formats_map_one_to_one() {
        assert_eq!(
            pixel_format(OxFormat::Yuv422P10Le).ok(),
            Some(PixelFormat::Yuv422p10)
        );
        assert!(pixel_format(OxFormat::Gray8).is_err());
    }
}
