//! EBML primitives (RFC 8794): variable-length integers and element values.
//!
//! Every Matroska element is `ID | size | payload`. Both ID and size are
//! "VINTs": the number of leading zero bits in the first byte gives the
//! total length (1-8 bytes). IDs keep their length marker bit; sizes drop it.
//! A size whose value bits are all ones means "unknown size", used by live
//! writers for Segment and Cluster.

use engine_io::{MediaSource, ReadBytesExt};

use crate::codec_config::SliceReader;
use crate::{DemuxError, Result};

pub(super) const FMT: &str = "Matroska";

/// Reads an element ID from a stream (marker bit kept, 1-4 bytes).
pub(super) fn read_id(src: &mut dyn MediaSource) -> Result<u32> {
    let first = src.read_u8()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return Err(DemuxError::invalid(
            FMT,
            format!("invalid element ID byte {first:#04x}"),
        ));
    }
    let mut id = u32::from(first);
    for _ in 1..len {
        id = (id << 8) | u32::from(src.read_u8()?);
    }
    Ok(id)
}

/// Reads an element data size from a stream. `None` means unknown size.
pub(super) fn read_size(src: &mut dyn MediaSource) -> Result<Option<u64>> {
    let first = src.read_u8()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return Err(DemuxError::invalid(
            FMT,
            "invalid element size (zero first byte)",
        ));
    }
    let mut value = u64::from(first) & (0xFF >> len);
    let mut all_ones = value == (0xFF >> len);
    for _ in 1..len {
        let b = src.read_u8()?;
        all_ones &= b == 0xFF;
        value = (value << 8) | u64::from(b);
    }
    Ok((!all_ones).then_some(value))
}

/// Reads an unsigned VINT (marker stripped) from a slice; returns `(value, len)`.
pub(super) fn vint(data: &[u8]) -> Result<(u64, usize)> {
    let first = *data
        .first()
        .ok_or_else(|| DemuxError::invalid(FMT, "truncated VINT"))?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || data.len() < len {
        return Err(DemuxError::invalid(FMT, "invalid or truncated VINT"));
    }
    let mut value = u64::from(first) & (0xFF >> len);
    for &b in &data[1..len] {
        value = (value << 8) | u64::from(b);
    }
    Ok((value, len))
}

/// Iterates over child elements of an in-memory master element.
pub(super) struct Elements<'a> {
    r: SliceReader<'a>,
}

impl<'a> Elements<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self {
            r: SliceReader::new(data, FMT),
        }
    }
}

impl<'a> Iterator for Elements<'a> {
    type Item = Result<(u32, &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.r.remaining() == 0 {
            return None;
        }
        let res = (|| {
            let rest = self.r.rest();
            let first = rest[0];
            let id_len = first.leading_zeros() as usize + 1;
            if id_len > 4 || rest.len() < id_len {
                return Err(DemuxError::invalid(FMT, "invalid element ID"));
            }
            let id = rest[..id_len]
                .iter()
                .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
            self.r.skip(id_len)?;
            let (size, size_len) = vint(self.r.rest())?;
            let unknown = size == (1u64 << (7 * size_len)) - 1;
            self.r.skip(size_len)?;
            let size = if unknown {
                self.r.remaining()
            } else {
                usize::try_from(size).unwrap_or(usize::MAX)
            };
            if size > self.r.remaining() {
                return Err(DemuxError::invalid(
                    FMT,
                    format!("element {id:#x} overruns its parent"),
                ));
            }
            Ok((id, self.r.bytes(size)?))
        })();
        if res.is_err() {
            self.r = SliceReader::new(&[], FMT);
        }
        Some(res)
    }
}

pub(super) fn uint(data: &[u8]) -> Result<u64> {
    if data.len() > 8 {
        return Err(DemuxError::invalid(
            FMT,
            "unsigned integer longer than 8 bytes",
        ));
    }
    Ok(data.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)))
}

/// A big-endian two's-complement integer of 0 to 8 bytes.
pub(super) fn int(data: &[u8]) -> Result<i64> {
    let bits = uint(data)?;
    let len = data.len() as u32;
    if len == 0 || len == 8 {
        return Ok(bits as i64);
    }
    // Sign-extend from the top bit of the first byte.
    let shift = 64 - 8 * len;
    Ok(((bits << shift) as i64) >> shift)
}

pub(super) fn float(data: &[u8]) -> Result<f64> {
    match data.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes([
            data[0], data[1], data[2], data[3],
        ]))),
        8 => {
            let mut b = [0u8; 8];
            b.copy_from_slice(data);
            Ok(f64::from_be_bytes(b))
        }
        n => Err(DemuxError::invalid(FMT, format!("float of {n} bytes"))),
    }
}

pub(super) fn string(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn signed_integers() {
        assert!(matches!(int(&[]), Ok(0)));
        assert!(matches!(int(&[0x7F]), Ok(127)));
        assert!(matches!(int(&[0xFF]), Ok(-1)));
        assert!(matches!(int(&[0xFF, 0x38]), Ok(-200)));
        assert!(matches!(int(&[0x80, 0, 0, 0, 0, 0, 0, 0]), Ok(i64::MIN)));
        assert!(int(&[0; 9]).is_err());
    }

    #[test]
    fn vint_lengths() -> Result<()> {
        assert_eq!(vint(&[0x81])?, (1, 1));
        assert_eq!(vint(&[0x40, 0x02])?, (2, 2));
        assert_eq!(vint(&[0x10, 0x00, 0x00, 0x05])?, (5, 4));
        assert!(vint(&[0x00]).is_err());
        assert!(vint(&[0x40]).is_err());
        Ok(())
    }

    #[test]
    fn stream_id_and_unknown_size() -> Result<()> {
        let mut c = Cursor::new(vec![
            0x1A, 0x45, 0xDF, 0xA3, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x84,
        ]);
        assert_eq!(read_id(&mut c)?, 0x1A45_DFA3);
        assert_eq!(read_size(&mut c)?, None);
        assert_eq!(read_size(&mut c)?, Some(4));
        Ok(())
    }

    #[test]
    fn elements_reject_overrun() {
        let data = [0x86, 0x85, b'A', b'B'];
        let mut it = Elements::new(&data);
        assert!(matches!(it.next(), Some(Err(_))));
        assert!(it.next().is_none());
    }
}
