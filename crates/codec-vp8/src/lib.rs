//! Software VP8 decoding through
//! [`vp8-decoder`](https://crates.io/crates/vp8-decoder): pure Rust with no
//! dependencies, written from RFC 6386 and bit-exact on the WebM project's
//! conformance vectors.
//!
//! VP8 is 8-bit 4:2:0 only, so frames are always [`PixelFormat::Yuv420p`].
//! The decoder is single-threaded; VP8 has no B-frames, so a packet decodes
//! to at most one picture, immediately.
//!
//! Register it with [`register`] or `registry.register(Vp8Backend)`.

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{FrameData, PixelFormat, Plane, VideoFrame};
use vp8_decoder::{DecodeError as Vp8Error, Decoder, Picture};

/// Appends the VP8 backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(Vp8Backend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Vp8Backend;

impl DecoderBackend for Vp8Backend {
    fn name(&self) -> &'static str {
        "vp8-decoder"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Vp8
    }
    fn open_video(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn VideoDecoder>> {
        if stream.codec.codec != CodecId::Vp8 {
            return Err(DecodeError::Unsupported(format!(
                "vp8-decoder decodes VP8, not {}",
                stream.codec.codec
            )));
        }
        Ok(Box::new(Vp8StreamDecoder {
            inner: Decoder::new(),
            ready: None,
            waiting_for_keyframe: false,
        }))
    }
}

struct Vp8StreamDecoder {
    inner: Decoder,
    /// The picture decoded from the last packet, until it is received.
    ready: Option<VideoFrame>,
    /// An error was reported; interframes are skipped quietly until the
    /// next keyframe instead of reporting one error per frame.
    waiting_for_keyframe: bool,
}

impl std::fmt::Debug for Vp8StreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vp8StreamDecoder")
            .field("dimensions", &self.inner.dimensions())
            .finish_non_exhaustive()
    }
}

impl VideoDecoder for Vp8StreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let pts = packet.pts.or(packet.dts);
        match self.inner.decode(&packet.data) {
            Ok(picture) => {
                self.waiting_for_keyframe = false;
                if let Some(p) = picture {
                    self.ready = Some(frame(&p, pts, packet.time_base));
                }
                Ok(())
            }
            Err(Vp8Error::NeedKeyframe) if self.waiting_for_keyframe => Ok(()),
            Err(e) => {
                self.waiting_for_keyframe = true;
                Err(match e {
                    Vp8Error::Unsupported(m) => DecodeError::Unsupported(format!("VP8: {m}")),
                    other => DecodeError::InvalidData(format!("VP8: {other}")),
                })
            }
        }
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.ready.take())
    }

    fn send_eof(&mut self) -> Result<()> {
        Ok(())
    }

    fn flush(&mut self) {
        self.inner.reset();
        self.ready = None;
        self.waiting_for_keyframe = false;
    }
}

/// Copies the picture (it borrows the decoder's frame buffer) into a frame.
fn frame(p: &Picture<'_>, pts: Option<i64>, time_base: Rational) -> VideoFrame {
    let (w, h) = (p.width as usize, p.height as usize);
    let (cw, ch) = (p.chroma_width() as usize, p.chroma_height() as usize);
    let plane = |data: &[u8], stride: usize, w: usize, h: usize| {
        let mut out = Vec::with_capacity(w * h);
        for r in 0..h {
            // vp8-decoder guarantees `h` rows of `w` bytes at `stride`.
            out.extend_from_slice(data.get(r * stride..r * stride + w).unwrap_or(&[]));
        }
        out.resize(w * h, 0);
        Plane {
            data: out,
            stride: w,
        }
    };
    VideoFrame {
        pts,
        time_base,
        width: p.width,
        height: p.height,
        format: PixelFormat::Yuv420p,
        color: Default::default(),
        data: FrameData::Cpu(vec![
            plane(p.y, p.y_stride, w, h),
            plane(p.u, p.uv_stride, cw, ch),
            plane(p.v, p.uv_stride, cw, ch),
        ]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_visible_area_only() {
        let y = [1, 2, 9, 3, 4, 9];
        let (u, v) = ([5, 9], [6, 9]);
        let p = Picture {
            width: 2,
            height: 2,
            y: &y,
            u: &u,
            v: &v,
            y_stride: 3,
            uv_stride: 2,
        };
        let f = frame(&p, Some(7), Rational::NANOSECOND);
        let Some(planes) = f.planes() else {
            panic!("CPU frame expected");
        };
        assert_eq!(planes[0].data, [1, 2, 3, 4]);
        assert_eq!(
            (planes[1].data.as_slice(), planes[2].data.as_slice()),
            (&[5][..], &[6][..])
        );
        assert_eq!(f.pts, Some(7));
    }
}
