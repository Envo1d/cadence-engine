//! Parsers for codec configuration records that more than one container
//! embeds: the AAC AudioSpecificConfig (MP4 `esds`, Matroska `CodecPrivate`)
//! and the Windows WAVEFORMATEX header (WAV `fmt `, Matroska `A_MS/ACM`).
//!
//! Also home to [`SliceReader`], the bounds-checked cursor used by every
//! in-memory parser in this crate.

use engine_media::{AudioParams, CodecId, PcmEncoding};

use crate::{DemuxError, Result};

/// A bounds-checked big/little-endian reader over a byte slice.
///
/// Every read returns `InvalidData` instead of panicking when the slice is
/// too short, which is how malformed files are rejected.
#[derive(Debug, Clone)]
pub(crate) struct SliceReader<'a> {
    data: &'a [u8],
    pos: usize,
    format: &'static str,
}

impl<'a> SliceReader<'a> {
    pub(crate) fn new(data: &'a [u8], format: &'static str) -> Self {
        Self {
            data,
            pos: 0,
            format,
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(DemuxError::invalid(
                self.format,
                format!("need {n} bytes, {} left", self.remaining()),
            ));
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub(crate) fn skip(&mut self, n: usize) -> Result<()> {
        self.bytes(n).map(|_| ())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.bytes(N)?);
        Ok(out)
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }
    pub(crate) fn u16_be(&mut self) -> Result<u16> {
        self.array().map(u16::from_be_bytes)
    }
    pub(crate) fn u16_le(&mut self) -> Result<u16> {
        self.array().map(u16::from_le_bytes)
    }
    pub(crate) fn u32_be(&mut self) -> Result<u32> {
        self.array().map(u32::from_be_bytes)
    }
    pub(crate) fn u32_le(&mut self) -> Result<u32> {
        self.array().map(u32::from_le_bytes)
    }
    pub(crate) fn i32_be(&mut self) -> Result<i32> {
        self.array().map(i32::from_be_bytes)
    }
    pub(crate) fn u64_be(&mut self) -> Result<u64> {
        self.array().map(u64::from_be_bytes)
    }
    pub(crate) fn i64_be(&mut self) -> Result<i64> {
        self.array().map(i64::from_be_bytes)
    }
    pub(crate) fn f64_be(&mut self) -> Result<f64> {
        self.array().map(f64::from_be_bytes)
    }
}

/// Reads an MSB-first bit stream, as used by MPEG audio configuration records.
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read(&mut self, count: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..count {
            let byte = *self.data.get(self.bit / 8)?;
            let b = (byte >> (7 - (self.bit % 8))) & 1;
            v = (v << 1) | u32::from(b);
            self.bit += 1;
        }
        Some(v)
    }
}

const AAC_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// The interesting fields of an MPEG-4 AudioSpecificConfig (ISO/IEC 14496-3 §1.6.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AacConfig {
    /// Audio Object Type of the core codec (2 = LC). For HE-AAC this is the
    /// AOT of the explicitly signalled extension (5 = SBR, 29 = PS).
    pub(crate) object_type: u32,
    /// Output sample rate, i.e. the SBR rate for HE-AAC.
    pub(crate) sample_rate: u32,
    /// 0 means "defined in the program config element", i.e. unknown here.
    pub(crate) channel_config: u32,
}

impl AacConfig {
    pub(crate) fn profile_name(&self) -> &'static str {
        match self.object_type {
            1 => "Main",
            2 => "LC",
            3 => "SSR",
            4 => "LTP",
            5 => "HE-AAC",
            29 => "HE-AACv2",
            23 => "LD",
            39 => "ELD",
            _ => "other",
        }
    }

    /// Channel count from the channel configuration (§1.6.3.4, table 1.19).
    pub(crate) fn channels(&self) -> Option<u16> {
        match self.channel_config {
            1..=6 => Some(self.channel_config as u16),
            7 => Some(8),
            11 => Some(7),
            12 | 14 => Some(8),
            13 => Some(24),
            _ => None,
        }
    }
}

pub(crate) fn parse_aac_config(data: &[u8]) -> Option<AacConfig> {
    let mut br = BitReader::new(data);
    let read_aot = |br: &mut BitReader<'_>| -> Option<u32> {
        let aot = br.read(5)?;
        if aot == 31 {
            Some(32 + br.read(6)?)
        } else {
            Some(aot)
        }
    };
    let read_rate = |br: &mut BitReader<'_>| -> Option<u32> {
        let idx = br.read(4)?;
        if idx == 15 {
            br.read(24)
        } else {
            AAC_SAMPLE_RATES.get(idx as usize).copied()
        }
    };
    let mut object_type = read_aot(&mut br)?;
    let mut sample_rate = read_rate(&mut br)?;
    let channel_config = br.read(4)?;
    if object_type == 5 || object_type == 29 {
        // Explicit hierarchical SBR/PS signalling: the extension sampling
        // frequency is the output rate.
        sample_rate = read_rate(&mut br)?;
        let _core = read_aot(&mut br)?;
    } else {
        object_type = object_type.max(1);
    }
    Some(AacConfig {
        object_type,
        sample_rate,
        channel_config,
    })
}

/// A parsed WAVEFORMATEX / WAVEFORMATEXTENSIBLE structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WaveFormat {
    pub(crate) codec: CodecId,
    pub(crate) audio: AudioParams,
    pub(crate) block_align: u16,
    pub(crate) byte_rate: u32,
    /// Bytes following the structure (`cbSize` extension), e.g. MP3 or AAC config.
    pub(crate) extra: Vec<u8>,
}

const WAVE_FORMAT_PCM: u16 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_ALAW: u16 = 0x0006;
const WAVE_FORMAT_MULAW: u16 = 0x0007;
const WAVE_FORMAT_MPEG: u16 = 0x0050;
const WAVE_FORMAT_MPEGLAYER3: u16 = 0x0055;
const WAVE_FORMAT_AAC: u16 = 0x00FF;
const WAVE_FORMAT_MPEG_HEAAC: u16 = 0x1610;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Parses a little-endian WAVEFORMATEX (at least 16 bytes).
pub(crate) fn parse_wave_format(data: &[u8], format: &'static str) -> Result<WaveFormat> {
    let mut r = SliceReader::new(data, format);
    let mut tag = r.u16_le()?;
    let channels = r.u16_le()?;
    let sample_rate = r.u32_le()?;
    let byte_rate = r.u32_le()?;
    let block_align = r.u16_le()?;
    let bits = r.u16_le()?;
    let mut extra = Vec::new();
    if r.remaining() >= 2 {
        let cb_size = usize::from(r.u16_le()?).min(r.remaining());
        let ext = r.bytes(cb_size)?;
        if tag == WAVE_FORMAT_EXTENSIBLE && ext.len() >= 22 {
            // wValidBitsPerSample(2) dwChannelMask(4) SubFormat GUID(16):
            // the first two bytes of the GUID are the real format tag.
            tag = u16::from_le_bytes([ext[6], ext[7]]);
        } else {
            extra = ext.to_vec();
        }
    }
    if channels == 0 || sample_rate == 0 {
        return Err(DemuxError::invalid(format, "zero channels or sample rate"));
    }
    let pcm = |e| CodecId::Pcm(e);
    let codec = match (tag, bits) {
        (WAVE_FORMAT_PCM, 8) => pcm(PcmEncoding::U8),
        (WAVE_FORMAT_PCM, 16) => pcm(PcmEncoding::S16Le),
        (WAVE_FORMAT_PCM, 24) => pcm(PcmEncoding::S24Le),
        (WAVE_FORMAT_PCM, 32) => pcm(PcmEncoding::S32Le),
        (WAVE_FORMAT_IEEE_FLOAT, 32) => pcm(PcmEncoding::F32Le),
        (WAVE_FORMAT_IEEE_FLOAT, 64) => pcm(PcmEncoding::F64Le),
        (WAVE_FORMAT_ALAW, _) => pcm(PcmEncoding::ALaw),
        (WAVE_FORMAT_MULAW, _) => pcm(PcmEncoding::MuLaw),
        (WAVE_FORMAT_MPEGLAYER3, _) => CodecId::Mp3,
        (WAVE_FORMAT_MPEG, _) => CodecId::Mp2,
        (WAVE_FORMAT_AAC | WAVE_FORMAT_MPEG_HEAAC, _) => CodecId::Aac,
        (WAVE_FORMAT_PCM | WAVE_FORMAT_IEEE_FLOAT, b) => {
            return Err(DemuxError::unsupported(
                format,
                format!("{b}-bit PCM (format tag {tag:#06x})"),
            ));
        }
        (other, _) => CodecId::Unknown(format!("wav:{other:#06x}")),
    };
    let bits_per_sample = match &codec {
        CodecId::Pcm(e) => Some(e.bits_per_sample()),
        _ => None,
    };
    Ok(WaveFormat {
        codec,
        audio: AudioParams {
            sample_rate,
            channels,
            bits_per_sample,
        },
        block_align,
        byte_rate,
        extra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_lc_config() {
        // AOT 2, 44.1 kHz (index 4), stereo.
        let cfg = parse_aac_config(&[0x12, 0x10]);
        assert_eq!(
            cfg,
            Some(AacConfig {
                object_type: 2,
                sample_rate: 44100,
                channel_config: 2
            })
        );
        assert_eq!(cfg.and_then(|c| c.channels()), Some(2));
    }

    #[test]
    fn he_aac_config_reports_output_rate() {
        // AOT 5 (SBR), core 24 kHz (idx 6), stereo, ext 48 kHz (idx 3), core AOT 2.
        // bits: 00101 0110 0010 0011 00010 + padding
        let cfg = parse_aac_config(&[0x2B, 0x11, 0x88, 0x00]);
        assert_eq!(
            cfg.map(|c| (c.object_type, c.sample_rate)),
            Some((5, 48000))
        );
    }

    #[test]
    fn truncated_aac_config_is_none() {
        assert_eq!(parse_aac_config(&[0x12]), None);
    }

    #[test]
    fn wave_format_extensible_uses_subformat() -> Result<()> {
        let mut d = Vec::new();
        d.extend_from_slice(&0xFFFEu16.to_le_bytes());
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&48000u32.to_le_bytes());
        d.extend_from_slice(&(48000u32 * 8).to_le_bytes());
        d.extend_from_slice(&8u16.to_le_bytes());
        d.extend_from_slice(&32u16.to_le_bytes());
        d.extend_from_slice(&22u16.to_le_bytes());
        d.extend_from_slice(&32u16.to_le_bytes()); // valid bits
        d.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        d.extend_from_slice(&[0x03, 0x00]); // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        d.extend_from_slice(&[0; 14]);
        let wf = parse_wave_format(&d, "WAV")?;
        assert_eq!(wf.codec, CodecId::Pcm(PcmEncoding::F32Le));
        assert_eq!(wf.audio.channels, 2);
        Ok(())
    }
}
