//! Recognising H.264 and HEVC packets that no other picture refers to.
//!
//! After a seek the decoder has to start at the keyframe before the target
//! and decode everything up to it, although only the picture on screen at
//! the target is shown. A picture that no later picture predicts from can be
//! left out of that run without changing any other picture; with B-frames
//! that is a third to a half of the pictures (ADR 0027). Whether a packet is
//! such a picture is in its NAL unit headers:
//!
//! * H.264: `nal_ref_idc == 0` on every slice (§7.4.1).
//! * HEVC: a sub-layer non-reference picture (`TRAIL_N`, `TSA_N`, `STSA_N`,
//!   `RADL_N`, `RASL_N` and the reserved even types below 16, §7.4.2.2) in
//!   the highest temporal sub-layer; in a lower sub-layer such a picture may
//!   still be a reference for a higher one. The number of sub-layers comes
//!   from `hvcC`, so HEVC without it is never treated as disposable.

use engine_media::{CodecId, CodecParameters};

use crate::bitstream::{is_annex_b, parse_avcc};

/// Tells disposable packets of one stream apart. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisposableFilter {
    /// HEVC: the highest temporal id. `None` for H.264.
    hevc_max_tid: Option<u8>,
    /// NAL length prefix size; `None` for Annex B packets.
    length_size: Option<usize>,
}

impl DisposableFilter {
    /// The filter for a stream, or `None` for codecs (or configurations)
    /// where nothing is known to be disposable.
    pub fn for_stream(codec: &CodecParameters) -> Option<Self> {
        let extra = codec.extra_data.as_deref();
        match codec.codec {
            CodecId::H264 => {
                let length_size = match extra {
                    Some(x) if x.first() == Some(&1) => Some(parse_avcc(x).ok()?.length_size),
                    _ => None,
                };
                Some(Self {
                    hevc_max_tid: None,
                    length_size,
                })
            }
            CodecId::Hevc => {
                // hvcC (ISO/IEC 14496-15 §8.3.3.1): byte 21 holds
                // constantFrameRate(2) numTemporalLayers(3)
                // temporalIdNested(1) lengthSizeMinusOne(2).
                let x = extra.filter(|x| x.first() == Some(&1))?;
                let b = *x.get(21)?;
                let layers = (b >> 3) & 0x07;
                let length_size = usize::from(b & 0x03) + 1;
                if layers == 0 || length_size == 3 {
                    return None; // unknown sub-layer count, or invalid
                }
                Some(Self {
                    hevc_max_tid: Some(layers - 1),
                    length_size: Some(length_size),
                })
            }
            _ => None,
        }
    }

    /// Whether `data` (one packet) holds a picture no other picture refers
    /// to. `false` when unsure: no slice found, or a malformed packet.
    pub fn is_disposable(&self, data: &[u8]) -> bool {
        let mut slices = false;
        let mut each = |nal: &[u8]| -> bool {
            match self.slice_disposable(nal) {
                Some(true) => {
                    slices = true;
                    true
                }
                Some(false) => false,
                None => true, // not a slice: no say
            }
        };
        let ok = match self.length_size {
            Some(n) => for_each_prefixed(data, n, &mut each),
            None => is_annex_b(data) && for_each_annex_b(data, &mut each),
        };
        ok && slices
    }

    /// `Some(disposable)` for a slice NAL unit, `None` for anything else.
    fn slice_disposable(&self, nal: &[u8]) -> Option<bool> {
        let &h = nal.first()?;
        match self.hevc_max_tid {
            None => {
                // nal_unit_type 1..=5: slices and slice data partitions.
                matches!(h & 0x1F, 1..=5).then_some(h & 0x60 == 0)
            }
            Some(max_tid) => {
                let kind = (h >> 1) & 0x3F;
                if kind > 31 {
                    return None; // parameter sets, SEI, ...
                }
                let tid = (nal.get(1)? & 0x07).checked_sub(1)?;
                Some(kind <= 14 && kind % 2 == 0 && tid == max_tid)
            }
        }
    }
}

/// Calls `f` for each length-prefixed NAL unit until it returns `false`.
/// Returns `false` if `f` did, or if the packet is malformed.
fn for_each_prefixed(mut rest: &[u8], size: usize, f: &mut impl FnMut(&[u8]) -> bool) -> bool {
    while !rest.is_empty() {
        let Some((len, tail)) = rest.split_at_checked(size) else {
            return false;
        };
        let len = len.iter().fold(0usize, |a, &b| (a << 8) | usize::from(b));
        let Some((nal, tail)) = tail.split_at_checked(len) else {
            return false;
        };
        if !f(nal) {
            return false;
        }
        rest = tail;
    }
    true
}

/// Calls `f` for each NAL unit after a start code until it returns `false`.
fn for_each_annex_b(data: &[u8], f: &mut impl FnMut(&[u8]) -> bool) -> bool {
    // Positions just after each `00 00 01`.
    let starts: Vec<usize> = data
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1])
        .map(|(i, _)| i + 3)
        .collect();
    for (k, &s) in starts.iter().enumerate() {
        // The next start code, minus a zero byte of a 4-byte one.
        let end = starts.get(k + 1).map_or(data.len(), |&n| {
            let e = n - 3;
            if e > s && data[e - 1] == 0 { e - 1 } else { e }
        });
        if !f(&data[s..end.max(s)]) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn avc(length_size: u8) -> CodecParameters {
        let mut p = CodecParameters::new(CodecId::H264);
        // avcC with no parameter sets.
        p.extra_data = Some(vec![1, 100, 0, 40, 0xFC | (length_size - 1), 0xE0, 0].into());
        p
    }

    fn prefixed(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(&u32::try_from(n.len()).unwrap_or(0).to_be_bytes());
            out.extend_from_slice(n);
        }
        out
    }

    #[test]
    fn h264_reference_flag_decides() {
        let f = DisposableFilter::for_stream(&avc(4));
        let Some(f) = f else { panic!("no filter") };
        // SEI then a non-reference B slice (nal_ref_idc 0, type 1).
        assert!(f.is_disposable(&prefixed(&[&[0x06, 5, 1], &[0x01, 0x9E]])));
        // A reference B slice (nal_ref_idc 2).
        assert!(!f.is_disposable(&prefixed(&[&[0x41, 0x9E]])));
        // IDR, and a picture split into a disposable and a reference slice.
        assert!(!f.is_disposable(&prefixed(&[&[0x65, 0x88]])));
        assert!(!f.is_disposable(&prefixed(&[&[0x01, 0x9E], &[0x21, 0x9E]])));
        // No slice at all, and a length running past the end.
        assert!(!f.is_disposable(&prefixed(&[&[0x06, 5, 1]])));
        assert!(!f.is_disposable(&[0, 0, 0, 9, 0x01]));
    }

    #[test]
    fn h264_annex_b() {
        let mut p = CodecParameters::new(CodecId::H264);
        p.extra_data = None;
        let Some(f) = DisposableFilter::for_stream(&p) else {
            panic!("no filter")
        };
        assert!(f.is_disposable(&[0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x01, 0x9E, 0]));
        assert!(!f.is_disposable(&[0, 0, 1, 0x01, 0x9E, 0, 0, 0, 1, 0x41, 0x9A]));
        // Not Annex B at all.
        assert!(!f.is_disposable(&[0x01, 0x9E]));
    }

    fn hvcc(layers: u8) -> CodecParameters {
        let mut p = CodecParameters::new(CodecId::Hevc);
        let mut x = vec![0u8; 23];
        x[0] = 1;
        x[21] = (layers << 3) | 0x03;
        p.extra_data = Some(x.into());
        p
    }

    #[test]
    fn hevc_non_reference_in_top_sub_layer() {
        let Some(one) = DisposableFilter::for_stream(&hvcc(1)) else {
            panic!("no filter")
        };
        // TRAIL_N (0), TemporalId 0; TRAIL_R (1); IDR_W_RADL (19).
        assert!(one.is_disposable(&prefixed(&[&[0x00, 0x01, 0xAF]])));
        assert!(!one.is_disposable(&prefixed(&[&[0x02, 0x01, 0xAF]])));
        assert!(!one.is_disposable(&prefixed(&[&[0x26, 0x01, 0xAF]])));
        // Prefix SEI (39) before a RASL_N (8) slice.
        assert!(one.is_disposable(&prefixed(&[&[0x4E, 0x01, 5], &[0x10, 0x01, 0xAF]])));

        // Two sub-layers: TRAIL_N in sub-layer 0 may be a reference for 1.
        let Some(two) = DisposableFilter::for_stream(&hvcc(2)) else {
            panic!("no filter")
        };
        assert!(!two.is_disposable(&prefixed(&[&[0x00, 0x01, 0xAF]])));
        assert!(two.is_disposable(&prefixed(&[&[0x00, 0x02, 0xAF]])));
    }

    #[test]
    fn unknown_configurations_have_no_filter() {
        assert!(DisposableFilter::for_stream(&hvcc(0)).is_none());
        assert!(DisposableFilter::for_stream(&CodecParameters::new(CodecId::Hevc)).is_none());
        assert!(DisposableFilter::for_stream(&CodecParameters::new(CodecId::Vp9)).is_none());
    }
}
