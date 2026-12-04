//! Playback speed as an exact fixed-point ratio.

/// Fractional bits of [`Speed`]'s fixed-point representation.
const FRACTION_BITS: u32 = 16;
const ONE_BITS: u32 = 1 << FRACTION_BITS;

/// A playback speed: media time per wall-clock time (1.0 is normal speed,
/// 2.0 plays twice as fast).
///
/// Stored as a 16.16 fixed-point number so that every component agrees on
/// exactly the same ratio: the time stretcher produces `n / speed` output
/// frames for `n` input frames, and the playback clock advances by
/// `frames · speed` for the frames the device plays. With a float the two
/// sides could round differently and drift apart over a long file. The
/// representation also fits an `AtomicU32` ([`to_bits`](Self::to_bits)),
/// so the speed can be handed to real-time code without a lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Speed(u32);

impl Speed {
    /// Normal speed.
    pub const ONE: Self = Self(ONE_BITS);
    /// The slowest supported speed, 0.25.
    pub const MIN: Self = Self(ONE_BITS / 4);
    /// The fastest supported speed, 4.0.
    pub const MAX: Self = Self(ONE_BITS * 4);

    /// The nearest representable speed, clamped to [`MIN`](Self::MIN)..=
    /// [`MAX`](Self::MAX). Not-a-number gives [`ONE`](Self::ONE).
    pub fn new(speed: f64) -> Self {
        if speed.is_nan() {
            return Self::ONE;
        }
        let bits = (speed * f64::from(ONE_BITS)).round();
        // In range after the clamp, so the cast is exact.
        Self(bits.clamp(f64::from(Self::MIN.0), f64::from(Self::MAX.0)) as u32)
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.0) / f64::from(ONE_BITS)
    }

    pub fn is_normal(self) -> bool {
        self == Self::ONE
    }

    /// The raw fixed-point value, for storing in an atomic.
    pub fn to_bits(self) -> u32 {
        self.0
    }

    /// Inverse of [`to_bits`](Self::to_bits); out-of-range values are clamped.
    pub fn from_bits(bits: u32) -> Self {
        Self(bits.clamp(Self::MIN.0, Self::MAX.0))
    }

    /// `frames · speed` in units of 2⁻¹⁶ frames: how far media time
    /// advances while `frames` output frames play. Exact; divide by
    /// [`UNITS_PER_FRAME`](Self::UNITS_PER_FRAME) for whole frames.
    pub fn media_units(self, frames: u64) -> u64 {
        frames.saturating_mul(u64::from(self.0))
    }

    /// Media units ([`media_units`](Self::media_units)) per media frame.
    pub const UNITS_PER_FRAME: u64 = ONE_BITS as u64;
}

impl Default for Speed {
    fn default() -> Self {
        Self::ONE
    }
}

impl std::fmt::Display for Speed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x", self.as_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_and_clamps() {
        assert_eq!(Speed::new(1.0), Speed::ONE);
        assert_eq!(Speed::new(1.5).as_f64(), 1.5);
        assert_eq!(Speed::new(0.1), Speed::MIN);
        assert_eq!(Speed::new(100.0), Speed::MAX);
        assert_eq!(Speed::new(f64::NAN), Speed::ONE);
        assert_eq!(Speed::new(f64::INFINITY), Speed::MAX);
        assert_eq!(Speed::from_bits(0), Speed::MIN);
        assert_eq!(Speed::from_bits(Speed::new(2.0).to_bits()).as_f64(), 2.0);
        assert_eq!(Speed::new(1.25).to_string(), "1.25x");
    }

    #[test]
    fn media_units_are_exact() {
        let s = Speed::new(1.5);
        assert_eq!(s.media_units(1000) / Speed::UNITS_PER_FRAME, 1500);
        assert_eq!(Speed::ONE.media_units(7), 7 * Speed::UNITS_PER_FRAME);
    }
}
