//! Media inspection: everything a "media info" tool shows about a file.
//!
//! [`probe_file`] opens a file through `engine-demux` and returns a
//! [`MediaInfo`] snapshot. By default only headers are read, which is fast
//! even for huge files. With [`ProbeOptions::scan_packets`] the whole file is
//! walked once to fill in what headers may lack (per-stream duration, packet
//! count and bit rate are often absent in Matroska, for example).

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use engine_core::rescale;
use engine_demux::{DemuxError, Demuxer};
use engine_io::{FileSource, MediaSource};
use engine_media::{ContainerFormat, StreamInfo, Tags};

/// Errors from probing a file.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error(transparent)]
    Demux(#[from] DemuxError),
    #[error("cannot open file: {0}")]
    Io(#[from] std::io::Error),
}

/// Options for [`probe_file`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ProbeOptions {
    /// Read every packet to compute exact per-stream statistics.
    pub scan_packets: bool,
}

/// Measured statistics for one stream, filled when packets were scanned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub packets: u64,
    pub bytes: u64,
    pub keyframes: u64,
}

/// A description of a media file.
#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub format: ContainerFormat,
    pub file_size: Option<u64>,
    pub duration: Option<Duration>,
    /// Overall bit rate in bits per second: file size over duration.
    pub bit_rate: Option<u64>,
    pub streams: Vec<StreamInfo>,
    /// Present only when [`ProbeOptions::scan_packets`] was set. Same order as `streams`.
    pub stats: Option<Vec<StreamStats>>,
    pub tags: Tags,
}

/// Probes a local file.
pub fn probe_file(path: impl AsRef<Path>, options: ProbeOptions) -> Result<MediaInfo, ProbeError> {
    let source = FileSource::open(path)?;
    let size = source.byte_len();
    let demuxer = engine_demux::open(Box::new(source))?;
    probe_demuxer(demuxer, size, options)
}

/// Builds a [`MediaInfo`] from an already opened demuxer.
pub fn probe_demuxer(
    mut demuxer: Box<dyn Demuxer>,
    file_size: Option<u64>,
    options: ProbeOptions,
) -> Result<MediaInfo, ProbeError> {
    let mut streams = demuxer.streams().to_vec();
    let mut duration = demuxer.duration();
    let tags = demuxer.tags().clone();
    let format = demuxer.format();

    let stats = if options.scan_packets {
        let stats = scan(&mut *demuxer, &mut streams)?;
        if duration.is_none() {
            duration = streams.iter().filter_map(StreamInfo::duration_as).max();
        }
        Some(stats)
    } else {
        None
    };

    let bit_rate = match (file_size, duration) {
        (Some(size), Some(d)) if d.as_nanos() > 0 => {
            Some((u128::from(size) * 8 * 1_000_000_000 / d.as_nanos()) as u64)
        }
        _ => None,
    };

    Ok(MediaInfo {
        format,
        file_size,
        duration,
        bit_rate,
        streams,
        stats,
        tags,
    })
}

/// Reads all packets, accumulating statistics and filling missing stream fields.
fn scan(
    demuxer: &mut dyn Demuxer,
    streams: &mut [StreamInfo],
) -> Result<Vec<StreamStats>, ProbeError> {
    let mut stats = vec![StreamStats::default(); streams.len()];
    // (min pts, max end) per stream, in stream ticks.
    let mut span: HashMap<usize, (i64, i64)> = HashMap::new();
    while let Some(p) = demuxer.read_packet()? {
        let Some(st) = stats.get_mut(p.stream_index) else {
            continue;
        };
        st.packets += 1;
        st.bytes += p.data.len() as u64;
        st.keyframes += u64::from(p.is_keyframe);
        if let Some(pts) = p.pts {
            let tb = streams[p.stream_index].time_base;
            let pts = rescale(pts, p.time_base, tb);
            let end = pts + p.duration.map_or(0, |d| rescale(d, p.time_base, tb));
            let e = span.entry(p.stream_index).or_insert((pts, end));
            e.0 = e.0.min(pts);
            e.1 = e.1.max(end);
        }
    }
    for (i, s) in streams.iter_mut().enumerate() {
        if let Some(&(start, end)) = span.get(&i) {
            if s.start_time.is_none() {
                s.start_time = Some(start);
            }
            if s.duration.is_none() && end > start {
                s.duration = Some(end - start);
            }
        }
        if s.packet_count.is_none() {
            s.packet_count = Some(stats[i].packets);
        }
        if s.codec.bit_rate.is_none() {
            if let Some(d) = s.duration_as().filter(|d| !d.is_zero()) {
                s.codec.bit_rate =
                    Some((u128::from(stats[i].bytes) * 8 * 1_000_000_000 / d.as_nanos()) as u64);
            }
        }
    }
    Ok(stats)
}
