//! Software H.264 decoding through
//! [`rust_h264`](https://crates.io/crates/rust_h264), a pure-Rust decoder
//! with frame threading and SIMD motion compensation.
//!
//! It decodes Baseline, Main, High, High 10 and High 4:2:2 (8 and 10 bit,
//! 4:2:0 and 4:2:2, progressive and interlaced). 4:4:4 and lossless
//! streams are refused by the library.
//!
//! **Experimental.** The backend exists to compare its speed with Media
//! Foundation's software decoder and `oxideav-h264` (`cadence-decode
//! --backend rust-h264`); no player registers it.
//!
//! The library takes NAL units and emits pictures in display order without
//! timestamps. Every packet holds one picture, so the decoder keeps the
//! packets' timestamps in a min-heap and gives each picture the smallest
//! one waiting: display order is timestamp order.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{ColorInfo, FrameData, PixelFormat, Plane, VideoFrame};
use rust_h264::decoder::{ChromaFormat, Frame};
use rust_h264::nal::{NalUnit, parse_annex_b, parse_avcc, parse_avcc_config};
use rust_h264::threading::ThreadedDecoder;

const NAME: &str = "rust-h264";

/// Pictures decoded at once when [`DecoderOptions::threads`] is not set
/// (fewer on machines with fewer cores).
pub const MAX_AUTO_THREADS: usize = 16;

/// Appends the backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(RustH264Backend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RustH264Backend;

impl DecoderBackend for RustH264Backend {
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
        let threads = options
            .threads_or(|| {
                std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_AUTO_THREADS))
            })
            .max(1);
        // Matroska and MP4 carry an `avcC` record (version byte 1): length
        // prefixed packets, parameter sets out of band. Otherwise Annex B.
        let avcc = stream
            .codec
            .extra_data
            .as_deref()
            .filter(|e| e.first() == Some(&1));
        let mut decoder = RustH264Decoder {
            inner: ThreadedDecoder::new(threads),
            threads,
            length_size: None,
            avcc: avcc.map(<[u8]>::to_vec),
            pending_pts: BinaryHeap::new(),
            ready: Vec::new(),
            time_base: stream.time_base,
        };
        if let Some(extra) = avcc {
            decoder.length_size = Some(feed_avcc(&mut decoder.inner, extra)?);
        }
        Ok(Box::new(decoder))
    }
}

struct RustH264Decoder {
    inner: ThreadedDecoder,
    threads: usize,
    /// NAL length prefix size from `avcC`; `None` for Annex B packets.
    length_size: Option<usize>,
    /// The `avcC` record, replayed into a new decoder after a flush.
    avcc: Option<Vec<u8>>,
    /// Timestamps of packets whose pictures have not come out yet.
    pending_pts: BinaryHeap<Reverse<i64>>,
    /// Pictures decoded but not yet handed out, in display order (oldest last).
    ready: Vec<VideoFrame>,
    time_base: Rational,
}

impl std::fmt::Debug for RustH264Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustH264Decoder")
            .field("threads", &self.threads)
            .field("pending", &self.pending_pts.len())
            .finish_non_exhaustive()
    }
}

impl RustH264Decoder {
    fn take(&mut self, frames: Vec<Frame>) -> Result<()> {
        for f in frames {
            let pts = self.pending_pts.pop().map(|Reverse(p)| p);
            self.ready.insert(0, to_frame(f, pts, self.time_base)?);
        }
        Ok(())
    }
}

impl VideoDecoder for RustH264Decoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        self.time_base = packet.time_base;
        if let Some(pts) = packet.pts.or(packet.dts) {
            self.pending_pts.push(Reverse(pts));
        }
        let nals = match self.length_size {
            Some(n) => parse_avcc(&packet.data, n),
            None => parse_annex_b(&packet.data),
        };
        let mut out = Vec::new();
        for nal in &nals {
            out.extend(self.inner.decode_nal(nal).map_err(convert)?);
        }
        self.take(out)
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        Ok(self.ready.pop())
    }

    fn send_eof(&mut self) -> Result<()> {
        let rest = self.inner.flush();
        self.take(rest)
    }

    fn flush(&mut self) {
        self.inner = ThreadedDecoder::new(self.threads);
        self.pending_pts.clear();
        self.ready.clear();
        if let Some(extra) = &self.avcc {
            // Parsed once at open, so it parses again.
            let _ = feed_avcc(&mut self.inner, extra);
        }
    }
}

/// Hands the parameter sets of an `avcC` record to the decoder and returns
/// the NAL length prefix size.
fn feed_avcc(inner: &mut ThreadedDecoder, extra: &[u8]) -> Result<usize> {
    let config =
        parse_avcc_config(extra).map_err(|e| DecodeError::InvalidData(format!("avcC: {e}")))?;
    let nals: Vec<NalUnit<'_>> = config.sps_nals.into_iter().chain(config.pps_nals).collect();
    for nal in &nals {
        inner.decode_nal(nal).map_err(convert)?;
    }
    Ok(config.length_size)
}

fn to_frame(f: Frame, pts: Option<i64>, time_base: Rational) -> Result<VideoFrame> {
    let format = match (f.chroma_format, f.bit_depth) {
        (ChromaFormat::Yuv420, 8) => PixelFormat::Yuv420p,
        (ChromaFormat::Yuv422, 8) => PixelFormat::Yuv422p,
        (ChromaFormat::Yuv420, 10) => PixelFormat::Yuv420p10,
        (ChromaFormat::Yuv422, 10) => PixelFormat::Yuv422p10,
        (c, d) => {
            return Err(DecodeError::Unsupported(format!(
                "{NAME}: {d}-bit {c:?} output has no pixel format"
            )));
        }
    };
    let bps = f.bytes_per_sample();
    let cw = f.chroma_width() as usize;
    let frame = VideoFrame {
        pts,
        time_base,
        width: f.width,
        height: f.height,
        format,
        color: ColorInfo::default(),
        data: FrameData::Cpu(vec![
            Plane {
                stride: f.width as usize * bps,
                data: f.y,
            },
            Plane {
                stride: cw * bps,
                data: f.u,
            },
            Plane {
                stride: cw * bps,
                data: f.v,
            },
        ]),
    };
    if frame.visible_rows().is_none() {
        return Err(DecodeError::Backend {
            backend: NAME,
            message: "decoded planes are smaller than the frame".into(),
        });
    }
    Ok(frame)
}

fn convert(e: rust_h264::error::DecodeError) -> DecodeError {
    match e {
        rust_h264::error::DecodeError::Unsupported(m) => {
            DecodeError::Unsupported(format!("H.264: {m}"))
        }
        other => DecodeError::InvalidData(format!("H.264: {other}")),
    }
}
