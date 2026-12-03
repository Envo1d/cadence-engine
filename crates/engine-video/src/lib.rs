//! Decoded video for `cadence-engine`.
//!
//! A [`VideoFrame`] is a decoded picture in system memory, stored as one or
//! more *planes*. Step 4 adds a GPU-resident variant (a D3D11 texture handed
//! from the hardware decoder straight to the renderer without a copy); until
//! then hardware decoders read their output back into these planes.

use engine_core::{Rational, Timestamp};

/// Memory layout of a decoded picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
}

impl PixelFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::P010 => "p010",
            Self::Yuv420p => "yuv420p",
        }
    }

    /// Bytes per sample (1 for 8-bit formats, 2 for 10-bit in 16-bit containers).
    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::Nv12 | Self::Yuv420p => 1,
            Self::P010 => 2,
        }
    }

    /// Visible bytes per row and row count of each plane for a `width` x
    /// `height` picture.
    pub fn plane_sizes(self, width: u32, height: u32) -> Vec<(usize, usize)> {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let b = self.bytes_per_sample();
        match self {
            Self::Nv12 | Self::P010 => vec![(w * b, h), (cw * 2 * b, ch)],
            Self::Yuv420p => vec![(w, h), (cw, ch), (cw, ch)],
        }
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

/// A decoded picture in system memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    /// Presentation timestamp in `time_base` ticks (the stream's time base).
    pub pts: Option<i64>,
    pub time_base: Rational,
    /// Visible (cropped) width and height in pixels.
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub planes: Vec<Plane>,
}

impl VideoFrame {
    pub fn pts_timestamp(&self) -> Option<Timestamp> {
        self.pts.map(|t| Timestamp::new(t, self.time_base))
    }

    /// Iterates over the visible bytes of every row of every plane, ignoring
    /// stride padding. `None` if a plane is too small for the declared size.
    pub fn visible_rows(&self) -> Option<Vec<&[u8]>> {
        let sizes = self.format.plane_sizes(self.width, self.height);
        if sizes.len() != self.planes.len() {
            return None;
        }
        let mut rows = Vec::new();
        for (plane, (row_bytes, count)) in self.planes.iter().zip(sizes) {
            for r in 0..count {
                let start = r * plane.stride;
                rows.push(plane.data.get(start..start + row_bytes)?);
            }
        }
        Some(rows)
    }

    /// 64-bit FNV-1a hash of the visible picture data.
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
                planes: vec![Plane { data: y, stride }, Plane { data: uv, stride }],
            }
        };
        let tight = mk(2);
        let mut tight_fixed = tight.clone();
        tight_fixed.planes[0].data = vec![1, 0xEE, 2, 0xEE];
        assert_eq!(tight.content_hash(), tight_fixed.content_hash());
        assert_eq!(mk(2).content_hash(), mk(64).content_hash());
        assert!(mk(2).content_hash().is_some());
    }
}
