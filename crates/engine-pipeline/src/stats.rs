//! Per-stream decoder statistics, written by the decode threads and read by
//! the consumer at any time.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use engine_codec::BackendKind;
use engine_media::{CodecId, MediaType};
use engine_video::{FrameData, PixelFormat, VideoFrame};

use crate::queue::lock;

/// What decodes a stream and how it is doing. A snapshot: call
/// [`Pipeline::video_decoder`](crate::Pipeline::video_decoder) again for
/// fresh numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecoderInfo {
    pub media: MediaType,
    pub codec: CodecId,
    /// The backend decoding the stream now, e.g. `"media-foundation-d3d11"`.
    pub backend: &'static str,
    pub kind: BackendKind,
    /// Video: the pixel format of the latest decoded frame. `None` before
    /// the first frame, and for audio.
    pub pixel_format: Option<PixelFormat>,
    /// Video: whether the latest frame lives in GPU memory (zero-copy) or
    /// was delivered in system memory. `None` before the first frame, and
    /// for audio.
    pub gpu_frames: Option<bool>,
    /// Packets fed to the decoder since the stream was opened.
    pub packets: u64,
    /// Frames the decoder produced (including ones dropped after a seek).
    pub frames: u64,
    /// Packets or frames that failed to decode.
    pub errors: u64,
    /// Time spent inside the decoder (sending packets and receiving frames).
    pub decode_time: Duration,
}

impl DecoderInfo {
    /// Average time the decoder spent per produced frame.
    pub fn time_per_frame(&self) -> Option<Duration> {
        let frames = u32::try_from(self.frames).ok().filter(|&n| n > 0)?;
        Some(self.decode_time / frames)
    }
}

impl fmt::Display for DecoderInfo {
    /// One line for a log, e.g.
    /// `video h264 via media-foundation-d3d11 (hardware, nv12, GPU memory): 250 frames, 0 errors, 0.41 ms/frame`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let media = match self.media {
            MediaType::Audio => "audio",
            MediaType::Video => "video",
            _ => "stream",
        };
        let kind = match self.kind {
            BackendKind::Hardware => "hardware",
            BackendKind::Software => "software",
        };
        write!(f, "{media} {} via {} ({kind}", self.codec, self.backend)?;
        if let Some(format) = self.pixel_format {
            write!(f, ", {}", format.name())?;
        }
        match self.gpu_frames {
            Some(true) => f.write_str(", GPU memory")?,
            Some(false) => f.write_str(", system memory")?,
            None => {}
        }
        write!(f, "): {} frames, {} errors", self.frames, self.errors)?;
        if let Some(t) = self.time_per_frame() {
            write!(f, ", {:.2} ms/frame", t.as_secs_f64() * 1000.0)?;
        }
        Ok(())
    }
}

/// Which decoder serves a stream and what it last produced. Changes rarely
/// (on open, on a fallback, when the output format changes), so a mutex is
/// fine; it is never taken per packet.
#[derive(Clone, Copy, Debug)]
struct Identity {
    backend: &'static str,
    kind: BackendKind,
    pixel_format: Option<PixelFormat>,
    gpu_frames: Option<bool>,
}

/// Shared counters for one stream's decoder.
#[derive(Debug)]
pub(crate) struct DecoderStats {
    media: MediaType,
    /// Changes when another audio track is selected.
    codec: Mutex<CodecId>,
    identity: Mutex<Identity>,
    packets: AtomicU64,
    frames: AtomicU64,
    errors: AtomicU64,
    decode_ns: AtomicU64,
}

impl DecoderStats {
    pub(crate) fn new(
        media: MediaType,
        codec: CodecId,
        backend: &'static str,
        kind: BackendKind,
    ) -> Self {
        Self {
            media,
            codec: Mutex::new(codec),
            identity: Mutex::new(Identity {
                backend,
                kind,
                pixel_format: None,
                gpu_frames: None,
            }),
            packets: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            decode_ns: AtomicU64::new(0),
        }
    }

    pub(crate) fn packet(&self) {
        self.packets.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn frame(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn busy(&self, time: Duration) {
        let ns = u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        self.decode_ns.fetch_add(ns, Ordering::Relaxed);
    }

    /// Records the layout of a decoded video frame. Takes the lock only when
    /// the format or memory differs from what `seen` remembers, which the
    /// caller keeps per thread.
    pub(crate) fn video_frame(&self, frame: &VideoFrame, seen: &mut Option<(PixelFormat, bool)>) {
        let now = (frame.format, matches!(frame.data, FrameData::Gpu(_)));
        if *seen != Some(now) {
            *seen = Some(now);
            let mut id = lock(&self.identity);
            id.pixel_format = Some(now.0);
            id.gpu_frames = Some(now.1);
        }
    }

    /// Records that another backend took over the stream. The pixel format
    /// is unknown again until the new decoder delivers a frame.
    pub(crate) fn switched(&self, backend: &'static str, kind: BackendKind) {
        *lock(&self.identity) = Identity {
            backend,
            kind,
            pixel_format: None,
            gpu_frames: None,
        };
    }

    /// Records that the stream itself changed (another audio track): new
    /// codec and backend, counters from zero.
    pub(crate) fn replaced(&self, codec: CodecId, backend: &'static str, kind: BackendKind) {
        *lock(&self.codec) = codec;
        self.switched(backend, kind);
        for counter in [&self.packets, &self.frames, &self.errors, &self.decode_ns] {
            counter.store(0, Ordering::Relaxed);
        }
    }

    pub(crate) fn snapshot(&self) -> DecoderInfo {
        let id = *lock(&self.identity);
        DecoderInfo {
            media: self.media,
            codec: lock(&self.codec).clone(),
            backend: id.backend,
            kind: id.kind,
            pixel_format: id.pixel_format,
            gpu_frames: id.gpu_frames,
            packets: self.packets.load(Ordering::Relaxed),
            frames: self.frames.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            decode_time: Duration::from_nanos(self.decode_ns.load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_core::Rational;

    fn frame(format: PixelFormat) -> VideoFrame {
        VideoFrame {
            pts: Some(0),
            time_base: Rational::NANOSECOND,
            width: 2,
            height: 2,
            format,
            data: FrameData::Cpu(Vec::new()),
            color: Default::default(),
        }
    }

    #[test]
    fn counts_and_describes_a_decoder() {
        let s = DecoderStats::new(
            MediaType::Video,
            CodecId::H264,
            "test-hw",
            BackendKind::Hardware,
        );
        let mut seen = None;
        for _ in 0..4 {
            s.packet();
            s.frame();
            s.video_frame(&frame(PixelFormat::Nv12), &mut seen);
        }
        s.error();
        s.busy(Duration::from_millis(2));
        let info = s.snapshot();
        assert_eq!(info.packets, 4);
        assert_eq!(info.frames, 4);
        assert_eq!(info.errors, 1);
        assert_eq!(info.pixel_format, Some(PixelFormat::Nv12));
        assert_eq!(info.gpu_frames, Some(false));
        assert_eq!(info.time_per_frame(), Some(Duration::from_micros(500)));
        assert_eq!(
            info.to_string(),
            "video h264 via test-hw (hardware, nv12, system memory): 4 frames, 1 errors, 0.50 ms/frame"
        );
    }

    #[test]
    fn format_changes_are_tracked() {
        let s = DecoderStats::new(MediaType::Video, CodecId::Hevc, "sw", BackendKind::Software);
        let mut seen = None;
        s.video_frame(&frame(PixelFormat::Nv12), &mut seen);
        s.video_frame(&frame(PixelFormat::P010), &mut seen);
        assert_eq!(s.snapshot().pixel_format, Some(PixelFormat::P010));
    }

    #[test]
    fn no_frames_means_no_average() {
        let s = DecoderStats::new(MediaType::Audio, CodecId::Aac, "aac", BackendKind::Software);
        assert_eq!(s.snapshot().time_per_frame(), None);
        assert_eq!(
            s.snapshot().to_string(),
            "audio aac via aac (software): 0 frames, 0 errors"
        );
    }
}
