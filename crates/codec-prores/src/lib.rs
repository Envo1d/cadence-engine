//! Software Apple ProRes decoding through
//! [`oxideav-prores`](https://crates.io/crates/oxideav-prores), a pure-Rust
//! implementation of SMPTE RDD 36.
//!
//! Every profile decodes: 422 Proxy, LT, Standard and HQ as 10-bit 4:2:2,
//! 4444 and 4444 XQ as 12-bit 4:4:4 (the depths FFmpeg uses, and enough for
//! every profile's precision). Interlaced frames come out with both fields
//! woven. The alpha plane of 4444 streams is decoded by the library but not
//! passed on yet: [`VideoFrame`] has no alpha formats.
//!
//! ProRes is intra-only: each packet is one frame, decoded at once.
//! Register it with [`register`] or `registry.register(ProResBackend)`.

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{FrameData, PixelFormat, Plane, VideoFrame};
use oxideav_prores::decoder::{BitDepth, decode_packet_with_depth};
use oxideav_prores::frame::{ChromaFormat, parse_frame};

/// Appends the ProRes backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(ProResBackend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProResBackend;

impl DecoderBackend for ProResBackend {
    fn name(&self) -> &'static str {
        "oxideav-prores"
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::ProRes
    }
    fn open_video(&self, stream: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn VideoDecoder>> {
        if stream.codec.codec != CodecId::ProRes {
            return Err(DecodeError::Unsupported(format!(
                "oxideav-prores decodes ProRes, not {}",
                stream.codec.codec
            )));
        }
        Ok(Box::new(ProResStreamDecoder {
            ready: None,
            scratch: Vec::new(),
        }))
    }
}

#[derive(Debug)]
struct ProResStreamDecoder {
    ready: Option<VideoFrame>,
    /// Reused buffer for packets whose frame header must be restored.
    scratch: Vec<u8>,
}

/// The atom type every ProRes frame starts with, after its 32-bit size.
const ICPF: &[u8; 4] = b"icpf";

impl VideoDecoder for ProResStreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let data = with_frame_atom(&packet.data, &mut self.scratch)?;
        self.ready = Some(decode(data, packet.pts.or(packet.dts), packet.time_base)?);
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.ready.take())
    }

    fn send_eof(&mut self) -> Result<()> {
        Ok(())
    }

    fn flush(&mut self) {
        self.ready = None;
    }
}

/// MOV stores each frame as a complete `icpf` atom (size, type, frame).
/// Matroska strips the 8-byte atom header (FFmpeg writes it that way and
/// puts it back when reading); restore it so the decoder sees RDD 36's
/// frame syntax either way.
fn with_frame_atom<'a>(data: &'a [u8], scratch: &'a mut Vec<u8>) -> Result<&'a [u8]> {
    if data.get(4..8) == Some(ICPF.as_slice()) {
        return Ok(data);
    }
    let size = u32::try_from(data.len() + 8)
        .map_err(|_| DecodeError::InvalidData("ProRes frame too large".into()))?;
    scratch.clear();
    scratch.extend_from_slice(&size.to_be_bytes());
    scratch.extend_from_slice(ICPF);
    scratch.extend_from_slice(data);
    Ok(scratch)
}

fn decode(data: &[u8], pts: Option<i64>, time_base: Rational) -> Result<VideoFrame> {
    let (header, _) = parse_frame(data).map_err(convert)?;
    let (depth, format) = match header.chroma_format {
        ChromaFormat::Y422 => (BitDepth::Ten, PixelFormat::Yuv422p10),
        ChromaFormat::Y444 => (BitDepth::Twelve, PixelFormat::Yuv444p12),
    };
    let decoded = decode_packet_with_depth(data, pts, Some((depth, header.chroma_format)))
        .map_err(convert)?;
    // Y, Cb, Cr come first; an alpha plane (4444) and side-channel records
    // may follow and are dropped.
    let planes: Vec<Plane> = decoded
        .planes
        .into_iter()
        .take(3)
        .map(|p| Plane {
            data: p.data,
            stride: p.stride,
        })
        .collect();
    let frame = VideoFrame {
        pts,
        time_base,
        width: u32::from(header.width),
        height: u32::from(header.height),
        format,
        data: FrameData::Cpu(planes),
    };
    // Guards the layout assumptions above against a library change.
    if frame.visible_rows().is_none() {
        return Err(DecodeError::Backend {
            backend: "oxideav-prores",
            message: "decoded planes are smaller than the frame".into(),
        });
    }
    Ok(frame)
}

fn convert(e: oxideav_core::Error) -> DecodeError {
    match e {
        oxideav_core::Error::Unsupported(m) => DecodeError::Unsupported(format!("ProRes: {m}")),
        other => DecodeError::InvalidData(format!("ProRes: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_atom_is_restored_only_when_missing() {
        let mut scratch = Vec::new();
        let full = [0, 0, 0, 12, b'i', b'c', b'p', b'f', 1, 2, 3, 4];
        assert_eq!(with_frame_atom(&full, &mut scratch).ok(), Some(&full[..]));
        let stripped = [1, 2, 3, 4];
        assert_eq!(
            with_frame_atom(&stripped, &mut scratch).ok(),
            Some(&full[..])
        );
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(
            decode(
                &[0, 0, 0, 9, b'i', b'c', b'p', b'f', 0],
                None,
                Rational::NANOSECOND
            )
            .is_err()
        );
    }
}
