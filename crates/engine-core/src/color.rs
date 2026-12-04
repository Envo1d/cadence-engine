//! How the sample values of a video picture map to colours.
//!
//! Four properties describe it, with the code points of ITU-T H.273, which
//! MP4 (`colr`), Matroska (`Colour`), and the H.264, HEVC, VP9 and AV1
//! bitstreams all share:
//!
//! * **primaries**: which red, green and blue (BT.709 for HD, BT.2020 for
//!   UHD/HDR),
//! * **transfer**: how values encode light (BT.709's gamma for SDR, PQ or
//!   HLG for HDR),
//! * **matrix**: how Y'CbCr is derived from R'G'B',
//! * **range**: studio (16-235 at 8 bits) or full (0-255).
//!
//! HDR10 adds the mastering display's colour volume and the content's light
//! levels (SMPTE ST 2086 and CTA-861.3), which tone mapping uses to fit the
//! picture into a dimmer display.
//!
//! Only the values seen in practice get their own variant; everything else
//! is `Unspecified`, and players then guess (see
//! [`ColorInfo::resolve`]).

/// Colour primaries (H.273 `ColourPrimaries`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColorPrimaries {
    #[default]
    Unspecified,
    /// BT.709 / sRGB: HD video (code 1).
    Bt709,
    /// BT.601 625-line (PAL, code 5).
    Bt601Pal,
    /// BT.601 525-line (NTSC) / SMPTE 170M and 240M (codes 6, 7).
    Bt601Ntsc,
    /// BT.2020 / BT.2100: UHD and HDR (code 9).
    Bt2020,
    /// DCI-P3 with a D65 white point (Display P3, code 12).
    DisplayP3,
}

impl ColorPrimaries {
    pub fn from_h273(code: u64) -> Self {
        match code {
            1 => Self::Bt709,
            5 => Self::Bt601Pal,
            6 | 7 => Self::Bt601Ntsc,
            9 => Self::Bt2020,
            12 => Self::DisplayP3,
            _ => Self::Unspecified,
        }
    }
}

/// Transfer characteristics (H.273 `TransferCharacteristics`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransferFunction {
    #[default]
    Unspecified,
    /// The SDR camera curve of BT.709, BT.601 and BT.2020 (codes 1, 6, 14,
    /// 15): displays show it as gamma 2.4 (BT.1886).
    Bt709,
    /// sRGB / IEC 61966-2-1 (code 13).
    Srgb,
    /// Linear light (code 8).
    Linear,
    /// SMPTE ST 2084 perceptual quantizer: HDR10, Dolby Vision (code 16).
    Pq,
    /// ARIB STD-B67 hybrid log-gamma: broadcast HDR (code 18).
    Hlg,
}

impl TransferFunction {
    pub fn from_h273(code: u64) -> Self {
        match code {
            1 | 6 | 14 | 15 => Self::Bt709,
            8 => Self::Linear,
            13 => Self::Srgb,
            16 => Self::Pq,
            18 => Self::Hlg,
            _ => Self::Unspecified,
        }
    }

    /// `true` for the high-dynamic-range curves (PQ, HLG).
    pub fn is_hdr(self) -> bool {
        matches!(self, Self::Pq | Self::Hlg)
    }
}

/// Y'CbCr matrix coefficients (H.273 `MatrixCoefficients`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MatrixCoefficients {
    #[default]
    Unspecified,
    /// No matrix: the planes are G, B, R (code 0).
    Identity,
    /// BT.709 (code 1).
    Bt709,
    /// BT.601 (codes 5, 6).
    Bt601,
    /// BT.2020 non-constant luminance (code 9).
    Bt2020Ncl,
}

impl MatrixCoefficients {
    pub fn from_h273(code: u64) -> Self {
        match code {
            0 => Self::Identity,
            1 => Self::Bt709,
            5 | 6 => Self::Bt601,
            9 => Self::Bt2020Ncl,
            _ => Self::Unspecified,
        }
    }
}

/// Range of the sample values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorRange {
    #[default]
    Unspecified,
    /// Studio ("limited", "TV") range: 16-235 luma, 16-240 chroma at 8 bits.
    Limited,
    /// Full ("PC") range: 0-255 at 8 bits.
    Full,
}

/// The colour volume of the display an HDR picture was graded on
/// (SMPTE ST 2086), in the integer units MP4 `mdcv` and the HEVC/AV1
/// metadata use: CIE 1931 xy chromaticities in steps of 0.00002 and
/// luminance in steps of 0.0001 cd/m². The methods give plain numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MasteringDisplay {
    /// Red, green and blue primaries, (x, y) each, in 0.00002 steps.
    pub primaries: [(u16, u16); 3],
    pub white_point: (u16, u16),
    /// In 0.0001 cd/m² steps.
    pub max_luminance: u32,
    pub min_luminance: u32,
}

impl MasteringDisplay {
    /// Chromaticity steps per unit.
    pub const CHROMATICITY_SCALE: f64 = 50_000.0;
    /// Luminance steps per cd/m².
    pub const LUMINANCE_SCALE: f64 = 10_000.0;

    /// Peak luminance in cd/m² (nits).
    pub fn max_nits(&self) -> f64 {
        f64::from(self.max_luminance) / Self::LUMINANCE_SCALE
    }

    /// Black level in cd/m².
    pub fn min_nits(&self) -> f64 {
        f64::from(self.min_luminance) / Self::LUMINANCE_SCALE
    }

    /// A chromaticity coordinate in steps, from a plain number (clamped).
    pub fn chromaticity(v: f64) -> u16 {
        (v * Self::CHROMATICITY_SCALE)
            .round()
            .clamp(0.0, f64::from(u16::MAX)) as u16
    }

    /// A luminance in steps, from cd/m² (clamped).
    pub fn luminance(nits: f64) -> u32 {
        (nits * Self::LUMINANCE_SCALE)
            .round()
            .clamp(0.0, f64::from(u32::MAX)) as u32
    }
}

/// Light levels of the content (CTA-861.3), in cd/m²; 0 means unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContentLightLevel {
    /// Brightest pixel of the whole stream (MaxCLL).
    pub max_cll: u16,
    /// Brightest frame average (MaxFALL).
    pub max_fall: u16,
}

/// Everything known about a picture's colours. The default is "nothing
/// known"; see [`resolve`](Self::resolve).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColorInfo {
    pub primaries: ColorPrimaries,
    pub transfer: TransferFunction,
    pub matrix: MatrixCoefficients,
    pub range: ColorRange,
    pub mastering: Option<MasteringDisplay>,
    pub light_level: Option<ContentLightLevel>,
}

impl ColorInfo {
    /// Fills what `self` leaves unspecified from `other`, e.g. a frame's
    /// bitstream values completed by the container's.
    pub fn or(self, other: ColorInfo) -> ColorInfo {
        ColorInfo {
            primaries: pick(self.primaries, other.primaries, ColorPrimaries::Unspecified),
            transfer: pick(self.transfer, other.transfer, TransferFunction::Unspecified),
            matrix: pick(self.matrix, other.matrix, MatrixCoefficients::Unspecified),
            range: pick(self.range, other.range, ColorRange::Unspecified),
            mastering: self.mastering.or(other.mastering),
            light_level: self.light_level.or(other.light_level),
        }
    }

    /// `true` if the picture uses an HDR transfer function.
    pub fn is_hdr(&self) -> bool {
        self.transfer.is_hdr()
    }

    /// Every property decided, guessing what is unspecified the way players
    /// and TVs do: limited range; BT.2020 for HDR; otherwise BT.709 from
    /// 720 lines (or 1280 columns) up and BT.601 below. A matrix follows
    /// the primaries and vice versa when only one of them is known.
    pub fn resolve(self, width: u32, height: u32) -> ColorInfo {
        let hd = height >= 720 || width >= 1280;
        let mut c = self;
        if c.range == ColorRange::Unspecified {
            c.range = ColorRange::Limited;
        }
        if c.primaries == ColorPrimaries::Unspecified {
            c.primaries = match c.matrix {
                MatrixCoefficients::Bt2020Ncl => ColorPrimaries::Bt2020,
                MatrixCoefficients::Bt709 => ColorPrimaries::Bt709,
                MatrixCoefficients::Bt601 => ColorPrimaries::Bt601Ntsc,
                _ if c.transfer.is_hdr() => ColorPrimaries::Bt2020,
                _ if hd => ColorPrimaries::Bt709,
                _ => ColorPrimaries::Bt601Ntsc,
            };
        }
        if c.matrix == MatrixCoefficients::Unspecified {
            c.matrix = match c.primaries {
                ColorPrimaries::Bt2020 => MatrixCoefficients::Bt2020Ncl,
                ColorPrimaries::Bt601Pal | ColorPrimaries::Bt601Ntsc => MatrixCoefficients::Bt601,
                ColorPrimaries::Bt709 | ColorPrimaries::DisplayP3 => MatrixCoefficients::Bt709,
                _ if hd => MatrixCoefficients::Bt709,
                _ => MatrixCoefficients::Bt601,
            };
        }
        if c.transfer == TransferFunction::Unspecified {
            c.transfer = TransferFunction::Bt709;
        }
        c
    }
}

fn pick<T: PartialEq>(a: T, b: T, unspecified: T) -> T {
    if a == unspecified { b } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h273_codes_map_to_variants() {
        assert_eq!(ColorPrimaries::from_h273(9), ColorPrimaries::Bt2020);
        assert_eq!(ColorPrimaries::from_h273(2), ColorPrimaries::Unspecified);
        assert_eq!(TransferFunction::from_h273(16), TransferFunction::Pq);
        assert_eq!(TransferFunction::from_h273(18), TransferFunction::Hlg);
        assert_eq!(TransferFunction::from_h273(14), TransferFunction::Bt709);
        assert_eq!(
            MatrixCoefficients::from_h273(9),
            MatrixCoefficients::Bt2020Ncl
        );
        assert_eq!(MatrixCoefficients::from_h273(6), MatrixCoefficients::Bt601);
        assert!(TransferFunction::Pq.is_hdr() && !TransferFunction::Bt709.is_hdr());
    }

    #[test]
    fn or_fills_only_the_gaps() {
        let frame = ColorInfo {
            transfer: TransferFunction::Pq,
            ..ColorInfo::default()
        };
        let container = ColorInfo {
            transfer: TransferFunction::Bt709,
            primaries: ColorPrimaries::Bt2020,
            light_level: Some(ContentLightLevel {
                max_cll: 1000,
                max_fall: 400,
            }),
            ..ColorInfo::default()
        };
        let c = frame.or(container);
        assert_eq!(c.transfer, TransferFunction::Pq);
        assert_eq!(c.primaries, ColorPrimaries::Bt2020);
        assert_eq!(c.light_level.map(|l| l.max_cll), Some(1000));
    }

    #[test]
    fn resolve_guesses_like_players() {
        let sd = ColorInfo::default().resolve(720, 576);
        assert_eq!(sd.matrix, MatrixCoefficients::Bt601);
        assert_eq!(sd.range, ColorRange::Limited);
        let hd = ColorInfo::default().resolve(1920, 1080);
        assert_eq!(
            (hd.primaries, hd.matrix, hd.transfer),
            (
                ColorPrimaries::Bt709,
                MatrixCoefficients::Bt709,
                TransferFunction::Bt709
            )
        );
        let hdr = ColorInfo {
            transfer: TransferFunction::Pq,
            ..ColorInfo::default()
        }
        .resolve(3840, 2160);
        assert_eq!(hdr.primaries, ColorPrimaries::Bt2020);
        assert_eq!(hdr.matrix, MatrixCoefficients::Bt2020Ncl);
        // A known matrix decides the primaries of an SD picture too.
        let m = ColorInfo {
            matrix: MatrixCoefficients::Bt709,
            ..ColorInfo::default()
        }
        .resolve(640, 360);
        assert_eq!(m.primaries, ColorPrimaries::Bt709);
    }
}
