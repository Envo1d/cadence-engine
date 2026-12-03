//! From decoder output to the sound card's format in one step.
//!
//! [`AudioConverter`] chains a [`ChannelMixer`] and a [`Resampler`]. Mixing
//! runs first, so a 5.1 stream going to a stereo device is resampled as two
//! channels instead of six.
//!
//! If a decoder changes its sample rate or channel count mid-stream (an MP3
//! file that mixes 44.1 and 48 kHz frames, say) the converter drains the old
//! chain and builds a new one transparently.

use crate::AudioFrame;
use crate::mix::ChannelMixer;
use crate::resample::{ResampleError, Resampler};

#[derive(Debug)]
pub struct AudioConverter {
    out_rate: u32,
    out_channels: u16,
    chain: Option<Chain>,
    mixed: Vec<f32>,
}

#[derive(Debug)]
struct Chain {
    in_rate: u32,
    in_channels: u16,
    mixer: ChannelMixer,
    resampler: Resampler,
}

impl AudioConverter {
    /// A converter producing interleaved `f32` at `out_rate` with `out_channels`.
    pub fn new(out_rate: u32, out_channels: u16) -> Result<Self, ResampleError> {
        if out_rate == 0 || out_channels == 0 {
            return Err(ResampleError::InvalidParameters(format!(
                "output {out_rate} Hz, {out_channels} channels"
            )));
        }
        Ok(Self {
            out_rate,
            out_channels,
            chain: None,
            mixed: Vec::new(),
        })
    }

    pub fn output_rate(&self) -> u32 {
        self.out_rate
    }

    pub fn output_channels(&self) -> u16 {
        self.out_channels
    }

    /// Converts `samples` (interleaved, in the format of `frame`) and appends
    /// the result to `out`.
    ///
    /// `samples` is normally `&frame.samples`, or a tail of it after trimming
    /// pre-roll with [`AudioFrame::samples_from`].
    pub fn push(
        &mut self,
        frame: &AudioFrame,
        samples: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<(), ResampleError> {
        self.ensure_chain(frame.sample_rate, frame.channels, out)?;
        let Some(chain) = self.chain.as_mut() else {
            return Err(ResampleError::Process("converter chain missing".into()));
        };
        self.mixed.clear();
        chain.mixer.process(samples, &mut self.mixed);
        chain.resampler.process(&self.mixed, out)
    }

    /// Drains buffered samples at the end of the stream.
    pub fn finish(&mut self, out: &mut Vec<f32>) -> Result<(), ResampleError> {
        match self.chain.as_mut() {
            Some(c) => c.resampler.finish(out),
            None => Ok(()),
        }
    }

    /// Discards buffered samples (after a seek).
    pub fn reset(&mut self) {
        if let Some(c) = self.chain.as_mut() {
            c.resampler.reset();
        }
    }

    fn ensure_chain(
        &mut self,
        in_rate: u32,
        in_channels: u16,
        out: &mut Vec<f32>,
    ) -> Result<(), ResampleError> {
        let matches = self
            .chain
            .as_ref()
            .is_some_and(|c| c.in_rate == in_rate && c.in_channels == in_channels);
        if !matches {
            if let Some(old) = self.chain.as_mut() {
                old.resampler.finish(out)?;
            }
            let mixer = ChannelMixer::new(in_channels, self.out_channels).ok_or_else(|| {
                ResampleError::InvalidParameters(format!("{in_channels} input channels"))
            })?;
            let resampler = Resampler::new(in_rate, self.out_rate, self.out_channels)?;
            self.chain = Some(Chain {
                in_rate,
                in_channels,
                mixer,
                resampler,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(rate: u32, channels: u16, frames: usize) -> AudioFrame {
        AudioFrame {
            pts: Some(0),
            sample_rate: rate,
            channels,
            samples: vec![0.25; frames * usize::from(channels)],
        }
    }

    #[test]
    fn mono_44k_to_stereo_48k() {
        let Ok(mut c) = AudioConverter::new(48_000, 2) else {
            panic!("converter");
        };
        let mut out = Vec::new();
        for _ in 0..10 {
            let f = frame(44_100, 1, 4410);
            assert!(c.push(&f, &f.samples, &mut out).is_ok());
        }
        assert!(c.finish(&mut out).is_ok());
        assert_eq!(out.len(), 48_000 * 2);
        // DC level survives mixing and resampling (away from the edges).
        assert!(out[40_000..40_100].iter().all(|s| (s - 0.25).abs() < 1e-3));
    }

    #[test]
    fn format_change_drains_old_chain() {
        let Ok(mut c) = AudioConverter::new(48_000, 2) else {
            panic!("converter");
        };
        let mut out = Vec::new();
        let a = frame(44_100, 2, 44_100);
        let b = frame(48_000, 2, 48_000);
        assert!(c.push(&a, &a.samples, &mut out).is_ok());
        assert!(c.push(&b, &b.samples, &mut out).is_ok());
        assert!(c.finish(&mut out).is_ok());
        assert_eq!(out.len(), 2 * 48_000 * 2);
    }
}
