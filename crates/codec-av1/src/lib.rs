//! Software AV1 decoding through [rav1d](https://github.com/memorysafety/rav1d),
//! the Rust port of dav1d: the reference-quality AV1 decoder, multi-threaded,
//! with dav1d's assembly on x86-64 Windows.
//!
//! Decodes every AV1 profile: 8, 10 and 12 bits; 4:2:0, 4:2:2, 4:4:4 and
//! monochrome (delivered as 4:2:0 with neutral chroma). Film grain is
//! applied, as in dav1d and FFmpeg.
//!
//! Register it with [`register`] or `registry.register(Av1Backend)`. It is a
//! software backend, so hardware decoders of the same codec are tried first
//! when the policy allows them.

mod dav1d;

use std::collections::VecDeque;

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{ChromaSubsampling, FrameData, PixelFormat, Plane, VideoFrame};

use dav1d::{Context, Data, Errno, Layout, Picture};

const NAME: &str = "rav1d";

/// Appends the AV1 backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(Av1Backend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Av1Backend;

impl DecoderBackend for Av1Backend {
    fn name(&self) -> &'static str {
        NAME
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::Av1
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        if stream.codec.codec != CodecId::Av1 {
            return Err(DecodeError::Unsupported(format!(
                "rav1d decodes AV1, not {}",
                stream.codec.codec
            )));
        }
        // The av1C/sequence header in the container is optional for dav1d:
        // every keyframe repeats the sequence header OBU.
        let ctx = Context::open(options.threads_or(|| 0)).map_err(|e| backend("open", e))?;
        Ok(Box::new(Av1StreamDecoder {
            ctx,
            pending: VecDeque::new(),
            time_base: stream.time_base,
            eof: false,
            polled: false,
            draining: false,
        }))
    }
}

struct Av1StreamDecoder {
    ctx: Context,
    /// Packets rav1d has not accepted yet (it refuses input while its
    /// output queue is full).
    pending: VecDeque<Data>,
    time_base: Rational,
    eof: bool,
    /// A picture was requested since the last packet. Asking again before
    /// new input would make rav1d drain its frame threads and wait.
    polled: bool,
    /// End of input was signalled and rav1d was asked to drain.
    draining: bool,
}

impl std::fmt::Debug for Av1StreamDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Av1StreamDecoder")
            .field("pending", &self.pending.len())
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl Av1StreamDecoder {
    /// Sends queued packets until rav1d refuses one. Returns whether any
    /// packet was accepted.
    fn feed(&mut self) -> Result<bool> {
        let mut progress = false;
        while let Some(data) = self.pending.front_mut() {
            match self.ctx.send(data) {
                Ok(()) if data.is_consumed() => {
                    self.pending.pop_front();
                    progress = true;
                }
                // Partly consumed: the rest is sent after the next picture.
                Ok(()) => return Ok(true),
                Err(Errno::AGAIN) => return Ok(progress),
                Err(e) => {
                    // The packet is dropped; the decoder stays usable.
                    self.pending.pop_front();
                    return Err(error(e));
                }
            }
        }
        Ok(progress)
    }
}

impl VideoDecoder for Av1StreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        self.time_base = packet.time_base;
        // rav1d carries the timestamp from the packet to the picture made
        // from it; AV1 has no reordering at the container level.
        if let Some(data) = Data::new(&packet.data, packet.pts.or(packet.dts)) {
            self.pending.push_back(data);
            self.polled = false;
        }
        self.feed().map(drop)
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        loop {
            let fed = self.feed()?;
            if self.polled && !self.eof && self.pending.is_empty() {
                return Ok(None);
            }
            self.polled = true;
            match self.ctx.picture().map_err(error)? {
                Some(picture) => return frame(&picture, self.time_base).map(Some),
                // rav1d only refuses input when a picture is ready, so no
                // picture and no progress means it needs more data.
                None if fed || !self.pending.is_empty() && self.feed()? => continue,
                // At the end, the first request only switches rav1d to draining;
                // the next one waits for the frames still in its threads.
                None if self.eof && !self.draining => self.draining = true,
                None => return Ok(None),
            }
        }
    }

    fn send_eof(&mut self) -> Result<()> {
        self.eof = true;
        Ok(())
    }

    fn flush(&mut self) {
        self.pending.clear();
        self.ctx.flush();
        self.eof = false;
        self.polled = false;
        self.draining = false;
    }
}

fn error(e: Errno) -> DecodeError {
    match e {
        Errno::UNSUPPORTED => DecodeError::Unsupported(format!("AV1: {e}")),
        Errno::NO_MEMORY => backend("decode", e),
        _ => DecodeError::InvalidData(format!("AV1: {e}")),
    }
}

fn backend(what: &str, e: Errno) -> DecodeError {
    DecodeError::Backend {
        backend: NAME,
        message: format!("{what}: {e}"),
    }
}

/// Copies a picture into a frame. Monochrome pictures get neutral 4:2:0
/// chroma so that every consumer can treat them as colour video.
fn frame(picture: &Picture, time_base: Rational) -> Result<VideoFrame> {
    let depth = picture.bit_depth();
    let chroma = match picture.layout() {
        Layout::Monochrome | Layout::I420 => ChromaSubsampling::Yuv420,
        Layout::I422 => ChromaSubsampling::Yuv422,
        Layout::I444 => ChromaSubsampling::Yuv444,
    };
    let format = PixelFormat::planar(chroma, depth)
        .ok_or_else(|| DecodeError::Unsupported(format!("AV1 at {depth} bits")))?;
    let (w, h) = picture.size();
    let (width, height) = (
        u32::try_from(w).map_err(|_| too_big())?,
        u32::try_from(h).map_err(|_| too_big())?,
    );
    let mut planes = Vec::with_capacity(3);
    for i in 0..3 {
        planes.push(match picture.plane(i) {
            Some((rows, row_len)) => Plane {
                data: rows.concat(),
                stride: row_len,
            },
            None => neutral_chroma(format, width, height),
        });
    }
    Ok(VideoFrame {
        pts: picture.pts(),
        time_base,
        width,
        height,
        format,
        data: FrameData::Cpu(planes),
        color: picture.color(),
    })
}

fn too_big() -> DecodeError {
    DecodeError::InvalidData("AV1 picture size out of range".into())
}

/// A chroma plane of mid-grey (no colour) for `format` at `width` x `height`.
fn neutral_chroma(format: PixelFormat, width: u32, height: u32) -> Plane {
    let (cw, ch) = format.chroma_size(width, height);
    let depth = format.bit_depth();
    if depth > 8 {
        let mid = (1u16 << (depth - 1)).to_le_bytes();
        Plane {
            data: mid.repeat(cw * ch),
            stride: cw * 2,
        }
    } else {
        Plane {
            data: vec![128; cw * ch],
            stride: cw,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_chroma_is_mid_grey_at_every_depth() {
        let p = neutral_chroma(PixelFormat::Yuv420p, 5, 3);
        assert_eq!((p.data.len(), p.stride, p.data[0]), (6, 3, 128));
        let p = neutral_chroma(PixelFormat::Yuv420p10, 4, 4);
        assert_eq!((p.stride, &p.data[..2]), (4, &[0x00, 0x02][..]));
    }

    #[test]
    fn decoder_opens_and_rejects_garbage() {
        let Ok(mut ctx) = Context::open(1) else {
            panic!("rav1d failed to open");
        };
        let Some(mut data) = Data::new(&[0xFF; 16], Some(0)) else {
            panic!("allocation failed");
        };
        assert!(ctx.send(&mut data).is_err());
        assert!(matches!(ctx.picture(), Ok(None) | Err(_)));
        assert!(Data::new(&[], None).is_none());
    }
}
