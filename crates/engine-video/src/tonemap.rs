//! HDR to SDR conversion: the HDR transfer functions and tone mapping.
//!
//! HDR10 (PQ) and HLG pictures describe absolute or scene light far
//! brighter than an SDR display shows. [`ToneMapper`] compresses that range
//! into SDR with the ITU-R BT.2390 EETF: values well below the display
//! peak pass unchanged, highlights roll off smoothly towards it instead of
//! clipping. The curve is applied to the brightest component of each pixel
//! and the pixel scaled by the same factor, which keeps hues (per-channel
//! mapping turns saturated highlights yellow or white).
//!
//! SDR white is [`SDR_WHITE_NITS`], the BT.2408 reference level of HDR
//! graphics white: diffuse white in a well-graded HDR picture lands on SDR
//! white, and only highlights above it are compressed.
//!
//! The same math runs on the GPU (`video-renderer`'s D3D11 shader); the
//! constants it needs come from [`ToneMapper::eetf`] so both agree.

use crate::{ColorInfo, TransferFunction};

/// Luminance shown as SDR white (BT.2408 HDR reference white), cd/m².
pub const SDR_WHITE_NITS: f32 = 203.0;

/// Peak assumed for PQ content without mastering metadata, and the nominal
/// peak of HLG, in cd/m².
pub const DEFAULT_HDR_PEAK_NITS: f32 = 1000.0;

/// Gamma the SDR output is encoded for (typical desktop display).
pub const SDR_DISPLAY_GAMMA: f32 = 2.2;

// SMPTE ST 2084 constants.
const PQ_M1: f32 = 2610.0 / 16384.0;
const PQ_M2: f32 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f32 = 3424.0 / 4096.0;
const PQ_C2: f32 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f32 = 2392.0 / 4096.0 * 32.0;
const PQ_MAX_NITS: f32 = 10_000.0;

/// PQ (ST 2084) signal in 0..=1 to luminance in cd/m².
pub fn pq_to_nits(signal: f32) -> f32 {
    let e = signal.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    let num = (e - PQ_C1).max(0.0);
    let den = PQ_C2 - PQ_C3 * e;
    PQ_MAX_NITS * (num / den).powf(1.0 / PQ_M1)
}

/// Luminance in cd/m² to a PQ signal in 0..=1.
pub fn nits_to_pq(nits: f32) -> f32 {
    let y = (nits / PQ_MAX_NITS).clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

// ARIB STD-B67 / BT.2100 HLG constants.
const HLG_A: f32 = 0.178_832_77;
const HLG_B: f32 = 0.284_668_92;
const HLG_C: f32 = 0.559_910_7;

/// HLG signal in 0..=1 to relative scene light in 0..=1 (inverse OETF).
pub fn hlg_to_scene(signal: f32) -> f32 {
    let e = signal.clamp(0.0, 1.0);
    if e <= 0.5 {
        e * e / 3.0
    } else {
        (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
    }
}

/// HLG scene light (BT.2020 RGB, 0..=1) to display light in cd/m² on a
/// display of `peak` cd/m² (the BT.2100 OOTF, applied to luminance so
/// hues are kept).
pub fn hlg_ootf(rgb: [f32; 3], peak: f32) -> [f32; 3] {
    // BT.2100: system gamma 1.2 at 1000 cd/m², adjusted for other peaks.
    let gamma = 1.2 + 0.42 * (peak / 1000.0).log10();
    let ys = 0.2627 * rgb[0] + 0.6780 * rgb[1] + 0.0593 * rgb[2];
    let scale = if ys > 0.0 {
        peak * ys.powf(gamma - 1.0)
    } else {
        0.0
    };
    rgb.map(|c| c * scale)
}

/// The parameters of the BT.2390 curve, in PQ signal units normalised to
/// the source peak; what the GPU shader needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Eetf {
    /// PQ signal of the source peak.
    pub source_peak_pq: f32,
    /// Target peak relative to the source peak, in normalised PQ.
    pub max_lum: f32,
    /// Knee start: below it the curve is the identity.
    pub knee_start: f32,
}

impl Eetf {
    fn new(source_peak: f32, target_peak: f32) -> Self {
        let source_peak_pq = nits_to_pq(source_peak);
        let max_lum = (nits_to_pq(target_peak) / source_peak_pq).min(1.0);
        Self {
            source_peak_pq,
            max_lum,
            knee_start: 1.5 * max_lum - 0.5,
        }
    }

    /// The parameters as the HLSL `tone_map` takes them: source peak,
    /// target peak, knee start, then SDR white in cd/m².
    pub fn to_array(&self) -> [f32; 4] {
        [
            self.source_peak_pq,
            self.max_lum,
            self.knee_start,
            SDR_WHITE_NITS,
        ]
    }

    /// Maps luminance in cd/m² to luminance in cd/m² at most the target.
    pub fn apply(&self, nits: f32) -> f32 {
        if self.max_lum >= 1.0 {
            return nits;
        }
        let e1 = nits_to_pq(nits) / self.source_peak_pq;
        let ks = self.knee_start;
        let e2 = if e1 < ks {
            e1
        } else {
            // Hermite spline from (ks, ks) to (1, max_lum).
            let t = ((e1 - ks) / (1.0 - ks)).min(1.0);
            let (t2, t3) = (t * t, t * t * t);
            (2.0 * t3 - 3.0 * t2 + 1.0) * ks
                + (t3 - 2.0 * t2 + t) * (1.0 - ks)
                + (-2.0 * t3 + 3.0 * t2) * self.max_lum
        };
        pq_to_nits(e2 * self.source_peak_pq)
    }
}

/// Maps HDR light to SDR for one picture's colour description.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneMapper {
    transfer: TransferFunction,
    source_peak: f32,
    eetf: Eetf,
}

impl ToneMapper {
    /// `None` for SDR pictures. The source peak is the content's MaxCLL,
    /// else the mastering display's peak, else [`DEFAULT_HDR_PEAK_NITS`].
    pub fn new(color: &ColorInfo) -> Option<Self> {
        let source_peak = match color.transfer {
            TransferFunction::Pq => {
                let cll = color
                    .light_level
                    .map(|l| f32::from(l.max_cll))
                    .filter(|&n| n > 0.0);
                let mastering = color
                    .mastering
                    .map(|m| m.max_nits() as f32)
                    .filter(|&n| n > 0.0);
                cll.or(mastering).unwrap_or(DEFAULT_HDR_PEAK_NITS)
            }
            TransferFunction::Hlg => DEFAULT_HDR_PEAK_NITS,
            _ => return None,
        };
        // Content below SDR white needs no compression.
        let source_peak = source_peak.max(SDR_WHITE_NITS);
        Some(Self {
            transfer: color.transfer,
            source_peak,
            eetf: Eetf::new(source_peak, SDR_WHITE_NITS),
        })
    }

    /// Brightest light the content is assumed to contain, cd/m².
    pub fn source_peak(&self) -> f32 {
        self.source_peak
    }

    pub fn eetf(&self) -> Eetf {
        self.eetf
    }

    /// The curve for an HDR display whose peak is `display_peak` cd/m²:
    /// highlights brighter than it shows roll off towards its peak instead
    /// of clipping, and content no brighter than the display passes
    /// unchanged.
    pub fn eetf_for(&self, display_peak: f32) -> Eetf {
        Eetf::new(self.source_peak, display_peak.max(1.0))
    }

    /// Non-linear BT.2020 R'G'B' (0..=1) to display light in cd/m²,
    /// still BT.2020 primaries.
    pub fn to_nits(&self, rgb: [f32; 3]) -> [f32; 3] {
        match self.transfer {
            TransferFunction::Hlg => hlg_ootf(rgb.map(hlg_to_scene), self.source_peak),
            _ => rgb.map(pq_to_nits),
        }
    }

    /// Linear BT.709 light in cd/m² (components may be negative outside
    /// the BT.709 gamut) to gamma-encoded SDR R'G'B' in 0..=1.
    pub fn to_sdr(&self, rgb: [f32; 3]) -> [f32; 3] {
        let peak = rgb[0].max(rgb[1]).max(rgb[2]);
        let rgb = if peak > 0.0 {
            let scale = self.eetf.apply(peak) / peak / SDR_WHITE_NITS;
            rgb.map(|c| c * scale)
        } else {
            [0.0; 3]
        };
        encode_sdr(rgb)
    }
}

/// Linear BT.2020 to linear BT.709 (same white point).
pub fn bt2020_to_bt709(c: [f32; 3]) -> [f32; 3] {
    [
        1.660_491 * c[0] - 0.587_641 * c[1] - 0.072_850 * c[2],
        -0.124_550 * c[0] + 1.132_9 * c[1] - 0.008_349 * c[2],
        -0.018_151 * c[0] - 0.100_579 * c[1] + 1.118_73 * c[2],
    ]
}

fn encode_sdr(c: [f32; 3]) -> [f32; 3] {
    // Colours outside BT.709 (a negative component) are clipped, as the
    // GPU video processors do when they convert BT.2020 to BT.709: the
    // CPU and GPU paths then agree.
    c.map(|v| v.clamp(0.0, 1.0).powf(1.0 / SDR_DISPLAY_GAMMA))
}

/// The HLSL twin of [`ToneMapper::to_sdr`], for GPU renderers. `tone_map(c, p)` takes
/// linear BT.709 RGB in cd/m² and returns gamma-encoded SDR, clipped to
/// BT.709; `p` is [`Eetf::to_array`] (with SDR white last).
/// `compress_highlights(c, p)` only applies the curve, for an HDR display:
/// linear cd/m² in and out, colours outside BT.709 kept.
pub const HLSL_TONE_MAP: &str = r"
static const float PQ_M1 = 2610.0 / 16384.0;
static const float PQ_M2 = 2523.0 / 4096.0 * 128.0;
static const float PQ_C1 = 3424.0 / 4096.0;
static const float PQ_C2 = 2413.0 / 4096.0 * 32.0;
static const float PQ_C3 = 2392.0 / 4096.0 * 32.0;

float pq_to_nits(float s) {
    float e = pow(saturate(s), 1.0 / PQ_M2);
    return 10000.0 * pow(max(e - PQ_C1, 0.0) / (PQ_C2 - PQ_C3 * e), 1.0 / PQ_M1);
}

float nits_to_pq(float n) {
    float y = pow(saturate(n / 10000.0), PQ_M1);
    return pow((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y), PQ_M2);
}

// p: source peak (PQ), target peak (normalised PQ), knee start, SDR white.
float eetf(float nits, float4 p) {
    float source_peak_pq = p.x;
    float max_lum = p.y;
    float ks = p.z;
    if (max_lum >= 1.0) return nits;
    float e1 = nits_to_pq(nits) / source_peak_pq;
    float e2 = e1;
    if (e1 >= ks) {
        float t = min((e1 - ks) / (1.0 - ks), 1.0);
        float t2 = t * t;
        float t3 = t2 * t;
        e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * ks + (t3 - 2.0 * t2 + t) * (1.0 - ks)
           + (-2.0 * t3 + 3.0 * t2) * max_lum;
    }
    return pq_to_nits(e2 * source_peak_pq);
}

// Linear BT.2020 to linear BT.709, as bt2020_to_bt709.
float3 bt2020_to_bt709(float3 c) {
    return float3(
        1.660491 * c.r - 0.587641 * c.g - 0.072850 * c.b,
        -0.124550 * c.r + 1.1329 * c.g - 0.008349 * c.b,
        -0.018151 * c.r - 0.100579 * c.g + 1.11873 * c.b);
}

float3 compress_highlights(float3 c, float4 p) {
    float peak = max(c.r, max(c.g, c.b));
    return peak > 0.0 ? c * (eetf(peak, p) / peak) : c;
}

float3 tone_map(float3 c, float4 p) {
    float peak = max(c.r, max(c.g, c.b));
    c = peak > 0.0 ? c * (eetf(peak, p) / peak / p.w) : float3(0.0, 0.0, 0.0);
    return pow(saturate(c), 1.0 / 2.2);
}
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContentLightLevel, MasteringDisplay};

    fn close(a: f32, b: f32, tolerance: f32) -> bool {
        (a - b).abs() <= tolerance
    }

    #[test]
    fn pq_matches_reference_points() {
        // ST 2084 / BT.2100 table values.
        assert!(close(nits_to_pq(100.0), 0.5081, 1e-3));
        assert!(close(nits_to_pq(1000.0), 0.7518, 1e-3));
        assert!(close(nits_to_pq(10_000.0), 1.0, 1e-6));
        for nits in [0.1, 1.0, 203.0, 4000.0] {
            assert!(close(pq_to_nits(nits_to_pq(nits)), nits, nits * 1e-3));
        }
    }

    #[test]
    fn hlg_inverse_oetf_is_continuous() {
        assert!(close(hlg_to_scene(0.5), 1.0 / 12.0, 1e-6));
        assert!(close(hlg_to_scene(0.5 + 1e-4), 1.0 / 12.0, 1e-4));
        assert!(close(hlg_to_scene(1.0), 1.0, 1e-3));
        // Peak white on a 1000 cd/m² display.
        let white = hlg_ootf([1.0; 3], 1000.0);
        assert!(white.iter().all(|&c| close(c, 1000.0, 0.5)));
    }

    fn hdr10(max_cll: u16, mastering_nits: f64) -> ColorInfo {
        ColorInfo {
            transfer: TransferFunction::Pq,
            mastering: Some(MasteringDisplay {
                primaries: [(34_000, 16_000), (13_250, 34_500), (7_500, 3_000)],
                white_point: (15_635, 16_450),
                max_luminance: MasteringDisplay::luminance(mastering_nits),
                min_luminance: 1,
            }),
            light_level: Some(ContentLightLevel {
                max_cll,
                max_fall: 0,
            }),
            ..ColorInfo::default()
        }
    }

    #[test]
    fn source_peak_prefers_content_light_level() {
        let peak = |c: &ColorInfo| ToneMapper::new(c).map(|t| t.source_peak());
        assert_eq!(peak(&hdr10(1500, 4000.0)), Some(1500.0));
        assert_eq!(peak(&hdr10(0, 4000.0)), Some(4000.0));
        let bare = ColorInfo {
            transfer: TransferFunction::Pq,
            ..ColorInfo::default()
        };
        assert_eq!(peak(&bare), Some(DEFAULT_HDR_PEAK_NITS));
        assert_eq!(peak(&ColorInfo::default()), None);
    }

    #[test]
    fn eetf_keeps_shadows_and_compresses_highlights() {
        let t = ToneMapper::new(&hdr10(1000, 1000.0)).map(|t| t.eetf());
        let Some(e) = t else {
            panic!("HDR10 has a tone mapper");
        };
        // Below the knee: unchanged.
        assert!(close(e.apply(10.0), 10.0, 0.05));
        // The source peak lands on the target peak, monotonically.
        assert!(close(e.apply(1000.0), SDR_WHITE_NITS, 0.5));
        let mut last = 0.0;
        for n in (0..=100).map(|i| i as f32 * 10.0) {
            let v = e.apply(n);
            assert!(v >= last && v <= SDR_WHITE_NITS + 0.5, "{n} -> {v}");
            last = v;
        }
    }

    #[test]
    fn hdr_display_curve_ends_at_its_peak() {
        let Some(t) = ToneMapper::new(&hdr10(4000, 4000.0)) else {
            panic!("HDR10 has a tone mapper");
        };
        let e = t.eetf_for(600.0);
        assert!(close(e.apply(4000.0), 600.0, 1.0));
        assert!(close(e.apply(100.0), 100.0, 0.5));
        // A display brighter than the content changes nothing.
        let e = t.eetf_for(10_000.0);
        assert!(e.max_lum >= 1.0 && close(e.apply(3000.0), 3000.0, 1e-3));
    }

    #[test]
    fn sdr_output_keeps_grey_neutral_and_saturates_white() {
        let Some(t) = ToneMapper::new(&hdr10(1000, 1000.0)) else {
            panic!("HDR10 has a tone mapper");
        };
        let white = t.to_sdr([1000.0; 3]);
        assert!(white.iter().all(|&c| close(c, 1.0, 2e-3)), "{white:?}");
        let grey = t.to_sdr([20.0; 3]);
        assert!(close(grey[0], grey[1], 1e-6) && close(grey[1], grey[2], 1e-6));
        // 20 / 203 cd/m², gamma encoded.
        assert!(close(grey[0], (20.0f32 / 203.0).powf(1.0 / 2.2), 0.01));
        // Out-of-gamut colours come back without negative components.
        let green2020 = bt2020_to_bt709([0.0, 100.0, 0.0]);
        assert!(green2020[0] < 0.0);
        let mapped = t.to_sdr(green2020);
        assert!(mapped.iter().all(|&c| (0.0..=1.0).contains(&c)));
        assert!(mapped[1] > mapped[0] && mapped[1] > mapped[2]);
    }
}
