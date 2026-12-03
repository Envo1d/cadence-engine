//! Channel count conversion ("up/down-mixing").
//!
//! Decoders report how many channels they produce; the sound card wants its
//! own count. A [`ChannelMixer`] maps one to the other with a fixed gain
//! matrix: `out[o] = Σ in[i] · gain[o][i]`.
//!
//! Channel order follows the WAVE / Media Foundation convention, which is
//! also what AAC and MP3 decoders emit after their own reordering:
//! `FL FR FC LFE BL BR SL SR`. Only the counts are known here (containers
//! rarely carry a reliable channel mask), so the layout is inferred from the
//! count: 1 = mono, 2 = stereo, 6 = 5.1, 8 = 7.1.

/// −3 dB, the standard ITU-R BS.775 weight for folding centre and surround into stereo.
const MINUS_3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Converts interleaved audio from `input` channels to `output` channels.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelMixer {
    input: usize,
    output: usize,
    /// `output × input` gains, row-major. `None` when the mapping is the identity.
    matrix: Option<Vec<f32>>,
}

impl ChannelMixer {
    /// Returns `None` if either count is zero.
    pub fn new(input: u16, output: u16) -> Option<Self> {
        if input == 0 || output == 0 {
            return None;
        }
        let (input, output) = (usize::from(input), usize::from(output));
        let matrix = (input != output).then(|| build_matrix(input, output));
        Some(Self {
            input,
            output,
            matrix,
        })
    }

    pub fn input_channels(&self) -> usize {
        self.input
    }

    pub fn output_channels(&self) -> usize {
        self.output
    }

    pub fn is_passthrough(&self) -> bool {
        self.matrix.is_none()
    }

    /// Appends the converted samples to `out`. A trailing partial frame in
    /// `input` is ignored.
    pub fn process(&self, input: &[f32], out: &mut Vec<f32>) {
        let Some(matrix) = &self.matrix else {
            out.extend_from_slice(input);
            return;
        };
        let frames = input.len() / self.input;
        out.reserve(frames * self.output);
        for frame in input.chunks_exact(self.input) {
            for row in matrix.chunks_exact(self.input) {
                let s: f32 = row.iter().zip(frame).map(|(g, x)| g * x).sum();
                out.push(s);
            }
        }
    }
}

fn build_matrix(input: usize, output: usize) -> Vec<f32> {
    let mut m = vec![0.0f32; input * output];
    let mut set = |o: usize, i: usize, g: f32| {
        if o < output && i < input {
            m[o * input + i] = g;
        }
    };
    match (input, output) {
        // Mono to anything: same signal on front left and right (or the only channel).
        (1, _) => {
            set(0, 0, 1.0);
            set(1, 0, 1.0);
        }
        // Anything to mono: average of the stereo downmix.
        (_, 1) => {
            let stereo = build_matrix(input, 2);
            for i in 0..input {
                set(0, i, 0.5 * (stereo[i] + stereo[input + i]));
            }
        }
        // 5.1 / 7.1 to stereo (ITU-R BS.775): centre and surrounds at −3 dB, LFE dropped.
        (6 | 8, 2) => {
            set(0, 0, 1.0);
            set(1, 1, 1.0);
            set(0, 2, MINUS_3DB);
            set(1, 2, MINUS_3DB);
            set(0, 4, MINUS_3DB);
            set(1, 5, MINUS_3DB);
            set(0, 6, MINUS_3DB);
            set(1, 7, MINUS_3DB);
            normalize_rows(&mut m, input);
        }
        // Everything else: keep the channels both sides have, drop or zero-fill the rest.
        _ => {
            for c in 0..input.min(output) {
                set(c, c, 1.0);
            }
        }
    }
    m
}

/// Scales rows whose gains sum above 1 so that a full-scale signal on every
/// input channel cannot clip the output.
fn normalize_rows(m: &mut [f32], input: usize) {
    for row in m.chunks_exact_mut(input) {
        let sum: f32 = row.iter().sum();
        if sum > 1.0 {
            row.iter_mut().for_each(|g| *g /= sum);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(input: u16, output: u16, data: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        if let Some(m) = ChannelMixer::new(input, output) {
            m.process(data, &mut out);
        }
        out
    }

    #[test]
    fn identity_is_passthrough() {
        let m = ChannelMixer::new(2, 2);
        assert!(m.as_ref().is_some_and(ChannelMixer::is_passthrough));
        assert_eq!(mix(2, 2, &[0.1, 0.2, 0.3, 0.4]), vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn zero_channels_rejected() {
        assert!(ChannelMixer::new(0, 2).is_none());
        assert!(ChannelMixer::new(2, 0).is_none());
    }

    #[test]
    fn mono_to_stereo_duplicates() {
        assert_eq!(mix(1, 2, &[0.5, -0.25]), vec![0.5, 0.5, -0.25, -0.25]);
        // To 5.1: front left/right only.
        assert_eq!(mix(1, 6, &[1.0]), vec![1.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn stereo_to_mono_averages() {
        assert_eq!(mix(2, 1, &[1.0, 0.0, 0.5, 0.5]), vec![0.5, 0.5]);
    }

    #[test]
    fn surround_downmix_never_clips() {
        let out = mix(6, 2, &[1.0; 6]);
        assert_eq!(out.len(), 2);
        for s in out {
            assert!(s <= 1.0 + 1e-6, "{s}");
            assert!(s > 0.99, "{s}");
        }
        // LFE alone is dropped; centre alone lands equally on both sides.
        assert_eq!(mix(6, 2, &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0]), vec![0.0, 0.0]);
        let c = mix(6, 2, &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        assert!((c[0] - c[1]).abs() < 1e-6 && c[0] > 0.0);
    }

    #[test]
    fn stereo_to_quad_zero_fills() {
        assert_eq!(mix(2, 4, &[0.1, 0.2]), vec![0.1, 0.2, 0.0, 0.0]);
        assert_eq!(mix(4, 2, &[0.1, 0.2, 0.3, 0.4]), vec![0.1, 0.2]);
    }
}
