//! Container demuxers: they split a media file into per-stream [`Packet`]s.
//!
//! A *container* (MP4, Matroska, WAV) is a file format that stores one or
//! more *elementary streams* (an H.264 video track, an AAC audio track, ...)
//! together with timing and metadata. Demuxing means reading that structure
//! and handing out the compressed packets of each stream in a sensible order,
//! without decoding them. Decoding is a separate concern (`engine-codec`).
//!
//! All demuxers are written from scratch against the specifications,
//! with no external parsing dependencies (`miniz_oxide` only inflates
//! zlib-compressed Matroska tracks):
//!
//! | Format | Spec | Notes |
//! |---|---|---|
//! | WAV | RIFF/WAVE, `WAVE_FORMAT_EXTENSIBLE`, RF64/BW64 | |
//! | MP4 | ISO/IEC 14496-12 / -14 | fragmented MP4 (`moof`) is merged into flat sample tables on open |
//! | Matroska / WebM | RFC 9559 | header stripping and zlib track compression; bzip2/LZO and encryption not supported |
//! | Ogg | RFC 3533, RFC 7845, Vorbis I | Vorbis, Opus and FLAC streams; chained files not supported |
//! | FLAC | RFC 9639 | ID3v2 tags before `fLaC` are skipped |
//! | MPEG audio (`.mp3`, `.mp2`) | ISO/IEC 11172-3, 13818-3 | Xing/Info, VBRI and LAME gapless headers; ID3v2 tags; free format not supported |
//! | ADTS AAC (`.aac`) | ISO/IEC 13818-7 | channel configuration 0 (PCE layouts) not supported |
//!
//! Start with [`open_file`] (or [`open`] for any [`MediaSource`]).

mod codec_config;
mod detect;
mod elementary;
mod error;
mod flac;
mod mkv;
mod mp4;
mod ogg;
mod wav;
mod xiph;

use std::io::SeekFrom;
use std::path::Path;
use std::time::Duration;

use engine_io::{FileSource, MediaSource, ReadBytesExt, Source};
use engine_media::{ContainerFormat, MediaType, Packet, StreamInfo, Tags};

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

    /// Asks for the data of `only` one kind of stream, or of all with
    /// `None` (the default): for reading something sparse, such as
    /// subtitles, without reading the picture and sound around it.
    ///
    /// Packets of the other streams still arrive and tell how far the file
    /// has been read, but their `data` may be empty, their `is_keyframe`
    /// and `duration` unset and the frames of one block merged; do not
    /// decode them. After a seek they may start before the keyframe.
    /// Demuxers of formats without subtitles ignore this.
    fn read_data_of(&mut self, only: Option<MediaType>) {
        let _ = only;
    }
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
    // FLAC files may start with an ID3v2 tag; formats are detected after it.
    let start = id3v2_size(&read_probe(&mut *source, 0)?);
    let probe = read_probe(&mut *source, start)?;
    source.seek(SeekFrom::Start(0))?;
    match detect_format(&probe) {
        Some(ContainerFormat::Flac) => Ok(Box::new(flac::FlacDemuxer::open(source, start)?)),
        Some(f @ (ContainerFormat::Mp3 | ContainerFormat::Adts)) => Ok(Box::new(
            elementary::ElementaryDemuxer::open(source, f, start)?,
        )),
        _ if start > 0 => Err(DemuxError::UnknownFormat),
        Some(ContainerFormat::Ogg) => Ok(Box::new(ogg::OggDemuxer::open(source)?)),
        Some(ContainerFormat::Wav) => Ok(Box::new(wav::WavDemuxer::open(source)?)),
        Some(ContainerFormat::Mp4) => Ok(Box::new(mp4::Mp4Demuxer::open(source)?)),
        Some(ContainerFormat::Matroska | ContainerFormat::WebM) => {
            Ok(Box::new(mkv::MkvDemuxer::open(source)?))
        }
        _ => Err(DemuxError::UnknownFormat),
    }
}

fn read_probe(source: &mut dyn MediaSource, at: u64) -> Result<Vec<u8>> {
    source.seek(SeekFrom::Start(at))?;
    let len = source.byte_len().map_or(PROBE_SIZE as u64, |l| {
        l.saturating_sub(at).min(PROBE_SIZE as u64)
    });
    Ok(source.read_vec(len)?)
}

/// Total size of an ID3v2 tag at the start of `probe` (0 if none): a
/// 10-byte header with a 28-bit "syncsafe" size, plus a 10-byte footer
/// when flagged.
fn id3v2_size(probe: &[u8]) -> u64 {
    match probe {
        [b'I', b'D', b'3', _, _, flags, s @ ..]
            if s.len() >= 4 && s[..4].iter().all(|b| b & 0x80 == 0) =>
        {
            let size = s[..4].iter().fold(0u64, |a, &b| (a << 7) | u64::from(b));
            10 + size + if flags & 0x10 != 0 { 10 } else { 0 }
        }
        _ => 0,
    }
}
