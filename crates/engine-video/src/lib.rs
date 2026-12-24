//! Decoded video for `cadence-engine`.
//!
//! A [`VideoFrame`] is a decoded picture. Its pixels live either in system
//! memory as one or more *planes* ([`FrameData::Cpu`]) or on the GPU
//! ([`FrameData::Gpu`]): a hardware decoder's output texture handed straight
//! to the renderer without ever being copied to the CPU ("zero-copy").
//!
//! The GPU variant is an opaque [`GpuSurface`] trait object, so this crate
//! (and everything above it) stays free of platform types. A renderer for a
//! given API downcasts it with [`GpuSurface::as_any`] to the concrete type
//! of its platform crate, e.g. `platform_windows::D3D11Surface`.

mod bgra;
mod semiplanar;
pub mod tonemap;
pub mod view;

pub use bgra::{ColorMatrix, fill_alpha, rotate_bgra, to_bgra};
pub use engine_core::{
    ColorInfo, ColorPrimaries, ColorRange, ContentLightLevel, MasteringDisplay, MatrixCoefficients,
    Rotation, TransferFunction,
};
pub use semiplanar::{SemiPlanar, to_semi_planar};
pub use view::{Camera, Eye, Projection, StereoLayout, ViewMode};

use std::any::Any;
use std::sync::Arc;

use engine_core::{Rational, Timestamp};

/// Memory layout of a decoded picture.
///
/// Two families:
///
/// * **Semi-planar** ([`Nv12`](Self::Nv12), [`P010`](Self::P010)): a luma
///   plane and one plane of interleaved Cb/Cr pairs. What hardware decoders
///   produce and what GPU video processors consume.
/// * **Planar** (`Yuv4xxp*`): separate Y, Cb and Cr planes, what software
///   decoders produce. Samples deeper than 8 bits are stored in
///   little-endian `u16`s holding the value in the *low* bits (0..=1023 for
///   10-bit, 0..=4095 for 12-bit), the same convention as FFmpeg's
///   `yuv420p10le`. Note that [`P010`](Self::P010) is the opposite: its value
///   sits in the *high* 10 bits.
///
/// The enum is `#[non_exhaustive]`: more formats (monochrome, …) can be
/// added without breaking callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    /// 8-bit 4:2:0: a full-resolution Y plane, then one half-resolution plane
    /// of interleaved U and V bytes. The native output of almost every
    /// hardware decoder.
    Nv12,
    /// 10-bit 4:2:0 in NV12 layout, each sample in the high 10 bits of a
    /// little-endian `u16`. Used for HEVC Main 10.
    P010,
    /// 8-bit 4:2:0 with three separate planes (Y, U, V).
    Yuv420p,
    /// 8-bit 4:2:2, three planes; chroma has full height, half width.
    Yuv422p,
    /// 8-bit 4:4:4, three full-resolution planes.
    Yuv444p,
    /// 10-bit 4:2:0, three planes of low-bit-aligned `u16` samples.
    Yuv420p10,
    /// 10-bit 4:2:2, three planes of low-bit-aligned `u16` samples.
    Yuv422p10,
    /// 10-bit 4:4:4, three planes of low-bit-aligned `u16` samples.
    Yuv444p10,
    /// 12-bit 4:2:0, three planes of low-bit-aligned `u16` samples.
    Yuv420p12,
    /// 12-bit 4:2:2, three planes of low-bit-aligned `u16` samples.
    Yuv422p12,
    /// 12-bit 4:4:4, three planes of low-bit-aligned `u16` samples.
    Yuv444p12,
    /// 12-bit 4:4:4 with alpha: [`Yuv444p12`](Self::Yuv444p12) plus a
    /// fourth, full-resolution plane of straight (not premultiplied) alpha,
    /// 0 transparent to 4095 opaque. ProRes 4444 decodes to it.
    Yuva444p12,
}

/// How chroma is subsampled relative to luma.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChromaSubsampling {
    /// Half width, half height.
    Yuv420,
    /// Half width, full height.
    Yuv422,
    /// Full resolution.
    Yuv444,
}

impl ChromaSubsampling {
    /// (horizontal, vertical) shift: chroma size = (luma + (1 << s) - 1) >> s.
    pub fn shifts(self) -> (u32, u32) {
        match self {
            Self::Yuv420 => (1, 1),
            Self::Yuv422 => (1, 0),
            Self::Yuv444 => (0, 0),
        }
    }
}

impl PixelFormat {
    /// Every format, for tests and capability listings.
    pub const ALL: [PixelFormat; 12] = [
        Self::Nv12,
        Self::P010,
        Self::Yuv420p,
        Self::Yuv422p,
        Self::Yuv444p,
        Self::Yuv420p10,
        Self::Yuv422p10,
        Self::Yuv444p10,
        Self::Yuv420p12,
        Self::Yuv422p12,
        Self::Yuv444p12,
        Self::Yuva444p12,
    ];

    /// The planar format with this subsampling and bit depth (8, 10 or 12).
    pub fn planar(chroma: ChromaSubsampling, bit_depth: u32) -> Option<Self> {
        use ChromaSubsampling::{Yuv420, Yuv422, Yuv444};
        Some(match (chroma, bit_depth) {
            (Yuv420, 8) => Self::Yuv420p,
            (Yuv422, 8) => Self::Yuv422p,
            (Yuv444, 8) => Self::Yuv444p,
            (Yuv420, 10) => Self::Yuv420p10,
            (Yuv422, 10) => Self::Yuv422p10,
            (Yuv444, 10) => Self::Yuv444p10,
            (Yuv420, 12) => Self::Yuv420p12,
            (Yuv422, 12) => Self::Yuv422p12,
            (Yuv444, 12) => Self::Yuv444p12,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::P010 => "p010",
            Self::Yuv420p => "yuv420p",
            Self::Yuv422p => "yuv422p",
            Self::Yuv444p => "yuv444p",
            Self::Yuv420p10 => "yuv420p10",
            Self::Yuv422p10 => "yuv422p10",
            Self::Yuv444p10 => "yuv444p10",
            Self::Yuv420p12 => "yuv420p12",
            Self::Yuv422p12 => "yuv422p12",
            Self::Yuv444p12 => "yuv444p12",
            Self::Yuva444p12 => "yuva444p12",
        }
    }

    /// Significant bits per sample: 8, 10 or 12.
    pub fn bit_depth(self) -> u32 {
        match self {
            Self::Nv12 | Self::Yuv420p | Self::Yuv422p | Self::Yuv444p => 8,
            Self::P010 | Self::Yuv420p10 | Self::Yuv422p10 | Self::Yuv444p10 => 10,
            Self::Yuv420p12 | Self::Yuv422p12 | Self::Yuv444p12 | Self::Yuva444p12 => 12,
        }
    }

    pub fn chroma(self) -> ChromaSubsampling {
        match self {
            Self::Nv12 | Self::P010 | Self::Yuv420p | Self::Yuv420p10 | Self::Yuv420p12 => {
                ChromaSubsampling::Yuv420
            }
            Self::Yuv422p | Self::Yuv422p10 | Self::Yuv422p12 => ChromaSubsampling::Yuv422,
            Self::Yuv444p | Self::Yuv444p10 | Self::Yuv444p12 | Self::Yuva444p12 => {
                ChromaSubsampling::Yuv444
            }
        }
    }

    /// `true` for the semi-planar formats (NV12, P010): Cb and Cr
    /// interleaved in one plane.
    pub fn is_semi_planar(self) -> bool {
        matches!(self, Self::Nv12 | Self::P010)
    }

    /// `true` when the picture carries an alpha plane (the last plane,
    /// full resolution, at the format's bit depth).
    pub fn has_alpha(self) -> bool {
        matches!(self, Self::Yuva444p12)
    }

    /// Bytes per sample (1 for 8-bit formats, 2 for deeper ones).
    pub fn bytes_per_sample(self) -> usize {
        if self.bit_depth() > 8 { 2 } else { 1 }
    }

    /// Size of the chroma planes for a `width` x `height` picture, in samples
    /// (for semi-planar formats: in Cb/Cr *pairs*).
    pub fn chroma_size(self, width: u32, height: u32) -> (usize, usize) {
        let (sx, sy) = self.chroma().shifts();
        (
            (width as usize).div_ceil(1 << sx),
            (height as usize).div_ceil(1 << sy),
        )
    }

    /// Visible bytes per row and row count of each plane for a `width` x
    /// `height` picture.
    pub fn plane_sizes(self, width: u32, height: u32) -> Vec<(usize, usize)> {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = self.chroma_size(width, height);
        let b = self.bytes_per_sample();
        if self.is_semi_planar() {
            vec![(w * b, h), (cw * 2 * b, ch)]
        } else {
            let mut sizes = vec![(w * b, h), (cw * b, ch), (cw * b, ch)];
            if self.has_alpha() {
                sizes.push((w * b, h));
            }
            sizes
        }
    }
}

impl std::fmt::Display for PixelFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// One plane of a picture. Rows are `stride` bytes apart; only the first
/// `row_bytes` of each row (see [`PixelFormat::plane_sizes`]) are picture data.
#[derive(Clone, PartialEq, Eq)]
pub struct Plane {
    pub data: Vec<u8>,
    pub stride: usize,
}

impl std::fmt::Debug for Plane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plane")
            .field("stride", &self.stride)
            .field("len", &self.data.len())
            .finish()
    }
}

/// A decoded picture that lives in GPU memory.
///
/// Implemented by platform crates. Holding the value keeps the underlying
/// surface alive (a platform crate may recycle it once dropped), so
/// consumers should drop frames they no longer display.
pub trait GpuSurface: Send + Sync + std::fmt::Debug + 'static {
    /// The graphics API, e.g. `"d3d11"`.
    fn api(&self) -> &'static str;

    /// Copies the visible picture back to system memory, in the frame's
    /// pixel format. Slow (it waits for the GPU); meant for tests,
    /// screenshots and CPU fallbacks.
    fn download(&self) -> Result<Vec<Plane>, String>;

    /// For downcasting to the platform's concrete surface type.
    fn as_any(&self) -> &dyn Any;
}

/// Where a frame's pixels are.
#[derive(Clone, Debug)]
pub enum FrameData {
    Cpu(Vec<Plane>),
    Gpu(Arc<dyn GpuSurface>),
}

/// A decoded picture.
///
/// Cloning is cheap for GPU frames (a reference count) and copies the
/// pixels for CPU frames.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    /// Presentation timestamp in `time_base` ticks (the stream's time base).
    pub pts: Option<i64>,
    pub time_base: Rational,
    /// Visible (cropped) width and height in pixels.
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: FrameData,
    /// How the samples map to colours. Decoders fill in what the bitstream
    /// says; the pipeline completes it with the container's description
    /// ([`ColorInfo::or`]). Renderers call [`ColorInfo::resolve`] for the
    /// rest.
    pub color: ColorInfo,
}

impl VideoFrame {
    pub fn pts_timestamp(&self) -> Option<Timestamp> {
        self.pts.map(|t| Timestamp::new(t, self.time_base))
    }

    /// The planes of a CPU frame; `None` for a GPU frame.
    pub fn planes(&self) -> Option<&[Plane]> {
        match &self.data {
            FrameData::Cpu(p) => Some(p),
            FrameData::Gpu(_) => None,
        }
    }

    /// The surface of a GPU frame; `None` for a CPU frame.
    pub fn gpu_surface(&self) -> Option<&Arc<dyn GpuSurface>> {
        match &self.data {
            FrameData::Gpu(s) => Some(s),
            FrameData::Cpu(_) => None,
        }
    }

    pub fn is_gpu(&self) -> bool {
        matches!(self.data, FrameData::Gpu(_))
    }

    /// A system-memory copy: the frame itself for CPU frames, a GPU readback otherwise.
    pub fn to_cpu(&self) -> Result<VideoFrame, String> {
        let planes = match &self.data {
            FrameData::Cpu(p) => p.clone(),
            FrameData::Gpu(s) => s.download()?,
        };
        Ok(VideoFrame {
            data: FrameData::Cpu(planes),
            ..self.clone()
        })
    }

    /// Iterates over the visible bytes of every row of every plane, ignoring
    /// stride padding. `None` for GPU frames or if a plane is too small for
    /// the declared size.
    pub fn visible_rows(&self) -> Option<Vec<&[u8]>> {
        let planes = self.planes()?;
        let sizes = self.format.plane_sizes(self.width, self.height);
        if sizes.len() != planes.len() {
            return None;
        }
        let mut rows = Vec::new();
        for (plane, (row_bytes, count)) in planes.iter().zip(sizes) {
            for r in 0..count {
                let start = r * plane.stride;
                rows.push(plane.data.get(start..start + row_bytes)?);
            }
        }
        Some(rows)
    }

    /// 64-bit FNV-1a hash of the visible picture data (CPU frames only;
    /// use [`to_cpu`](Self::to_cpu) first for GPU frames).
    ///
    /// H.264 and HEVC decoding is bit-exact by specification, so two correct
    /// decoders produce the same hash for the same frame. Tests use this to
    /// compare our output against FFmpeg's.
    pub fn content_hash(&self) -> Option<u64> {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for row in self.visible_rows()? {
            for &b in row {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        Some(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_plane_sizes_round_up_chroma() {
        assert_eq!(
            PixelFormat::Nv12.plane_sizes(65, 49),
            vec![(65, 49), (66, 25)]
        );
        assert_eq!(
            PixelFormat::P010.plane_sizes(64, 48),
            vec![(128, 48), (128, 24)]
        );
    }

    #[test]
    fn hash_ignores_stride_padding() {
        let tb = Rational::per_second(25).unwrap_or(Rational::NANOSECOND);
        let mk = |stride: usize| {
            let mut y = vec![0xEE; stride * 2];
            y[0] = 1;
            y[stride] = 2;
            let mut uv = vec![0xEE; stride];
            uv[0] = 3;
            uv[1] = 4;
            VideoFrame {
                pts: Some(0),
                time_base: tb,
                width: 2,
                height: 2,
                format: PixelFormat::Nv12,
                color: Default::default(),
                data: FrameData::Cpu(vec![Plane { data: y, stride }, Plane { data: uv, stride }]),
            }
        };
        let tight = mk(2);
        let mut tight_fixed = tight.clone();
        if let FrameData::Cpu(p) = &mut tight_fixed.data {
            p[0].data = vec![1, 0xEE, 2, 0xEE];
        }
        assert_eq!(tight.content_hash(), tight_fixed.content_hash());
        assert_eq!(mk(2).content_hash(), mk(64).content_hash());
        assert!(mk(2).content_hash().is_some());
    }

    #[derive(Debug)]
    struct FakeSurface;

    impl GpuSurface for FakeSurface {
        fn api(&self) -> &'static str {
            "fake"
        }
        fn download(&self) -> Result<Vec<Plane>, String> {
            Ok(vec![
                Plane {
                    data: vec![7; 4],
                    stride: 2,
                },
                Plane {
                    data: vec![9; 2],
                    stride: 2,
                },
            ])
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn gpu_frames_download_for_hashing() {
        let frame = VideoFrame {
            pts: Some(1),
            time_base: Rational::NANOSECOND,
            width: 2,
            height: 2,
            format: PixelFormat::Nv12,
            color: Default::default(),
            data: FrameData::Gpu(Arc::new(FakeSurface)),
        };
        assert!(frame.is_gpu());
        assert!(frame.content_hash().is_none());
        assert!(
            frame
                .gpu_surface()
                .is_some_and(|s| s.as_any().is::<FakeSurface>())
        );
        let cpu = frame.to_cpu();
        assert!(
            cpu.as_ref()
                .is_ok_and(|c| !c.is_gpu() && c.content_hash().is_some())
        );
    }
}
