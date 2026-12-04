use std::sync::Arc;

use engine_media::{MediaType, StreamInfo};

use crate::{
    AudioDecoder, BackendKind, DecodeError, DecoderBackend, DecoderOptions, Result, VideoDecoder,
};

/// How hardware-accelerated backends are treated when opening a video decoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HardwarePolicy {
    /// Try hardware backends first, fall back to software.
    #[default]
    Prefer,
    /// Use software backends only.
    Disable,
    /// Use hardware backends only; fail if none works.
    Require,
}

/// A decoder together with the backend that produced it.
#[derive(Debug)]
pub struct Opened<D> {
    pub decoder: D,
    pub backend: &'static str,
    pub kind: BackendKind,
}

/// An ordered collection of decoder backends.
///
/// Backends are tried in registration order (after hardware/software
/// ordering for video, see [`HardwarePolicy`]). Shared via `Arc` so one
/// registry can serve several players.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    backends: Vec<Arc<dyn DecoderBackend>>,
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry with this crate's pure-Rust backends: PCM, MP3, AAC, Vorbis, FLAC, Opus.
    pub fn with_builtin() -> Self {
        let mut r = Self::new();
        r.register(crate::pcm::PcmBackend);
        r.register(crate::mp3::Mp3Backend);
        r.register(crate::aac::AacBackend);
        r.register(crate::vorbis::VorbisBackend);
        r.register(crate::flac::FlacBackend);
        r.register(crate::opus::OpusBackend);
        r
    }

    /// Appends a backend (lowest priority so far).
    pub fn register(&mut self, backend: impl DecoderBackend + 'static) {
        self.backends.push(Arc::new(backend));
    }

    /// Inserts a backend with the highest priority.
    pub fn register_first(&mut self, backend: impl DecoderBackend + 'static) {
        self.backends.insert(0, Arc::new(backend));
    }

    pub fn backends(&self) -> impl Iterator<Item = &dyn DecoderBackend> {
        self.backends.iter().map(|b| &**b)
    }

    pub fn open_audio(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Opened<Box<dyn AudioDecoder>>> {
        if stream.media_type != MediaType::Audio {
            return Err(DecodeError::Unsupported(format!(
                "stream {} is not audio",
                stream.index
            )));
        }
        let candidates: Vec<_> = self.backends.iter().collect();
        open_first(stream, &candidates, |b| b.open_audio(stream, options))
    }

    pub fn open_video(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
    ) -> Result<Opened<Box<dyn VideoDecoder>>> {
        self.open_video_excluding(stream, options, &[])
    }

    /// Like [`open_video`](Self::open_video), skipping the backends named in
    /// `exclude`. Used to fall back after a decoder failed mid-stream: the
    /// caller excludes every backend it has already tried.
    pub fn open_video_excluding(
        &self,
        stream: &StreamInfo,
        options: &DecoderOptions,
        exclude: &[&str],
    ) -> Result<Opened<Box<dyn VideoDecoder>>> {
        if stream.media_type != MediaType::Video {
            return Err(DecodeError::Unsupported(format!(
                "stream {} is not video",
                stream.index
            )));
        }
        let mut candidates: Vec<_> = self
            .backends
            .iter()
            .filter(|b| match options.hardware {
                HardwarePolicy::Prefer => true,
                HardwarePolicy::Disable => b.kind() == BackendKind::Software,
                HardwarePolicy::Require => b.kind() == BackendKind::Hardware,
            })
            .filter(|b| !exclude.contains(&b.name()))
            .collect();
        // Stable: keeps registration order within each kind.
        candidates.sort_by_key(|b| b.kind() != BackendKind::Hardware);
        open_first(stream, &candidates, |b| b.open_video(stream, options))
    }
}

fn open_first<D>(
    stream: &StreamInfo,
    candidates: &[&Arc<dyn DecoderBackend>],
    open: impl Fn(&dyn DecoderBackend) -> Result<D>,
) -> Result<Opened<D>> {
    let codec = &stream.codec.codec;
    let mut attempts = Vec::new();
    for b in candidates.iter().filter(|b| b.supports(codec)) {
        match open(&***b) {
            Ok(decoder) => {
                return Ok(Opened {
                    decoder,
                    backend: b.name(),
                    kind: b.kind(),
                });
            }
            Err(e) => attempts.push((b.name(), e.to_string())),
        }
    }
    Err(DecodeError::NoDecoder {
        codec: codec.to_string(),
        attempts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_core::Rational;
    use engine_media::{CodecId, CodecParameters, Packet};
    use engine_video::VideoFrame;

    #[derive(Debug)]
    struct Fake {
        name: &'static str,
        kind: BackendKind,
        works: bool,
    }

    #[derive(Debug)]
    struct FakeDecoder;

    impl VideoDecoder for FakeDecoder {
        fn send_packet(&mut self, _: &Packet) -> Result<()> {
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Option<VideoFrame>> {
            Ok(None)
        }
        fn send_eof(&mut self) -> Result<()> {
            Ok(())
        }
        fn flush(&mut self) {}
    }

    impl DecoderBackend for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn kind(&self) -> BackendKind {
            self.kind
        }
        fn supports(&self, codec: &CodecId) -> bool {
            *codec == CodecId::H264
        }
        fn open_video(&self, _: &StreamInfo, _: &DecoderOptions) -> Result<Box<dyn VideoDecoder>> {
            if self.works {
                Ok(Box::new(FakeDecoder))
            } else {
                Err(DecodeError::Unsupported("no device".into()))
            }
        }
    }

    fn with(hardware: HardwarePolicy) -> DecoderOptions {
        DecoderOptions {
            hardware,
            ..DecoderOptions::default()
        }
    }

    fn h264() -> StreamInfo {
        let tb = Rational::per_second(25).unwrap_or(Rational::NANOSECOND);
        StreamInfo::new(0, CodecParameters::new(CodecId::H264), tb)
    }

    fn registry(hw_works: bool) -> Registry {
        let mut r = Registry::new();
        r.register(Fake {
            name: "sw",
            kind: BackendKind::Software,
            works: true,
        });
        r.register(Fake {
            name: "hw",
            kind: BackendKind::Hardware,
            works: hw_works,
        });
        r
    }

    #[test]
    fn hardware_is_preferred_and_falls_back() -> Result<()> {
        assert_eq!(
            registry(true)
                .open_video(&h264(), &with(HardwarePolicy::Prefer))?
                .backend,
            "hw"
        );
        assert_eq!(
            registry(false)
                .open_video(&h264(), &with(HardwarePolicy::Prefer))?
                .backend,
            "sw"
        );
        assert_eq!(
            registry(true)
                .open_video(&h264(), &with(HardwarePolicy::Disable))?
                .backend,
            "sw"
        );
        Ok(())
    }

    #[test]
    fn failures_are_reported_per_backend() {
        let err = registry(false)
            .open_video(&h264(), &with(HardwarePolicy::Require))
            .err();
        match err {
            Some(DecodeError::NoDecoder { attempts, .. }) => {
                assert_eq!(attempts, vec![("hw", "unsupported: no device".to_owned())]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn excluded_backends_are_skipped() -> Result<()> {
        let r = registry(true);
        let prefer = with(HardwarePolicy::Prefer);
        assert_eq!(
            r.open_video_excluding(&h264(), &prefer, &["hw"])?.backend,
            "sw"
        );
        assert!(
            r.open_video_excluding(&h264(), &prefer, &["hw", "sw"])
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn unclaimed_codec_has_no_attempts() {
        let tb = Rational::per_second(25).unwrap_or(Rational::NANOSECOND);
        let s = StreamInfo::new(0, CodecParameters::new(CodecId::Vp9), tb);
        let err = registry(true)
            .open_video(&s, &with(HardwarePolicy::Prefer))
            .err();
        assert!(
            matches!(err, Some(DecodeError::NoDecoder { attempts, .. }) if attempts.is_empty())
        );
    }
}
