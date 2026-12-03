use std::fmt;
use std::time::Duration;

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// An exact, always-reduced, strictly positive fraction `num / den`.
///
/// Used as a time base: one tick of a timestamp lasts `num / den` seconds.
/// For a 48 kHz audio stream the time base is `1/48000`; for a Matroska file
/// with the default timestamp scale it is `1/1000` (one millisecond).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rational {
    num: u64,
    den: u64,
}

impl Rational {
    /// One nanosecond: the time base of [`Duration`].
    pub const NANOSECOND: Rational = Rational {
        num: 1,
        den: NANOS_PER_SEC,
    };

    /// Creates a reduced fraction. Returns `None` if either part is zero.
    pub const fn new(num: u64, den: u64) -> Option<Self> {
        if num == 0 || den == 0 {
            return None;
        }
        let g = gcd(num, den);
        Some(Self {
            num: num / g,
            den: den / g,
        })
    }

    /// `1 / den`, the most common time-base shape (e.g. a sample rate).
    pub const fn per_second(den: u64) -> Option<Self> {
        Self::new(1, den)
    }

    pub const fn num(self) -> u64 {
        self.num
    }

    pub const fn den(self) -> u64 {
        self.den
    }

    /// The reciprocal: a time base of `1/25` becomes a rate of `25/1`.
    pub fn recip(self) -> Self {
        Self {
            num: self.den,
            den: self.num,
        }
    }

    /// Lossy conversion for display and heuristics only.
    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    /// Converts `ticks` of this time base to a [`Duration`], rounding to the
    /// nearest nanosecond. Negative tick counts have no `Duration` and yield `None`.
    pub fn ticks_to_duration(self, ticks: i64) -> Option<Duration> {
        let nanos = rescale(ticks, self, Self::NANOSECOND);
        u64::try_from(nanos).ok().map(Duration::from_nanos)
    }

    /// Converts a [`Duration`] to ticks of this time base, rounding to the
    /// nearest tick and saturating at `i64::MAX`.
    pub fn duration_to_ticks(self, d: Duration) -> i64 {
        let nanos = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
        rescale(nanos, Self::NANOSECOND, self)
    }
}

impl fmt::Debug for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

impl fmt::Display for Rational {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

/// Converts `value` ticks of time base `from` into ticks of time base `to`,
/// rounding half away from zero. The arithmetic is done in 128 bits, so it is
/// exact for every input; the result saturates at the `i64` range.
pub fn rescale(value: i64, from: Rational, to: Rational) -> i64 {
    // value * (from.num / from.den) / (to.num / to.den)
    let n = i128::from(value) * i128::from(from.num) * i128::from(to.den);
    let d = i128::from(from.den) * i128::from(to.num);
    // d > 0 by construction (all parts are non-zero and < 2^64, product < 2^128).
    let half = d / 2;
    let q = if n >= 0 {
        (n + half) / d
    } else {
        (n - half) / d
    };
    i64::try_from(q).unwrap_or(if q > 0 { i64::MAX } else { i64::MIN })
}

/// A point on a stream's timeline: an integer tick count in a [`Rational`] time base.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Timestamp {
    pub ticks: i64,
    pub time_base: Rational,
}

impl Timestamp {
    pub fn new(ticks: i64, time_base: Rational) -> Self {
        Self { ticks, time_base }
    }

    /// The same instant expressed in another time base (rounded to nearest tick).
    pub fn rescale(self, to: Rational) -> Self {
        Self::new(rescale(self.ticks, self.time_base, to), to)
    }

    /// `None` for instants before zero (e.g. pre-roll samples of an encoder delay).
    pub fn to_duration(self) -> Option<Duration> {
        self.time_base.ticks_to_duration(self.ticks)
    }

    /// Lossy, for display only.
    pub fn as_secs_f64(self) -> f64 {
        self.ticks as f64 * self.time_base.as_f64()
    }
}

const fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(n: u64, d: u64) -> Rational {
        Rational::new(n, d).unwrap_or_else(|| panic!("invalid rational {n}/{d}"))
    }

    #[test]
    fn rational_is_reduced_and_rejects_zero() {
        assert_eq!(r(1_000_000, 1_000_000_000), r(1, 1000));
        assert_eq!(Rational::new(0, 5), None);
        assert_eq!(Rational::new(5, 0), None);
    }

    #[test]
    fn rescale_between_common_time_bases() {
        // 1 second at 90 kHz is 48000 ticks at 48 kHz.
        assert_eq!(rescale(90_000, r(1, 90_000), r(1, 48_000)), 48_000);
        // NTSC frame duration 1001/30000 s expressed in milliseconds rounds to 33.
        assert_eq!(rescale(1, r(1001, 30_000), r(1, 1000)), 33);
        // Rounding is symmetric around zero.
        assert_eq!(rescale(-1, r(1001, 30_000), r(1, 1000)), -33);
    }

    #[test]
    fn rescale_does_not_overflow_and_saturates() {
        assert_eq!(rescale(i64::MAX, r(1, 1), r(1, 1)), i64::MAX);
        assert_eq!(rescale(i64::MAX, r(1, 1), r(1, 1_000_000_000)), i64::MAX);
        assert_eq!(rescale(i64::MIN, r(1, 1), r(1, 1_000_000_000)), i64::MIN);
    }

    #[test]
    fn duration_round_trip() {
        let tb = r(1, 44_100);
        let d = tb.ticks_to_duration(44_100).unwrap_or_default();
        assert_eq!(d, Duration::from_secs(1));
        assert_eq!(tb.duration_to_ticks(Duration::from_millis(500)), 22_050);
        assert_eq!(tb.ticks_to_duration(-1), None);
    }

    #[test]
    fn timestamp_conversion() {
        let ts = Timestamp::new(3003, r(1, 30_000));
        assert_eq!(ts.rescale(r(1, 90_000)).ticks, 9009);
        assert!((ts.as_secs_f64() - 0.1001).abs() < 1e-12);
    }
}
