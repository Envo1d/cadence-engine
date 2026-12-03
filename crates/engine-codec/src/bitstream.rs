//! H.264/HEVC bitstream format conversion.
//!
//! H.264 and HEVC streams are a sequence of NAL units (network abstraction
//! layer units: slices, parameter sets, SEI messages ...). There are two ways
//! to delimit them:
//!
//! * **Annex B** (the "byte stream" format of the standards, used in `.h264`
//!   files and MPEG-TS): each NAL unit is preceded by a start code
//!   `00 00 00 01`. Parameter sets (SPS/PPS, plus VPS for HEVC) are in-band.
//! * **Length-prefixed** ("AVCC"/"HVCC", used by MP4 and Matroska): each NAL
//!   unit is preceded by its size in 1, 2 or 4 bytes, and the parameter sets
//!   live out-of-band in the decoder configuration record (`avcC`/`hvcC`).
//!
//! Most system decoders (Media Foundation, VA-API, NVDEC parsers) expect
//! Annex B, so [`AnnexBConverter`] rewrites length-prefixed packets and
//! re-inserts the parameter sets in front of every keyframe, which also makes
//! every keyframe a valid entry point after a seek.

use crate::{DecodeError, Result};

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// The parts of an `avcC`/`hvcC` record needed to convert packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalConfig {
    /// Size of the NAL length prefix in bytes (1, 2 or 4).
    pub length_size: usize,
    /// VPS/SPS/PPS NAL units in the order they must be sent.
    pub parameter_sets: Vec<Vec<u8>>,
}

fn invalid(msg: &str) -> DecodeError {
    DecodeError::InvalidData(msg.to_owned())
}

struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.data.len() {
            return Err(invalid("truncated decoder configuration record"));
        }
        let (a, b) = self.data.split_at(n);
        self.data = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
}

/// Parses an `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §5.3.3.1).
pub fn parse_avcc(data: &[u8]) -> Result<NalConfig> {
    let mut c = Cursor { data };
    if c.u8()? != 1 {
        return Err(invalid("avcC: unsupported configuration version"));
    }
    c.take(3)?; // profile, compatibility, level
    let length_size = usize::from(c.u8()? & 0x03) + 1;
    let mut parameter_sets = Vec::new();
    let num_sps = c.u8()? & 0x1F;
    for _ in 0..num_sps {
        let len = usize::from(c.u16()?);
        parameter_sets.push(c.take(len)?.to_vec());
    }
    let num_pps = c.u8()?;
    for _ in 0..num_pps {
        let len = usize::from(c.u16()?);
        parameter_sets.push(c.take(len)?.to_vec());
    }
    check_length_size(length_size)?;
    Ok(NalConfig {
        length_size,
        parameter_sets,
    })
}

/// Parses an `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §8.3.3.1).
pub fn parse_hvcc(data: &[u8]) -> Result<NalConfig> {
    let mut c = Cursor { data };
    if c.u8()? != 1 {
        return Err(invalid("hvcC: unsupported configuration version"));
    }
    c.take(20)?; // profile/tier/level, constraint flags, chroma, bit depth, frame rate
    let length_size = usize::from(c.u8()? & 0x03) + 1;
    let num_arrays = c.u8()?;
    let mut parameter_sets = Vec::new();
    for _ in 0..num_arrays {
        c.u8()?; // array_completeness | reserved | NAL_unit_type
        let count = c.u16()?;
        for _ in 0..count {
            let len = usize::from(c.u16()?);
            parameter_sets.push(c.take(len)?.to_vec());
        }
    }
    check_length_size(length_size)?;
    Ok(NalConfig {
        length_size,
        parameter_sets,
    })
}

fn check_length_size(n: usize) -> Result<()> {
    if n == 3 {
        return Err(invalid("3-byte NAL length prefixes are not allowed"));
    }
    Ok(())
}

/// Whether `data` already begins with an Annex B start code.
pub fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&START_CODE)
}

/// Converts packets of one stream to Annex B.
#[derive(Debug, Clone)]
pub struct AnnexBConverter {
    /// `None` when the stream is already Annex B (passthrough).
    config: Option<NalConfig>,
    /// Annex B parameter sets from the configuration, sent before keyframes.
    header: Vec<u8>,
}

impl AnnexBConverter {
    /// A converter for a length-prefixed stream with the given configuration.
    pub fn new(config: NalConfig) -> Self {
        let mut header = Vec::new();
        for ps in &config.parameter_sets {
            header.extend_from_slice(&START_CODE);
            header.extend_from_slice(ps);
        }
        Self {
            config: Some(config),
            header,
        }
    }

    /// A converter for a stream that is already Annex B.
    pub fn passthrough() -> Self {
        Self {
            config: None,
            header: Vec::new(),
        }
    }

    /// Builds the right converter from codec extra data: an `avcC`/`hvcC`
    /// record (first byte 1), Annex B parameter sets, or nothing.
    pub fn from_extra_data(extra: Option<&[u8]>, hevc: bool) -> Result<Self> {
        match extra {
            Some(x) if x.first() == Some(&1) => Ok(Self::new(if hevc {
                parse_hvcc(x)?
            } else {
                parse_avcc(x)?
            })),
            Some(x) if is_annex_b(x) => Ok(Self {
                config: None,
                header: x.to_vec(),
            }),
            _ => Ok(Self::passthrough()),
        }
    }

    /// The Annex B parameter sets (possibly empty).
    pub fn parameter_sets(&self) -> &[u8] {
        &self.header
    }

    /// Converts one packet into `out` (which is cleared first).
    pub fn convert(&self, packet: &[u8], keyframe: bool, out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        if keyframe {
            out.extend_from_slice(&self.header);
        }
        let Some(cfg) = &self.config else {
            out.extend_from_slice(packet);
            return Ok(());
        };
        out.reserve(packet.len() + 16);
        let mut rest = packet;
        while !rest.is_empty() {
            if rest.len() < cfg.length_size {
                return Err(invalid("truncated NAL length prefix"));
            }
            let (len_bytes, tail) = rest.split_at(cfg.length_size);
            let len = len_bytes
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            if len > tail.len() {
                return Err(invalid("NAL unit overruns packet"));
            }
            let (nal, tail) = tail.split_at(len);
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(nal);
            rest = tail;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avcc() -> Vec<u8> {
        let mut v = vec![1, 0x64, 0, 0x1F, 0xFF, 0xE1];
        v.extend_from_slice(&3u16.to_be_bytes());
        v.extend_from_slice(&[0x67, 0xAA, 0xBB]); // SPS
        v.push(1);
        v.extend_from_slice(&2u16.to_be_bytes());
        v.extend_from_slice(&[0x68, 0xCC]); // PPS
        v
    }

    #[test]
    fn parses_avcc() -> Result<()> {
        let c = parse_avcc(&avcc())?;
        assert_eq!(c.length_size, 4);
        assert_eq!(
            c.parameter_sets,
            vec![vec![0x67, 0xAA, 0xBB], vec![0x68, 0xCC]]
        );
        assert!(parse_avcc(&avcc()[..8]).is_err());
        Ok(())
    }

    #[test]
    fn converts_and_inserts_parameter_sets_on_keyframes() -> Result<()> {
        let conv = AnnexBConverter::new(parse_avcc(&avcc())?);
        let packet = [0, 0, 0, 2, 0x65, 0x01, 0, 0, 0, 1, 0x06];
        let mut out = Vec::new();
        conv.convert(&packet, true, &mut out)?;
        assert_eq!(
            out,
            [
                0, 0, 0, 1, 0x67, 0xAA, 0xBB, 0, 0, 0, 1, 0x68, 0xCC, // parameter sets
                0, 0, 0, 1, 0x65, 0x01, 0, 0, 0, 1, 0x06
            ]
        );
        conv.convert(&packet, false, &mut out)?;
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0x01, 0, 0, 0, 1, 0x06]);
        Ok(())
    }

    #[test]
    fn rejects_overrunning_nal() -> Result<()> {
        let conv = AnnexBConverter::new(parse_avcc(&avcc())?);
        let mut out = Vec::new();
        assert!(conv.convert(&[0, 0, 0, 9, 0x65], false, &mut out).is_err());
        assert!(conv.convert(&[0, 0], false, &mut out).is_err());
        Ok(())
    }

    #[test]
    fn extra_data_dispatch() -> Result<()> {
        let annexb = [0, 0, 0, 1, 0x67, 1];
        let c = AnnexBConverter::from_extra_data(Some(&annexb), false)?;
        assert_eq!(c.parameter_sets(), &annexb);
        let mut out = Vec::new();
        c.convert(&[0, 0, 1, 0x65], false, &mut out)?;
        assert_eq!(out, [0, 0, 1, 0x65]);
        Ok(())
    }
}
