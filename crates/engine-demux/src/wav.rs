//! RIFF/WAVE demuxer.
//!
//! A WAV file is a RIFF container: a sequence of `(id, size, payload)` chunks.
//! `fmt ` describes the audio, `data` holds it, and an optional `LIST/INFO`
//! chunk carries tags. PCM data has no frame structure, so packets are cut at
//! fixed sizes; timestamps count sample frames (time base `1/sample_rate`).

use std::io::SeekFrom;
use std::time::Duration;

use engine_core::Rational;
use engine_io::{MediaSource, ReadBytesExt};
use engine_media::{
    CodecId, CodecParameters, ContainerFormat, MediaParams, Packet, StreamInfo, TagKey, Tags,
};

use crate::codec_config::{WaveFormat, parse_wave_format};
use crate::{DemuxError, Demuxer, Result};

const FMT: &str = "WAV";

/// Sample frames per PCM packet: ~21 ms at 48 kHz. Small enough for low
/// output latency, large enough that per-packet overhead is negligible.
const PCM_FRAMES_PER_PACKET: u64 = 1024;
/// Bytes per packet for compressed payloads stored in WAV (e.g. MP3).
const COMPRESSED_PACKET_BYTES: u64 = 4096;

pub(crate) struct WavDemuxer {
    source: Box<dyn MediaSource>,
    streams: Vec<StreamInfo>,
    tags: Tags,
    data_start: u64,
    data_len: u64,
    /// Bytes per sample frame for PCM; `None` for compressed payloads.
    frame_bytes: Option<u64>,
    /// Read position relative to `data_start`.
    offset: u64,
}

impl std::fmt::Debug for WavDemuxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WavDemuxer")
            .field("data_start", &self.data_start)
            .field("data_len", &self.data_len)
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}

impl WavDemuxer {
    pub(crate) fn open(mut source: Box<dyn MediaSource>) -> Result<Self> {
        let file_len = source.byte_len();
        source.seek(SeekFrom::Start(0))?;
        let riff: [u8; 4] = source.read_byte_array()?;
        let _riff_size = source.read_u32_le()?;
        let wave: [u8; 4] = source.read_byte_array()?;
        // RF64 (EBU Tech 3306) and BW64 (ITU-R BS.2088) are WAV with 64-bit
        // sizes: chunks larger than 4 GiB store 0xFFFFFFFF and take their
        // real size from the `ds64` chunk that must come first.
        let is_64 = matches!(&riff, b"RF64" | b"BW64");
        if !(is_64 || &riff == b"RIFF") || &wave != b"WAVE" {
            return Err(DemuxError::invalid(FMT, "missing RIFF/WAVE header"));
        }
        let mut ds64 = Ds64::default();

        let mut wave_format: Option<WaveFormat> = None;
        let mut data: Option<(u64, u64)> = None;
        let mut tags = Tags::new();

        // Walk the chunk list. A truncated trailing chunk header ends the walk.
        while let Ok(id) = source.read_byte_array::<4>() {
            let Ok(size) = source.read_u32_le() else {
                break;
            };
            let size = if is_64 && size == u32::MAX {
                ds64.size_of(&id).unwrap_or(u64::from(size))
            } else {
                u64::from(size)
            };
            let start = source.position()?;
            match &id {
                b"ds64" if is_64 => {
                    if size < 24 {
                        return Err(DemuxError::invalid(FMT, "ds64 chunk shorter than 24 bytes"));
                    }
                    let raw = source.read_vec(size)?;
                    ds64 = Ds64::parse(&raw);
                }
                b"fmt " => {
                    if size < 16 {
                        return Err(DemuxError::invalid(FMT, "fmt chunk shorter than 16 bytes"));
                    }
                    let raw = source.read_vec(size)?;
                    wave_format = Some(parse_wave_format(&raw, FMT)?);
                }
                b"data" => {
                    // Writers that stream WAV often leave the size as 0 or
                    // 0xFFFFFFFF (or an RF64 ds64 size of 0); trust the file
                    // length in that case.
                    let available = file_len.map_or(size, |l| l.saturating_sub(start));
                    let len = if size == 0 || size == u64::from(u32::MAX) {
                        available
                    } else {
                        size.min(available)
                    };
                    data = Some((start, len));
                }
                b"LIST" if size >= 4 => {
                    let raw = source.read_vec(size)?;
                    if raw.starts_with(b"INFO") {
                        parse_info(&raw[4..], &mut tags);
                    }
                }
                _ => {}
            }
            // Chunks are padded to an even size.
            let next = start + size + (size & 1);
            if file_len.is_some_and(|l| next >= l) {
                break;
            }
            source.seek(SeekFrom::Start(next))?;
        }

        let wf = wave_format.ok_or_else(|| DemuxError::invalid(FMT, "no fmt chunk"))?;
        let (data_start, mut data_len) =
            data.ok_or_else(|| DemuxError::invalid(FMT, "no data chunk"))?;

        let sample_rate = u64::from(wf.audio.sample_rate);
        let time_base = Rational::per_second(sample_rate)
            .ok_or_else(|| DemuxError::invalid(FMT, "zero sample rate"))?;

        let frame_bytes = match wf.codec {
            CodecId::Pcm(_) => {
                if wf.block_align == 0 {
                    return Err(DemuxError::invalid(FMT, "zero block align for PCM"));
                }
                let fb = u64::from(wf.block_align);
                // Ignore a trailing partial frame.
                data_len -= data_len % fb;
                Some(fb)
            }
            _ => None,
        };

        let mut codec = CodecParameters::new(wf.codec.clone());
        codec.params = MediaParams::Audio(wf.audio);
        codec.bit_rate = (wf.byte_rate > 0).then(|| u64::from(wf.byte_rate) * 8);
        if !wf.extra.is_empty() {
            codec.extra_data = Some(wf.extra.into());
        }

        let mut stream = StreamInfo::new(0, codec, time_base);
        stream.start_time = Some(0);
        stream.is_default = true;
        match frame_bytes {
            Some(fb) => {
                let frames = data_len / fb;
                stream.duration = i64::try_from(frames).ok();
                stream.packet_count = Some(frames.div_ceil(PCM_FRAMES_PER_PACKET));
            }
            None if wf.byte_rate > 0 => {
                // Constant-bitrate estimate for compressed payloads.
                stream.duration =
                    i64::try_from(data_len * sample_rate / u64::from(wf.byte_rate)).ok();
            }
            None => {}
        }

        source.seek(SeekFrom::Start(data_start))?;
        Ok(Self {
            source,
            streams: vec![stream],
            tags,
            data_start,
            data_len,
            frame_bytes,
            offset: 0,
        })
    }
}

/// The RF64/BW64 `ds64` chunk: 64-bit sizes for chunks whose 32-bit size
/// field holds 0xFFFFFFFF.
#[derive(Debug, Default)]
struct Ds64 {
    data_size: Option<u64>,
    /// `(chunk id, size)` for chunks other than `data`.
    table: Vec<([u8; 4], u64)>,
}

impl Ds64 {
    /// Parses `riffSize, dataSize, sampleCount (u64), tableLength (u32)` and
    /// the table that follows. A short table is read as far as it goes.
    fn parse(raw: &[u8]) -> Self {
        let u64_at = |at: usize| {
            raw.get(at..at + 8)
                .and_then(|b| b.try_into().ok())
                .map(u64::from_le_bytes)
        };
        let data_size = u64_at(8).filter(|&s| s > 0);
        let entries = raw
            .get(24..28)
            .and_then(|b| b.try_into().ok())
            .map_or(0, u32::from_le_bytes) as usize;
        let table = raw
            .get(28..)
            .unwrap_or_default()
            .as_chunks::<12>()
            .0
            .iter()
            .take(entries)
            .filter_map(|e| {
                let (id, size) = e.split_first_chunk::<4>()?;
                Some((*id, u64::from_le_bytes(size.try_into().ok()?)))
            })
            .collect();
        Self { data_size, table }
    }

    fn size_of(&self, id: &[u8; 4]) -> Option<u64> {
        if id == b"data" {
            return self.data_size;
        }
        self.table.iter().find(|(i, _)| i == id).map(|&(_, s)| s)
    }
}

fn parse_info(mut data: &[u8], tags: &mut Tags) {
    while data.len() >= 8 {
        let id = [data[0], data[1], data[2], data[3]];
        let size = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
        let body = &data[8..];
        if size > body.len() {
            break;
        }
        let value = String::from_utf8_lossy(&body[..size]);
        let key = match &id {
            b"INAM" => TagKey::Title,
            b"IART" => TagKey::Artist,
            b"IPRD" => TagKey::Album,
            b"IGNR" => TagKey::Genre,
            b"ICRD" => TagKey::Date,
            b"ICMT" => TagKey::Comment,
            b"ICOP" => TagKey::Copyright,
            b"ISFT" => TagKey::Encoder,
            b"ITRK" | b"IPRT" => TagKey::TrackNumber,
            _ => TagKey::Other(String::from_utf8_lossy(&id).into_owned()),
        };
        tags.push(key, value);
        let advance = size + (size & 1);
        data = body.get(advance..).unwrap_or_default();
    }
}

impl Demuxer for WavDemuxer {
    fn format(&self) -> ContainerFormat {
        ContainerFormat::Wav
    }

    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn tags(&self) -> &Tags {
        &self.tags
    }

    fn duration(&self) -> Option<Duration> {
        self.streams[0].duration_as()
    }

    fn read_packet(&mut self) -> Result<Option<Packet>> {
        let remaining = self.data_len - self.offset;
        if remaining == 0 {
            return Ok(None);
        }
        let stream = &self.streams[0];
        let (len, pts, duration) = match self.frame_bytes {
            Some(fb) => {
                let len = remaining.min(PCM_FRAMES_PER_PACKET * fb);
                (len, Some(self.offset / fb), Some(len / fb))
            }
            None => {
                let len = remaining.min(COMPRESSED_PACKET_BYTES);
                (len, (self.offset == 0).then_some(0), None)
            }
        };
        let byte_pos = self.data_start + self.offset;
        let data = self.source.read_vec(len)?;
        self.offset += len;
        Ok(Some(Packet {
            stream_index: 0,
            pts: pts.and_then(|p| i64::try_from(p).ok()),
            dts: pts.and_then(|p| i64::try_from(p).ok()),
            duration: duration.and_then(|d| i64::try_from(d).ok()),
            time_base: stream.time_base,
            is_keyframe: true,
            byte_pos: Some(byte_pos),
            discard_padding: Duration::ZERO,
            data,
        }))
    }

    fn seek(&mut self, target: Duration) -> Result<()> {
        let Some(fb) = self.frame_bytes else {
            return Err(DemuxError::unsupported(
                FMT,
                "seeking in compressed WAV payloads",
            ));
        };
        let frame = u64::try_from(self.streams[0].time_base.duration_to_ticks(target)).unwrap_or(0);
        self.offset = frame.saturating_mul(fb).min(self.data_len);
        self.source
            .seek(SeekFrom::Start(self.data_start + self.offset))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_media::PcmEncoding;
    use std::io::Cursor;

    /// Builds a 16-bit PCM WAV with `frames` stereo frames and optional tags.
    pub(crate) fn build_wav(sample_rate: u32, frames: u32, with_info: bool) -> Vec<u8> {
        let channels = 2u16;
        let block_align = channels * 2;
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&sample_rate.to_le_bytes());
        fmt.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
        fmt.extend_from_slice(&block_align.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());

        let data: Vec<u8> = (0..frames * u32::from(block_align))
            .map(|i| (i % 251) as u8)
            .collect();

        let mut body = b"WAVE".to_vec();
        let mut chunk = |id: &[u8; 4], payload: &[u8]| {
            body.extend_from_slice(id);
            body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            body.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                body.push(0);
            }
        };
        chunk(b"fmt ", &fmt);
        chunk(b"data", &data);
        if with_info {
            let mut info = b"INFO".to_vec();
            info.extend_from_slice(b"INAM");
            info.extend_from_slice(&5u32.to_le_bytes());
            info.extend_from_slice(b"Tone\0\0"); // odd size + pad
            chunk(b"LIST", &info);
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn open(bytes: Vec<u8>) -> Result<WavDemuxer> {
        WavDemuxer::open(Box::new(Cursor::new(bytes)))
    }

    #[test]
    fn parses_header_tags_and_duration() -> Result<()> {
        let d = open(build_wav(8000, 8000, true))?;
        let s = &d.streams()[0];
        assert_eq!(s.codec.codec, CodecId::Pcm(PcmEncoding::S16Le));
        assert_eq!(
            s.codec.audio().map(|a| (a.sample_rate, a.channels)),
            Some((8000, 2))
        );
        assert_eq!(s.codec.bit_rate, Some(8000 * 4 * 8));
        assert_eq!(d.duration(), Some(Duration::from_secs(1)));
        assert_eq!(d.tags().get(&TagKey::Title), Some("Tone"));
        Ok(())
    }

    #[test]
    fn packets_cover_all_frames_with_contiguous_pts() -> Result<()> {
        let mut d = open(build_wav(8000, 2500, false))?;
        let mut next = 0;
        let mut total = 0;
        while let Some(p) = d.read_packet()? {
            assert_eq!(p.pts, Some(next));
            let frames = p.data.len() as i64 / 4;
            assert_eq!(p.duration, Some(frames));
            next += frames;
            total += p.data.len();
        }
        assert_eq!(next, 2500);
        assert_eq!(total, 2500 * 4);
        Ok(())
    }

    #[test]
    fn seek_lands_on_exact_frame() -> Result<()> {
        let mut d = open(build_wav(8000, 8000, false))?;
        d.seek(Duration::from_millis(500))?;
        let p = d
            .read_packet()?
            .ok_or_else(|| DemuxError::invalid(FMT, "eof"))?;
        assert_eq!(p.pts, Some(4000));
        d.seek(Duration::from_secs(10))?;
        assert!(d.read_packet()?.is_none());
        Ok(())
    }

    #[test]
    fn truncated_data_chunk_is_clamped_to_file() -> Result<()> {
        let mut bytes = build_wav(8000, 1000, false);
        bytes.truncate(bytes.len() - 401); // cut mid-frame
        let d = open(bytes)?;
        assert_eq!(d.streams()[0].duration, Some(899));
        Ok(())
    }

    /// Rewrites [`build_wav`] output as RF64: `ds64` after `WAVE`, and the
    /// RIFF and data sizes set to 0xFFFFFFFF.
    fn to_rf64(wav: &[u8], data_size: u64) -> Vec<u8> {
        let mut ds64 = Vec::new();
        ds64.extend_from_slice(&(wav.len() as u64 + 28).to_le_bytes());
        ds64.extend_from_slice(&data_size.to_le_bytes());
        ds64.extend_from_slice(&0u64.to_le_bytes());
        ds64.extend_from_slice(&0u32.to_le_bytes());

        let mut out = b"RF64".to_vec();
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"ds64");
        out.extend_from_slice(&(ds64.len() as u32).to_le_bytes());
        out.extend_from_slice(&ds64);
        // fmt chunk (8 + 16 bytes) unchanged, then the data chunk header.
        out.extend_from_slice(&wav[12..36]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&wav[44..]);
        out
    }

    #[test]
    fn reads_rf64_sizes_from_ds64() -> Result<()> {
        let wav = build_wav(8000, 1000, false);
        // ds64 says 600 frames: the data size comes from ds64, not the file.
        let mut d = open(to_rf64(&wav, 600 * 4))?;
        assert_eq!(d.streams()[0].duration, Some(600));
        let mut frames = 0;
        while let Some(p) = d.read_packet()? {
            frames += p.data.len() / 4;
        }
        assert_eq!(frames, 600);
        // A ds64 data size of 0 (still being written) falls back to the file.
        let d = open(to_rf64(&wav, 0))?;
        assert_eq!(d.streams()[0].duration, Some(1000));
        Ok(())
    }

    #[test]
    fn rejects_garbage() {
        assert!(open(b"RIFF\0\0\0\0WAVE".to_vec()).is_err());
        assert!(open(b"RIFX\0\0\0\0WAVEfmt ".to_vec()).is_err());
    }
}
