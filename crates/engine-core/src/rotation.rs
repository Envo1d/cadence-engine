//! Display rotation of a video picture.

/// How far a decoded picture must be turned, clockwise, to be shown
/// upright. Containers store it next to the video (an MP4 track's matrix,
/// Matroska's projection roll); phones record portrait video as landscape
/// frames with a 90° rotation.
///
/// Only quarter turns exist: other angles and mirroring are not used for
/// display orientation in practice and are treated as no rotation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Rotation {
    #[default]
    None,
    /// A quarter turn clockwise.
    Cw90,
    /// A half turn.
    Cw180,
    /// Three quarter turns clockwise (a quarter turn counter-clockwise).
    Cw270,
}

impl Rotation {
    /// The rotation for an angle in degrees, clockwise. Any multiple of 90
    /// (negative too) maps to its quarter turn; other angles give `None`.
    pub fn from_degrees(degrees: f64) -> Option<Self> {
        if !degrees.is_finite() {
            return None;
        }
        let quarters = degrees / 90.0;
        if (quarters - quarters.round()).abs() > 1e-6 {
            return None;
        }
        Some(match (quarters.round() as i64).rem_euclid(4) {
            0 => Self::None,
            1 => Self::Cw90,
            2 => Self::Cw180,
            _ => Self::Cw270,
        })
    }

    /// The angle in degrees, clockwise: 0, 90, 180 or 270.
    pub const fn degrees(self) -> u16 {
        match self {
            Self::None => 0,
            Self::Cw90 => 90,
            Self::Cw180 => 180,
            Self::Cw270 => 270,
        }
    }

    /// Whether the picture is shown on its side, so its width and height
    /// swap on screen.
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Self::Cw90 | Self::Cw270)
    }

    /// `(width, height)` as shown after this rotation.
    pub const fn apply(self, size: (u32, u32)) -> (u32, u32) {
        if self.swaps_axes() {
            (size.1, size.0)
        } else {
            size
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degrees_round_trip() {
        for r in [
            Rotation::None,
            Rotation::Cw90,
            Rotation::Cw180,
            Rotation::Cw270,
        ] {
            assert_eq!(Rotation::from_degrees(f64::from(r.degrees())), Some(r));
        }
        assert_eq!(Rotation::from_degrees(-90.0), Some(Rotation::Cw270));
        assert_eq!(Rotation::from_degrees(-180.0), Some(Rotation::Cw180));
        assert_eq!(Rotation::from_degrees(450.0), Some(Rotation::Cw90));
        assert_eq!(Rotation::from_degrees(45.0), None);
        assert_eq!(Rotation::from_degrees(f64::NAN), None);
    }

    #[test]
    fn quarter_turns_swap_axes() {
        assert_eq!(Rotation::Cw90.apply((64, 48)), (48, 64));
        assert_eq!(Rotation::Cw180.apply((64, 48)), (64, 48));
        assert_eq!(Rotation::Cw270.apply((64, 48)), (48, 64));
    }
}
