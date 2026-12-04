//! Software VP9 decoding through [`vp9-mt`](https://crates.io/crates/vp9-mt),
//! a pure-Rust decoder (no C, no build script) that decodes tile columns on
//! worker threads with output bit-identical to libvpx.
//!
//! Supports 8- and 10-bit streams in 4:2:0, 4:2:2 and 4:4:4 (profiles 0 to 3).
//! 4:4:0 streams (no matching [`PixelFormat`]) are refused per frame.
//!
//! Register it with [`register`] or `registry.register(Vp9Backend)`. It is a
//! software backend, so hardware decoders of the same codec are tried first
//! when the policy allows them.

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{
    ChromaSubsampling, ColorInfo, ColorRange, FrameData, MatrixCoefficients, PixelFormat, Plane,
    VideoFrame,
};
use vp9_mt::{Error as Vp9Error, Picture, Vp9Decoder};

/// Appends the VP9 backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(Vp9Backend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Vp9Backend;

impl DecoderBackend for Vp9Backend {
    fn name(&self) -> &'static str {
        "vp9-mt"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Vp9
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        if stream.codec.codec != CodecId::Vp9 {
            return Err(DecodeError::Unsupported(format!(
                "vp9-mt decodes VP9, not {}",
                stream.codec.codec
            )));
        }
        // 0 lets vp9-mt use every core; threads only help streams encoded
        // with several tile columns, and idle workers cost nothing.
        let threads = options.threads_or(|| 0);
        Ok(Box::new(Vp9StreamDecoder {
            inner: Vp9Decoder::with_threads(threads),
            threads,
            time_base: stream.time_base,
            eof: false,
        }))
    }
}

struct Vp9StreamDecoder {
    inner: Vp9Decoder,
    threads: usize,
    time_base: engine_core::Rational,
    eof: bool,
}

impl std::fmt::Debug for Vp9StreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vp9StreamDecoder")
            .field("threads", &self.threads)
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl VideoDecoder for Vp9StreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        self.time_base = packet.time_base;
        // VP9 has no B-frame reordering: one shown frame per packet, in
        // presentation order, so the pts can ride along with the data.
        self.inner
            .push(&packet.data, packet.pts.or(packet.dts))
            .map_err(convert)
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        loop {
            match self.inner.next_picture() {
                Ok(picture) => return frame(&picture, self.time_base).map(Some),
                // Again with frames still queued: a hidden frame (alt-ref)
                // was decoded; continue with the next one.
                Err(Vp9Error::Again) if self.inner.pending() > 0 => continue,
                Err(Vp9Error::Again | Vp9Error::Eof) => return Ok(None),
                Err(e) => return Err(convert(e)),
            }
        }
    }

    fn send_eof(&mut self) -> Result<()> {
        // vp9-mt holds no delayed frames; this only turns Again into Eof.
        self.eof = true;
        self.inner.flush();
        Ok(())
    }

    fn flush(&mut self) {
        // vp9-mt's own `flush` only marks end of input; a seek needs a fresh
        // decoder (no references, no queued packets). Construction is cheap:
        // worker buffers are allocated on the first frame.
        self.inner = Vp9Decoder::with_threads(self.threads);
        self.eof = false;
    }
}

fn convert(e: Vp9Error) -> DecodeError {
    match e {
        Vp9Error::Unsupported(m) => DecodeError::Unsupported(format!("VP9: {m}")),
        Vp9Error::Unimplemented(m) => DecodeError::Unsupported(format!("VP9: {m}")),
        other => DecodeError::InvalidData(format!("VP9: {other}")),
    }
}

/// Copies a decoded picture out of the decoder's reference buffer.
fn frame(picture: &Picture, time_base: engine_core::Rational) -> Result<VideoFrame> {
    let depth = picture.bit_depth();
    let chroma = match picture.subsampling() {
        (1, 1) => ChromaSubsampling::Yuv420,
        (1, 0) => ChromaSubsampling::Yuv422,
        (0, 0) => ChromaSubsampling::Yuv444,
        (x, y) => {
            return Err(DecodeError::Unsupported(format!(
                "VP9 chroma subsampling ({x}, {y})"
            )));
        }
    };
    let format = PixelFormat::planar(chroma, depth)
        .ok_or_else(|| DecodeError::Unsupported(format!("VP9 at {depth} bits")))?;
    let planes = (0..3)
        .map(|p| {
            let (samples, stride) = picture.plane(p);
            let (w, h) = picture.plane_size(p);
            pack(samples, stride, w, h, depth)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(VideoFrame {
        pts: picture.pts,
        time_base,
        width: picture.width(),
        height: picture.height(),
        format,
        data: FrameData::Cpu(planes),
        color: color(picture),
    })
}

/// VP9 signals only a matrix (`color_space`) and the range; primaries and
/// transfer come from the container (WebM `Colour`), if at all.
fn color(picture: &Picture) -> ColorInfo {
    ColorInfo {
        matrix: match picture.color_space() {
            1 | 3 => MatrixCoefficients::Bt601,
            2 => MatrixCoefficients::Bt709,
            5 => MatrixCoefficients::Bt2020Ncl,
            7 => MatrixCoefficients::Identity,
            _ => MatrixCoefficients::Unspecified,
        },
        range: if picture.full_range() {
            ColorRange::Full
        } else {
            ColorRange::Limited
        },
        ..ColorInfo::default()
    }
}

/// Tightly packs the visible `w` x `h` samples: bytes at 8 bits, little-endian
/// u16 (value in the low bits) above.
fn pack(samples: &[u16], stride: usize, w: usize, h: usize, depth: u32) -> Result<Plane> {
    let bytes = if depth > 8 { 2 } else { 1 };
    let mut data = Vec::with_capacity(w * h * bytes);
    for r in 0..h {
        let row = samples
            .get(r * stride..r * stride + w)
            .ok_or_else(|| DecodeError::InvalidData("VP9 plane smaller than its size".into()))?;
        if bytes == 1 {
            // 8-bit samples always fit in a byte.
            data.extend(row.iter().map(|&s| s as u8));
        } else {
            data.extend(row.iter().flat_map(|s| s.to_le_bytes()));
        }
    }
    Ok(Plane {
        data,
        stride: w * bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_visible_samples_tightly() {
        let samples = [1u16, 2, 99, 3, 4, 99];
        let p8 = pack(&samples, 3, 2, 2, 8).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((p8.data, p8.stride), (vec![1, 2, 3, 4], 2));
        let p10 = pack(&[1023, 0x0102], 2, 2, 1, 10).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((p10.data, p10.stride), (vec![0xFF, 0x03, 0x02, 0x01], 4));
        assert!(pack(&samples, 3, 2, 3, 8).is_err());
    }
}
