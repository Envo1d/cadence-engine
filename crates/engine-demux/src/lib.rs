//! Container demuxers: they split a media file into per-stream [`Packet`]s.
//!
//! A *container* (MP4, Matroska, WAV) is a file format that stores one or
//! more *elementary streams* (an H.264 video track, an AAC audio track, ...)
//! together with timing and metadata. Demuxing means reading that structure
//! and handing out the compressed packets of each stream in a sensible order,
//! without decoding them. Decoding is a separate concern (`engine-codec`).
//!
//! All three demuxers are written from scratch against the specifications,
//! with no external parsing dependencies:
//!
//! | Format | Spec | Notes |
//! |---|---|---|
//! | WAV | RIFF/WAVE, `WAVE_FORMAT_EXTENSIBLE` | RF64 not yet supported |
//! | MP4 | ISO/IEC 14496-12 / -14 | fragmented MP4 (`moof`) not yet supported |
//! | Matroska / WebM | RFC 9559 | zlib/bzip2/LZO track compression and encryption not supported |
//!
//! Start with [`open_file`] (or [`open`] for any [`MediaSource`]).

mod codec_config;
mod detect;
mod error;
mod mkv;
mod mp4;
mod wav;

use std::io::SeekFrom;
use std::path::Path;
use std::time::Duration;

use engine_io::{FileSource, MediaSource, ReadBytesExt, Source};
use engine_media::{ContainerFormat, Packet, StreamInfo, Tags};

pub use detect::detect_format;
pub use error::{DemuxError, Result};

/// Number of leading bytes inspected to recognise a container.
pub const PROBE_SIZE: usize = 64;

/// A container demuxer. One instance owns one open source.
///
/// Implementations are `Send` so that a demuxer can run on its own thread;
/// they are not `Sync` because reading mutates the source position.
pub trait Demuxer: Send + std::fmt::Debug {
    /// The recognised container format.
    fn format(&self) -> ContainerFormat;

    /// All streams, indexed by [`StreamInfo::index`] (equal to the position
    /// in this slice).
    fn streams(&self) -> &[StreamInfo];

    /// Container-level metadata (stream-level tags live in [`StreamInfo::tags`]).
    fn tags(&self) -> &Tags;

    /// Total playable duration, if the container declares or implies one.
    fn duration(&self) -> Option<Duration>;

    /// Returns the next packet in file order, or `Ok(None)` at end of file.
    ///
    /// Packets of different streams are interleaved as stored. Within one
    /// stream they arrive in decode order.
    fn read_packet(&mut self) -> Result<Option<Packet>>;

    /// Repositions the demuxer near `target`.
    ///
    /// After a successful seek the next video packet (if there is a video
    /// stream) is a keyframe at or before `target`, and other streams resume
    /// at or before the same point. The caller is expected to decode and
    /// discard frames that precede `target` if it needs an exact position.
    /// Seeking past the end leaves the demuxer at end of file.
    fn seek(&mut self, target: Duration) -> Result<()>;
}

/// Opens a local file and returns a demuxer for its detected format.
pub fn open_file(path: impl AsRef<Path>) -> Result<Box<dyn Demuxer>> {
    open(Box::new(FileSource::open(path)?))
}

/// Opens a [`Source`] and returns a demuxer for its detected format.
pub fn open_source(source: &Source) -> Result<Box<dyn Demuxer>> {
    open(source.open()?)
}

/// Detects the format of `source` and returns the matching demuxer.
pub fn open(mut source: Box<dyn MediaSource>) -> Result<Box<dyn Demuxer>> {
    source.seek(SeekFrom::Start(0))?;
    let probe = source.read_vec(
        source
            .byte_len()
            .map_or(PROBE_SIZE as u64, |l| l.min(PROBE_SIZE as u64)),
    )?;
    source.seek(SeekFrom::Start(0))?;
    match detect_format(&probe) {
        Some(ContainerFormat::Wav) => Ok(Box::new(wav::WavDemuxer::open(source)?)),
        Some(ContainerFormat::Mp4) => Ok(Box::new(mp4::Mp4Demuxer::open(source)?)),
        Some(ContainerFormat::Matroska | ContainerFormat::WebM) => {
            Ok(Box::new(mkv::MkvDemuxer::open(source)?))
        }
        None => Err(DemuxError::UnknownFormat),
    }
}
