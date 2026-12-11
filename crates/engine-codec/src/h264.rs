//! H.264 sequence parameter set (SPS) parsing.
//!
//! Only what decoder selection needs: the profile, the level, the picture
//! size and how many pictures the decoded picture buffer (DPB) has to hold.
//! A hardware decoder sizes its surface pool from these; a stream that needs
//! more than the hardware was built for must go to a software decoder before
//! the first packet, because the hardware does not always refuse it (see
//! [`SequenceParameters::dpb_mbs`]).
//!
//! The syntax is ITU-T H.264 §7.3.2.1.1 (SPS) and Annex E.1.1 (VUI).

use crate::bitstream::parse_avcc;
use crate::{DecodeError, Result};

/// `MaxDpbMbs` of levels 5.1 and 5.2 (H.264 Table A-1): the largest decoded
/// picture buffer, in macroblocks, the DXVA H.264 profiles are specified for.
pub const LEVEL_5_2_MAX_DPB_MBS: u32 = 184_320;

/// `MaxFS` of levels 5.1 and 5.2 (Table A-1): the largest frame, in
/// macroblocks (4096 x 2304).
pub const LEVEL_5_2_MAX_FS: u32 = 36_864;

/// The fields of an H.264 SPS that decide which decoder can handle a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceParameters {
    pub profile_idc: u8,
    /// `level_idc`: ten times the level (51 = 5.1, 60 = 6.0); 9 is level 1b.
    pub level_idc: u8,
    /// Frame width in macroblocks.
    pub width_mbs: u32,
    /// Frame height in macroblocks (both fields for interlaced streams).
    pub height_mbs: u32,
    /// `max_num_ref_frames`.
    pub max_num_ref_frames: u32,
    /// `max_dec_frame_buffering` from the VUI, when the stream declares it.
    pub max_dec_frame_buffering: Option<u32>,
}

impl SequenceParameters {
    /// Parses an SPS NAL unit (header byte included, emulation prevention
    /// bytes still in place), as stored in `avcC` or after a start code.
    pub fn parse(nal: &[u8]) -> Result<Self> {
        match nal.first() {
            Some(&h) if h & 0x1F == 7 => {}
            _ => return Err(invalid("not a sequence parameter set")),
        }
        let rbsp = unescape(&nal[1..]);
        let mut r = BitReader::new(&rbsp);

        let profile_idc = r.bits(8)? as u8;
        r.bits(8)?; // constraint_set0..5_flag, reserved_zero_2bits
        let level_idc = r.bits(8)? as u8;
        r.ue()?; // seq_parameter_set_id

        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            let chroma_format_idc = r.ue()?;
            if chroma_format_idc == 3 {
                r.bit()?; // separate_colour_plane_flag
            }
            r.ue()?; // bit_depth_luma_minus8
            r.ue()?; // bit_depth_chroma_minus8
            r.bit()?; // qpprime_y_zero_transform_bypass_flag
            if r.bit()? {
                // seq_scaling_matrix_present_flag
                let lists = if chroma_format_idc == 3 { 12 } else { 8 };
                for i in 0..lists {
                    if r.bit()? {
                        skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }

        r.ue()?; // log2_max_frame_num_minus4
        match r.ue()? {
            // pic_order_cnt_type
            0 => {
                r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
            }
            1 => {
                r.bit()?; // delta_pic_order_always_zero_flag
                r.se()?; // offset_for_non_ref_pic
                r.se()?; // offset_for_top_to_bottom_field
                let cycle = r.ue()?;
                if cycle > 255 {
                    return Err(invalid("SPS: num_ref_frames_in_pic_order_cnt_cycle > 255"));
                }
                for _ in 0..cycle {
                    r.se()?;
                }
            }
            2 => {}
            _ => return Err(invalid("SPS: pic_order_cnt_type > 2")),
        }
        let max_num_ref_frames = r.ue()?;
        r.bit()?; // gaps_in_frame_num_value_allowed_flag
        let width_mbs = r.ue()?.saturating_add(1);
        let map_units = r.ue()?.saturating_add(1);
        let frame_mbs_only = r.bit()?;
        let height_mbs = if frame_mbs_only {
            map_units
        } else {
            map_units.saturating_mul(2)
        };
        if !frame_mbs_only {
            r.bit()?; // mb_adaptive_frame_field_flag
        }
        r.bit()?; // direct_8x8_inference_flag
        if r.bit()? {
            // frame_cropping_flag: left, right, top, bottom offsets
            for _ in 0..4 {
                r.ue()?;
            }
        }
        let max_dec_frame_buffering = if r.bit()? {
            // vui_parameters_present_flag. A truncated VUI (seen in the
            // wild) only loses the optional field.
            read_vui(&mut r).ok().flatten()
        } else {
            None
        };

        Ok(Self {
            profile_idc,
            level_idc,
            width_mbs,
            height_mbs,
            max_num_ref_frames,
            max_dec_frame_buffering,
        })
    }

    /// Parses the first SPS of an `AVCDecoderConfigurationRecord`.
    pub fn from_avcc(avcc: &[u8]) -> Result<Self> {
        let config = parse_avcc(avcc)?;
        let sps = config
            .parameter_sets
            .iter()
            .find(|nal| nal.first().is_some_and(|h| h & 0x1F == 7))
            .ok_or_else(|| invalid("avcC without a sequence parameter set"))?;
        Self::parse(sps)
    }

    /// Frame size in macroblocks (`FrameSizeInMbs`).
    pub fn frame_mbs(&self) -> u32 {
        self.width_mbs.saturating_mul(self.height_mbs)
    }

    /// How many frames the decoded picture buffer must hold: the declared
    /// `max_dec_frame_buffering`, but never fewer than the reference frames.
    pub fn dpb_frames(&self) -> u32 {
        self.max_dec_frame_buffering
            .unwrap_or(0)
            .max(self.max_num_ref_frames)
            .max(1)
    }

    /// The decoded picture buffer the stream needs, in macroblocks. Compare
    /// with [`LEVEL_5_2_MAX_DPB_MBS`]: a stream above it (e.g. level 6 with
    /// 16 reference frames at 3840 x 2160, 518 400 macroblocks) needs more
    /// picture memory than DXVA decoders are built for.
    pub fn dpb_mbs(&self) -> u32 {
        self.frame_mbs().saturating_mul(self.dpb_frames())
    }

    /// Whether the stream stays within what levels 5.1/5.2 allow for frame
    /// size and decoded picture buffer, the limits hardware H.264 decoders
    /// are specified for. Bit rate and macroblock rate are not checked:
    /// exceeding those makes a decoder slow, not wrong.
    pub fn fits_level_5_2_memory(&self) -> bool {
        self.frame_mbs() <= LEVEL_5_2_MAX_FS && self.dpb_mbs() <= LEVEL_5_2_MAX_DPB_MBS
    }
}

/// Reads the VUI up to `max_dec_frame_buffering` (Annex E.1.1).
fn read_vui(r: &mut BitReader<'_>) -> Result<Option<u32>> {
    if r.bit()? {
        // aspect_ratio_info_present_flag
        if r.bits(8)? == 255 {
            // Extended_SAR: sar_width, sar_height
            r.bits(16)?;
            r.bits(16)?;
        }
    }
    if r.bit()? {
        // overscan_info_present_flag
        r.bit()?;
    }
    if r.bit()? {
        // video_signal_type_present_flag
        r.bits(3)?; // video_format
        r.bit()?; // video_full_range_flag
        if r.bit()? {
            // colour_description_present_flag
            r.bits(24)?;
        }
    }
    if r.bit()? {
        // chroma_loc_info_present_flag
        r.ue()?;
        r.ue()?;
    }
    if r.bit()? {
        // timing_info_present_flag
        r.bits(32)?;
        r.bits(32)?;
        r.bit()?;
    }
    let nal_hrd = r.bit()?;
    if nal_hrd {
        skip_hrd(r)?;
    }
    let vcl_hrd = r.bit()?;
    if vcl_hrd {
        skip_hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.bit()?; // low_delay_hrd_flag
    }
    r.bit()?; // pic_struct_present_flag
    if !r.bit()? {
        // bitstream_restriction_flag
        return Ok(None);
    }
    r.bit()?; // motion_vectors_over_pic_boundaries_flag
    r.ue()?; // max_bytes_per_pic_denom
    r.ue()?; // max_bits_per_mb_denom
    r.ue()?; // log2_max_mv_length_horizontal
    r.ue()?; // log2_max_mv_length_vertical
    r.ue()?; // max_num_reorder_frames
    Ok(Some(r.ue()?))
}

/// Skips `hrd_parameters()` (Annex E.1.2).
fn skip_hrd(r: &mut BitReader<'_>) -> Result<()> {
    let count = r.ue()?.saturating_add(1);
    if count > 32 {
        return Err(invalid("SPS: cpb_cnt_minus1 > 31"));
    }
    r.bits(4)?; // bit_rate_scale
    r.bits(4)?; // cpb_size_scale
    for _ in 0..count {
        r.ue()?; // bit_rate_value_minus1
        r.ue()?; // cpb_size_value_minus1
        r.bit()?; // cbr_flag
    }
    r.bits(20)?; // four 5-bit delay/length fields
    Ok(())
}

/// Skips one `scaling_list()` (§7.3.2.1.1.1).
fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Result<()> {
    let mut last = 8i64;
    let mut next = 8i64;
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

/// Removes emulation prevention bytes (`00 00 03` -> `00 00`).
fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn invalid(msg: &str) -> DecodeError {
    DecodeError::InvalidData(msg.to_owned())
}

/// MSB-first bit reader with Exp-Golomb codes.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Result<bool> {
        let byte = self
            .data
            .get(self.pos / 8)
            .ok_or_else(|| invalid("truncated sequence parameter set"))?;
        let bit = byte >> (7 - self.pos % 8) & 1;
        self.pos += 1;
        Ok(bit == 1)
    }

    /// Up to 32 bits.
    fn bits(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.bit()?);
        }
        Ok(v)
    }

    /// `ue(v)`, limited to 32-bit values.
    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return Err(invalid("SPS: Exp-Golomb code too long"));
            }
        }
        let rest = self.bits(zeros)?;
        Ok(((1u64 << zeros) - 1 + u64::from(rest)) as u32)
    }

    /// `se(v)`.
    fn se(&mut self) -> Result<i64> {
        let k = i64::from(self.ue()?);
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .filter_map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
            .collect()
    }

    /// x264, High, level 6.0, 16 references, 3840x2160: the same SPS
    /// fields as the file of the original report (MainConcept encoder).
    const UHD_REF16: &str = "6764003cac761100f0010fb0110000030001000003003c0f08041846";
    /// x264, High, level 5.1, 16 references, 1920x1080 (with cropping).
    const HD_REF16: &str = "67640033ac761101e0089f970110000003001000000303c0f1831846";
    /// x264, High, level 5.1, 5 references, 3840x2160.
    const UHD_REF5: &str = "67640033acd9803c0043ec0440000003004000000f03c60c6680";
    /// x264, Constrained Baseline, 1280x720, 1 reference.
    const BASELINE_720: &str = "6742c01fda014016ec0440000003004000000f03c60ca8";

    #[test]
    fn level_6_uhd_with_16_references_needs_more_than_level_5_2() -> Result<()> {
        let sps = SequenceParameters::parse(&hex(UHD_REF16))?;
        assert_eq!(sps.profile_idc, 100);
        assert_eq!(sps.level_idc, 60);
        assert_eq!((sps.width_mbs, sps.height_mbs), (240, 135));
        assert_eq!(sps.max_num_ref_frames, 16);
        assert_eq!(sps.max_dec_frame_buffering, Some(16));
        assert_eq!(sps.dpb_mbs(), 518_400);
        assert!(!sps.fits_level_5_2_memory());
        Ok(())
    }

    #[test]
    fn hd_with_16_references_fits() -> Result<()> {
        let sps = SequenceParameters::parse(&hex(HD_REF16))?;
        assert_eq!((sps.width_mbs, sps.height_mbs), (120, 68));
        assert_eq!(sps.max_dec_frame_buffering, Some(16));
        assert!(sps.fits_level_5_2_memory());
        Ok(())
    }

    #[test]
    fn uhd_with_5_references_fits() -> Result<()> {
        let sps = SequenceParameters::parse(&hex(UHD_REF5))?;
        assert_eq!(sps.level_idc, 51);
        assert_eq!(sps.dpb_frames(), 5);
        assert!(sps.fits_level_5_2_memory());
        Ok(())
    }

    #[test]
    fn baseline_profile_has_no_chroma_fields() -> Result<()> {
        let sps = SequenceParameters::parse(&hex(BASELINE_720))?;
        assert_eq!(sps.profile_idc, 66);
        assert_eq!((sps.width_mbs, sps.height_mbs), (80, 45));
        assert_eq!(sps.max_num_ref_frames, 1);
        assert!(sps.fits_level_5_2_memory());
        Ok(())
    }

    #[test]
    fn from_avcc_takes_the_first_sps() -> Result<()> {
        let sps = hex(UHD_REF16);
        let mut avcc = vec![1, 0x64, 0, 0x3C, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.extend_from_slice(&[1, 0, 2, 0x68, 0xEE]);
        assert_eq!(SequenceParameters::from_avcc(&avcc)?.level_idc, 60);
        Ok(())
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        assert!(SequenceParameters::parse(&[]).is_err());
        assert!(SequenceParameters::parse(&[0x68, 0xEE]).is_err());
        assert!(SequenceParameters::parse(&[0x67, 100]).is_err());
        assert!(SequenceParameters::parse(&[0x67, 100, 0, 51, 0, 0, 0, 0]).is_err());
        let full = hex(UHD_REF16);
        for len in 1..full.len() {
            let _ = SequenceParameters::parse(&full[..len]);
        }
    }
}
