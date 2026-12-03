//! ISO BMFF box iteration over in-memory buffers.

use crate::codec_config::SliceReader;
use crate::{DemuxError, Result};

pub(super) const FMT: &str = "MP4";

pub(super) type FourCc = [u8; 4];

pub(super) fn fourcc_str(f: &FourCc) -> String {
    f.iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// Iterates over the child boxes in `data`, yielding `(type, payload)`.
///
/// Stops with an error on a box whose size overruns its parent, which is how
/// truncated or corrupt structures are reported.
pub(super) struct Boxes<'a> {
    data: &'a [u8],
}

impl<'a> Boxes<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data }
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = Result<(FourCc, &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        // Fewer than 8 bytes cannot hold a box header; some writers pad
        // containers with a few zero bytes, so treat that as the end.
        if self.data.len() < 8 {
            return None;
        }
        let parsed = (|| {
            let mut r = SliceReader::new(self.data, FMT);
            let size32 = r.u32_be()?;
            let mut kind = [0u8; 4];
            kind.copy_from_slice(r.bytes(4)?);
            let (header, size) = match size32 {
                0 => (8, self.data.len() as u64),
                1 => (16, r.u64_be()?),
                n => (8, u64::from(n)),
            };
            if size < header as u64 || size > self.data.len() as u64 {
                return Err(DemuxError::invalid(
                    FMT,
                    format!(
                        "box '{}' size {size} overruns its parent",
                        fourcc_str(&kind)
                    ),
                ));
            }
            let size = size as usize;
            let payload = &self.data[header..size];
            self.data = &self.data[size..];
            Ok((kind, payload))
        })();
        if parsed.is_err() {
            self.data = &[];
        }
        Some(parsed)
    }
}

/// Finds the first child box of type `kind`.
pub(super) fn find<'a>(data: &'a [u8], kind: &FourCc) -> Result<Option<&'a [u8]>> {
    for b in Boxes::new(data) {
        let (k, payload) = b?;
        if &k == kind {
            return Ok(Some(payload));
        }
    }
    Ok(None)
}

/// Splits a "full box" payload into `(version, flags, rest)`.
pub(super) fn full_box(data: &[u8]) -> Result<(u8, u32, SliceReader<'_>)> {
    let mut r = SliceReader::new(data, FMT);
    let vf = r.u32_be()?;
    Ok(((vf >> 24) as u8, vf & 0x00FF_FFFF, r))
}
