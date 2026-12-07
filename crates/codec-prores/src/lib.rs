//! Software Apple ProRes decoding through
//! [`oxideav-prores`](https://crates.io/crates/oxideav-prores), a pure-Rust
//! implementation of SMPTE RDD 36.
//!
//! Every profile decodes: 422 Proxy, LT, Standard and HQ as 10-bit 4:2:2,
//! 4444 and 4444 XQ as 12-bit 4:4:4 (the depths FFmpeg uses, and enough for
//! every profile's precision). Interlaced frames come out with both fields
//! woven. 4444 streams that code alpha decode to
//! [`PixelFormat::Yuva444p12`]: the alpha plane comes out at 12 bits, straight
//! (ProRes alpha is not premultiplied).
//!
//! ProRes is intra-only: every packet is a complete frame that depends on no
//! other. The library decodes a frame on one thread (about 50 ms for a 4K
//! 422 HQ frame on a fast desktop core, too slow for 4K30), so frames are
//! decoded in parallel instead: up to [`MAX_AUTO_THREADS`] worker threads
//! (or [`DecoderOptions::threads`]) each take a whole frame, and finished
//! frames are handed out in packet order. This adds as many frames of
//! latency as there are workers; with one thread, frames decode inline.
//!
//! Register it with [`register`] or `registry.register(ProResBackend)`.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use engine_codec::{
    BackendKind, DecodeError, DecoderBackend, DecoderOptions, Registry, Result, VideoDecoder,
};
use engine_core::Rational;
use engine_media::{CodecId, Packet, StreamInfo};
use engine_video::{
    ColorInfo, ColorPrimaries, ColorRange, FrameData, MatrixCoefficients, PixelFormat, Plane,
    TransferFunction, VideoFrame,
};
use oxideav_prores::decoder::{BitDepth, decode_packet_with_depth};
use oxideav_prores::frame::{ChromaFormat, parse_frame};

/// Worker threads when [`DecoderOptions::threads`] is not set (fewer on
/// machines with fewer cores). Six decode 4K 422 HQ at over 100 fps on a
/// desktop CPU; more would mostly add memory (every frame in flight is a
/// full picture, 33 MB at 4K) and latency.
pub const MAX_AUTO_THREADS: usize = 6;

const NAME: &str = "oxideav-prores";

/// Appends the ProRes backend to `registry`.
pub fn register(registry: &mut Registry) {
    registry.register(ProResBackend);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProResBackend;

impl DecoderBackend for ProResBackend {
    fn name(&self) -> &'static str {
        NAME
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Software
    }
    fn supports(&self, codec: &CodecId) -> bool {
        *codec == CodecId::ProRes
    }
    fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Box<dyn VideoDecoder>> {
        if stream.codec.codec != CodecId::ProRes {
            return Err(DecodeError::Unsupported(format!(
                "{NAME} decodes ProRes, not {}",
                stream.codec.codec
            )));
        }
        let threads = options.threads_or(|| {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_AUTO_THREADS))
        });
        let workers = if threads > 1 {
            Some(Workers::spawn(threads)?)
        } else {
            None
        };
        Ok(Box::new(ProResStreamDecoder {
            workers,
            ready: BTreeMap::new(),
            next_in: 0,
            next_out: 0,
            draining: false,
            scratch: Vec::new(),
        }))
    }
}

#[derive(Debug)]
struct ProResStreamDecoder {
    /// `None` with one thread: frames decode inside `send_packet`.
    workers: Option<Workers>,
    /// Finished frames (and errors) by packet number, waiting for their turn.
    ready: BTreeMap<u64, Result<VideoFrame>>,
    /// Number of the next packet sent, and of the next frame handed out.
    next_in: u64,
    next_out: u64,
    draining: bool,
    /// Reused buffer for packets whose frame header must be restored.
    scratch: Vec<u8>,
}

impl ProResStreamDecoder {
    fn in_flight(&self) -> u64 {
        self.next_in - self.next_out
    }
}

/// The atom type every ProRes frame starts with, after its 32-bit size.
const ICPF: &[u8; 4] = b"icpf";

impl VideoDecoder for ProResStreamDecoder {
    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        if packet.data.is_empty() {
            return Ok(());
        }
        let pts = packet.pts.or(packet.dts);
        let seq = self.next_in;
        match &self.workers {
            None => {
                let data = with_frame_atom(&packet.data, &mut self.scratch)?;
                let frame = decode(data, pts, packet.time_base)?;
                self.ready.insert(seq, Ok(frame));
            }
            Some(w) => {
                let data = with_frame_atom(&packet.data, &mut self.scratch)?.to_vec();
                w.submit(Job {
                    generation: w.generation.load(Ordering::Acquire),
                    seq,
                    data,
                    pts,
                    time_base: packet.time_base,
                })?;
            }
        }
        self.next_in += 1;
        Ok(())
    }

    fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
        loop {
            if let Some(result) = self.ready.remove(&self.next_out) {
                self.next_out += 1;
                return result.map(Some);
            }
            let in_flight = self.in_flight();
            let Some(w) = &self.workers else {
                return Ok(None);
            };
            if in_flight == 0 {
                return Ok(None);
            }
            // Keep every worker busy: wait only when each has a frame (or
            // at the end of the stream); otherwise ask for more input.
            let done = if in_flight < w.threads as u64 && !self.draining {
                match w.results.try_recv() {
                    Ok(done) => done,
                    Err(TryRecvError::Empty) => return Ok(None),
                    Err(TryRecvError::Disconnected) => return Err(w.died()),
                }
            } else {
                w.results.recv().map_err(|_| w.died())?
            };
            if done.generation == w.generation.load(Ordering::Acquire) {
                self.ready.insert(done.seq, done.result);
            }
        }
    }

    fn send_eof(&mut self) -> Result<()> {
        self.draining = true;
        Ok(())
    }

    fn flush(&mut self) {
        // Frames still decoding belong to the old generation: workers skip
        // queued ones and their results are dropped when they arrive.
        if let Some(w) = &self.workers {
            w.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.ready.clear();
        self.next_in = 0;
        self.next_out = 0;
        self.draining = false;
    }
}

/// One frame to decode.
struct Job {
    /// The flush generation the job was sent in.
    generation: u64,
    seq: u64,
    data: Vec<u8>,
    pts: Option<i64>,
    time_base: Rational,
}

struct Done {
    generation: u64,
    seq: u64,
    result: Result<VideoFrame>,
}

/// Decoder threads sharing one job queue.
struct Workers {
    threads: usize,
    /// `None` only while dropping: closing the queue ends the threads.
    jobs: Option<Sender<Job>>,
    results: Receiver<Done>,
    /// Bumped by `flush`; jobs of an older generation are skipped.
    generation: Arc<AtomicU64>,
    handles: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for Workers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workers")
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

impl Workers {
    fn spawn(threads: usize) -> Result<Self> {
        let (job_tx, job_rx) = channel::<Job>();
        let (done_tx, done_rx) = channel::<Done>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let generation = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::with_capacity(threads);
        for i in 0..threads {
            let (jobs, done, generation) = (job_rx.clone(), done_tx.clone(), generation.clone());
            let handle = std::thread::Builder::new()
                .name(format!("prores-{i}"))
                .spawn(move || work(&jobs, &done, &generation))
                .map_err(|e| DecodeError::Backend {
                    backend: NAME,
                    message: format!("cannot start a decoder thread: {e}"),
                })?;
            handles.push(handle);
        }
        Ok(Self {
            threads,
            jobs: Some(job_tx),
            results: done_rx,
            generation,
            handles,
        })
    }

    fn submit(&self, job: Job) -> Result<()> {
        self.jobs
            .as_ref()
            .and_then(|tx| tx.send(job).ok())
            .ok_or_else(|| self.died())
    }

    fn died(&self) -> DecodeError {
        DecodeError::Backend {
            backend: NAME,
            message: "decoder threads stopped".into(),
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        // Skip what is queued, close the queue, wait for frames in progress.
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.jobs = None;
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

/// A worker: decodes jobs until the queue closes.
fn work(jobs: &Mutex<Receiver<Job>>, done: &Sender<Done>, generation: &AtomicU64) {
    loop {
        // The lock is held only while waiting for a job, not while decoding.
        let job = match jobs.lock() {
            Ok(rx) => rx.recv(),
            Err(_) => return,
        };
        let Ok(job) = job else { return };
        if job.generation != generation.load(Ordering::Acquire) {
            continue;
        }
        // A malformed frame must not take the thread (and the stream) down.
        let result = catch_unwind(AssertUnwindSafe(|| {
            decode(&job.data, job.pts, job.time_base)
        }))
        .unwrap_or_else(|_| {
            Err(DecodeError::InvalidData(
                "ProRes: the decoder panicked on this frame".into(),
            ))
        });
        let finished = Done {
            generation: job.generation,
            seq: job.seq,
            result,
        };
        if done.send(finished).is_err() {
            return;
        }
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
    // Alpha is coded only by the 4444 profiles; it comes out as a fourth,
    // full-resolution plane at the surface depth.
    let alpha = header.alpha_channel_type != 0;
    let (depth, format, planes) = match header.chroma_format {
        ChromaFormat::Y422 => (BitDepth::Ten, PixelFormat::Yuv422p10, 3),
        ChromaFormat::Y444 if alpha => (BitDepth::Twelve, PixelFormat::Yuva444p12, 4),
        ChromaFormat::Y444 => (BitDepth::Twelve, PixelFormat::Yuv444p12, 3),
    };
    let decoded = decode_packet_with_depth(data, pts, Some((depth, header.chroma_format)))
        .map_err(convert)?;
    // Y, Cb, Cr and alpha come first; side-channel records may follow.
    let planes: Vec<Plane> = decoded
        .planes
        .into_iter()
        .take(planes)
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
        // RDD 36 frame headers use the H.273 code points; ProRes is
        // always studio range.
        color: ColorInfo {
            primaries: ColorPrimaries::from_h273(u64::from(header.color_primaries)),
            transfer: TransferFunction::from_h273(u64::from(header.transfer_characteristic)),
            matrix: MatrixCoefficients::from_h273(u64::from(header.matrix_coefficients)),
            range: ColorRange::Limited,
            ..ColorInfo::default()
        },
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
