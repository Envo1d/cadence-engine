//! The fixture matrix: every file in `tests/fixtures` played through the
//! real pipeline with the facade's decoders, checked against reference
//! values from FFmpeg (or libopus / libvorbis where FFmpeg's own decoder
//! differs from the reference implementation).
//!
//! For each file: the container, the streams the pipeline picks, every
//! video frame (count, size, bit depth, strictly increasing timestamps,
//! first and last time), the exact number of audio frames, and an exact
//! seek to the middle. Decoding is software only, so results do not depend
//! on the GPU. HEVC needs the platform decoder (Windows: Media Foundation);
//! elsewhere those files must report their video stream as skipped
//! instead. H.264 decodes everywhere (oxideav-h264 after the platform).
//!
//! Every mismatch is collected, so one run shows the whole picture.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine_audio::AudioSink;
use engine_codec::{DecoderOptions, HardwarePolicy, Registry};
use engine_core::{Rotation, Speed, Timestamp};
use engine_io::Source;
use engine_media::{CodecId, ContainerFormat, MediaType, PcmEncoding};
use engine_pipeline::{Pipeline, PipelineConfig, PipelineEvent};

// ---- expectations ---------------------------------------------------------

struct Expect {
    file: &'static str,
    container: ContainerFormat,
    video: Option<Video>,
    audio: Option<Audio>,
}

struct Video {
    stream: usize,
    codec: CodecId,
    /// Decoded (visible) size.
    size: (u32, u32),
    /// Display size declared by the container, for non-square pixels.
    display: Option<(u32, u32)>,
    /// Display rotation declared by the container.
    rotation: Rotation,
    frames: usize,
    bit_depth: u32,
    /// HDR transfer function, declared by the container and on every frame.
    hdr: bool,
    /// Times of the first and last frame, in seconds.
    first: f64,
    last: f64,
}

struct Audio {
    stream: usize,
    codec: CodecId,
    rate: u32,
    channels: u16,
    /// Frames (samples per channel) after priming and padding are trimmed.
    frames: usize,
    /// Time of the first sample, in seconds.
    start: f64,
    /// Where the audio ends on the container's timeline, in seconds, when
    /// its timestamps have a gap; otherwise `start` plus the frames.
    end: Option<f64>,
}

const fn video(
    stream: usize,
    codec: CodecId,
    size: (u32, u32),
    frames: usize,
    first: f64,
    last: f64,
) -> Video {
    Video {
        stream,
        codec,
        size,
        display: None,
        rotation: Rotation::None,
        frames,
        bit_depth: 8,
        hdr: false,
        first,
        last,
    }
}

impl Audio {
    fn end(&self) -> f64 {
        self.end
            .unwrap_or(self.start + self.frames as f64 / f64::from(self.rate))
    }
}

const fn audio(stream: usize, codec: CodecId, rate: u32, channels: u16, frames: usize) -> Audio {
    Audio {
        stream,
        codec,
        rate,
        channels,
        frames,
        start: 0.0,
        end: None,
    }
}

/// 25 frames at 25 fps, 64×48: the shape of most short video fixtures.
const fn video_25(stream: usize, codec: CodecId) -> Video {
    video(stream, codec, (64, 48), 25, 0.0, 0.96)
}

#[allow(clippy::too_many_lines)]
fn matrix() -> Vec<Expect> {
    use CodecId as C;
    use ContainerFormat as F;
    let pcm = |e| C::Pcm(e);
    vec![
        // ---- audio only
        Expect {
            file: "sine-8k-s16.wav",
            container: F::Wav,
            video: None,
            audio: Some(audio(0, pcm(PcmEncoding::S16Le), 8_000, 2, 8_000)),
        },
        Expect {
            file: "pcm-u8.wav",
            container: F::Wav,
            video: None,
            audio: Some(audio(0, pcm(PcmEncoding::U8), 11_025, 1, 2_756)),
        },
        Expect {
            file: "pcm-f32.wav",
            container: F::Wav,
            video: None,
            audio: Some(audio(0, pcm(PcmEncoding::F32Le), 22_050, 1, 2_205)),
        },
        Expect {
            file: "pcm-s24-5.1.wav",
            container: F::Wav,
            video: None,
            audio: Some(audio(0, pcm(PcmEncoding::S24Le), 8_000, 6, 800)),
        },
        Expect {
            file: "sine.flac",
            container: F::Flac,
            video: None,
            audio: Some(audio(0, C::Flac, 44_100, 1, 44_100)),
        },
        Expect {
            file: "flac.oga",
            container: F::Ogg,
            video: None,
            audio: Some(audio(0, C::Flac, 44_100, 1, 44_100)),
        },
        Expect {
            file: "vorbis.ogg",
            container: F::Ogg,
            video: None,
            audio: Some(audio(0, C::Vorbis, 44_100, 2, 44_100)),
        },
        Expect {
            file: "vorbis-5.1.ogg",
            container: F::Ogg,
            video: None,
            // The last granule position says 24000 (Vorbis I, A.2); FFmpeg's Ogg
            // demuxer loses half a short block (23872).
            audio: Some(audio(0, C::Vorbis, 48_000, 6, 24_000)),
        },
        Expect {
            file: "opus.opus",
            container: F::Ogg,
            video: None,
            audio: Some(audio(0, C::Opus, 48_000, 2, 48_000)),
        },
        Expect {
            file: "opus-5.1.opus",
            container: F::Ogg,
            video: None,
            audio: Some(audio(0, C::Opus, 48_000, 6, 24_000)),
        },
        Expect {
            file: "aac-5.1.m4a",
            container: F::Mp4,
            video: None,
            audio: Some(audio(0, C::Aac, 48_000, 6, 24_000)),
        },
        // ---- raw elementary streams
        Expect {
            // LAME gapless header: delay and padding are trimmed (FFmpeg: 44100).
            file: "mp3-vbr.mp3",
            container: F::Mp3,
            video: None,
            audio: Some(audio(0, C::Mp3, 44_100, 2, 44_100)),
        },
        Expect {
            // No Xing header: every decoded sample is kept, as in FFmpeg.
            file: "mp3-cbr-22k.mp3",
            container: F::Mp3,
            video: None,
            audio: Some(audio(0, C::Mp3, 22_050, 1, 23_616)),
        },
        Expect {
            file: "mp2.mp2",
            container: F::Mp3,
            video: None,
            audio: Some(audio(0, C::Mp2, 48_000, 1, 48_384)),
        },
        Expect {
            file: "aac-adts.aac",
            container: F::Adts,
            video: None,
            audio: Some(audio(0, C::Aac, 48_000, 2, 49_152)),
        },
        // ---- H.264 / HEVC (platform decoders)
        Expect {
            file: "h264-aac.mp4",
            container: F::Mp4,
            video: Some(video_25(0, C::H264)),
            audio: Some(audio(1, C::Aac, 44_100, 1, 44_100)),
        },
        // ISO/IEC 23003-5 integer PCM (`ipcm` + `pcmC`), as FFmpeg writes
        // PCM into MP4: one container sample per audio frame.
        Expect {
            file: "h264-ipcm.mp4",
            container: F::Mp4,
            video: Some(video(0, C::H264, (64, 48), 10, 0.0, 0.36)),
            audio: Some(audio(1, pcm(PcmEncoding::S16Le), 8_000, 2, 3_200)),
        },
        Expect {
            file: "h264-aac-live.mkv",
            container: F::Matroska,
            video: Some(video_25(0, C::H264)),
            audio: Some(audio(1, C::Aac, 44_100, 1, 45_056)),
        },
        // Fragmented MP4 as FFmpeg writes it: without an edit list, so the
        // B-frame delay (two frames) and the AAC priming stay in the
        // timestamps, exactly as FFmpeg plays it. FFmpeg also stretches the
        // first audio sample to 3840 ticks, so the audio timeline (which a
        // seek follows) ends at 1.08 s although 49152 samples are decoded. The first file keeps every
        // sample in `moof` boxes (base offsets relative to each `moof`); the
        // second lists the first fragment in `moov` and gives explicit base
        // offsets.
        Expect {
            file: "h264-aac-frag.mp4",
            container: F::Mp4,
            video: Some(video(0, C::H264, (64, 48), 25, 0.08, 1.04)),
            audio: Some(Audio {
                end: Some(1.08),
                ..audio(1, C::Aac, 48_000, 1, 49_152)
            }),
        },
        Expect {
            file: "h264-aac-frag-moov.mp4",
            container: F::Mp4,
            video: Some(video(0, C::H264, (64, 48), 25, 0.08, 1.04)),
            audio: Some(Audio {
                end: Some(1.08),
                ..audio(1, C::Aac, 48_000, 1, 49_152)
            }),
        },
        // Portrait video: landscape frames with a display rotation (the
        // frames are not turned; converters and renderers turn them).
        Expect {
            file: "h264-rot90.mp4",
            container: F::Mp4,
            video: Some(Video {
                rotation: Rotation::Cw90,
                ..video(0, C::H264, (64, 48), 5, 0.0, 0.16)
            }),
            audio: None,
        },
        Expect {
            file: "h264-rot270.mkv",
            container: F::Matroska,
            video: Some(Video {
                rotation: Rotation::Cw270,
                ..video(0, C::H264, (64, 48), 5, 0.0, 0.16)
            }),
            audio: None,
        },
        Expect {
            file: "h264-aac-delay.mp4",
            container: F::Mp4,
            video: Some(video_25(0, C::H264)),
            // An empty edit delays the audio; the media edit presents 34624
            // samples (priming included, as the file says). FFmpeg ignores
            // the edit's end and also decodes the padding (34816).
            audio: Some(Audio {
                start: 0.278_667,
                ..audio(1, C::Aac, 48_000, 1, 34_624)
            }),
        },
        Expect {
            file: "h264-odd-anamorphic.mp4",
            container: F::Mp4,
            video: Some(Video {
                display: Some((132, 38)),
                ..video(0, C::H264, (66, 38), 10, 0.0, 0.36)
            }),
            audio: Some(audio(1, C::Aac, 44_100, 2, 17_640)),
        },
        Expect {
            file: "h264-23976.mp4",
            container: F::Mp4,
            video: Some(video(
                0,
                C::H264,
                (64, 48),
                24,
                0.0,
                23.0 * 1001.0 / 24_000.0,
            )),
            audio: None,
        },
        Expect {
            file: "hevc-mp3.mkv",
            container: F::Matroska,
            video: Some(video_25(0, C::Hevc)),
            audio: Some(audio(1, C::Mp3, 44_100, 1, 44_100)),
        },
        Expect {
            file: "hevc-main10.mkv",
            container: F::Matroska,
            video: Some(Video {
                bit_depth: 10,
                ..video_25(0, C::Hevc)
            }),
            audio: None,
        },
        Expect {
            file: "hevc-hdr10.mkv",
            container: F::Matroska,
            video: Some(Video {
                bit_depth: 10,
                hdr: true,
                ..video(0, C::Hevc, (64, 48), 10, 0.0, 0.36)
            }),
            audio: None,
        },
        Expect {
            file: "hevc-hdr10.mp4",
            container: F::Mp4,
            video: Some(Video {
                bit_depth: 10,
                hdr: true,
                ..video(0, C::Hevc, (64, 48), 10, 0.0, 0.36)
            }),
            audio: None,
        },
        // Subtitle tracks next to the video (their cues: engine-subtitle).
        Expect {
            file: "h264-subs.mkv",
            container: F::Matroska,
            video: Some(video_25(0, C::H264)),
            audio: None,
        },
        // Bitmap subtitles: PGS and two VobSub languages.
        Expect {
            file: "h264-bitmap-subs.mkv",
            container: F::Matroska,
            video: Some(video(0, C::H264, (64, 48), 25, 0.0, 4.8)),
            audio: None,
        },
        Expect {
            file: "h264-movtext.mp4",
            container: F::Mp4,
            video: Some(video_25(0, C::H264)),
            audio: None,
        },
        // A minute with two subtitle tracks (engine-player: delays).
        Expect {
            file: "h264-long-subs.mkv",
            container: F::Matroska,
            video: Some(video(0, C::H264, (64, 48), 600, 0.0, 59.9)),
            audio: None,
        },
        Expect {
            file: "h264-long-subs.mp4",
            container: F::Mp4,
            video: Some(video(0, C::H264, (64, 48), 600, 0.0, 59.9)),
            audio: None,
        },
        Expect {
            file: "vp9-webvtt.webm",
            container: F::WebM,
            video: Some(video_25(0, C::Vp9)),
            audio: None,
        },
        Expect {
            file: "vfr.mkv",
            container: F::Matroska,
            video: Some(video(0, C::H264, (64, 48), 25, 0.0, 1.52)),
            audio: None,
        },
        // ---- pure-Rust video decoders
        Expect {
            file: "av1.mp4",
            container: F::Mp4,
            video: Some(video_25(0, C::Av1)),
            audio: None,
        },
        Expect {
            file: "av1-10bit.mkv",
            container: F::Matroska,
            video: Some(Video {
                bit_depth: 10,
                ..video_25(0, C::Av1)
            }),
            audio: None,
        },
        Expect {
            file: "av1-flac.mkv",
            container: F::Matroska,
            video: Some(video_25(0, C::Av1)),
            audio: Some(audio(1, C::Flac, 44_100, 2, 44_100)),
        },
        Expect {
            file: "vp8-vorbis.webm",
            container: F::WebM,
            video: Some(video_25(0, C::Vp8)),
            audio: Some(audio(1, C::Vorbis, 44_100, 2, 44_100)),
        },
        Expect {
            file: "vp9-opus.webm",
            container: F::WebM,
            video: Some(video_25(0, C::Vp9)),
            audio: Some(audio(1, C::Opus, 48_000, 2, 48_000)),
        },
        Expect {
            file: "vp9-10bit.webm",
            container: F::WebM,
            video: Some(Video {
                bit_depth: 10,
                ..video_25(0, C::Vp9)
            }),
            audio: None,
        },
        Expect {
            file: "two-audio.mkv",
            container: F::Matroska,
            video: Some(video_25(0, C::H264)),
            // The second audio track carries the default flag.
            audio: Some(audio(2, C::Opus, 48_000, 1, 48_000)),
        },
        // Two AAC tracks; the first is the default (MP4: tkhd enabled flag).
        Expect {
            file: "multi-audio.mkv",
            container: F::Matroska,
            video: Some(video_25(0, C::H264)),
            audio: Some(audio(1, C::Aac, 44_100, 2, 44_100)),
        },
        Expect {
            file: "multi-audio.mp4",
            container: F::Mp4,
            video: Some(video_25(0, C::H264)),
            audio: Some(audio(1, C::Aac, 44_100, 2, 44_100)),
        },
        // H.264 profiles Media Foundation refuses: oxideav-h264 decodes them.
        Expect {
            file: "h264-high10.mp4",
            container: F::Mp4,
            video: Some(Video {
                bit_depth: 10,
                ..video(0, C::H264, (64, 48), 10, 0.0, 0.36)
            }),
            audio: None,
        },
        Expect {
            file: "h264-high422.mkv",
            container: F::Matroska,
            video: Some(Video {
                bit_depth: 10,
                ..video(0, C::H264, (64, 48), 10, 0.0, 0.36)
            }),
            audio: None,
        },
        Expect {
            file: "h264-high444.mp4",
            container: F::Mp4,
            video: Some(video(0, C::H264, (64, 48), 10, 0.0, 0.36)),
            audio: None,
        },
        Expect {
            file: "prores-hq.mov",
            container: F::Mp4,
            video: Some(Video {
                bit_depth: 10,
                ..video(0, C::ProRes, (48, 32), 5, 0.0, 0.16)
            }),
            audio: None,
        },
        Expect {
            file: "prores-hq.mkv",
            container: F::Matroska,
            video: Some(Video {
                bit_depth: 10,
                ..video(0, C::ProRes, (48, 32), 5, 0.0, 0.16)
            }),
            audio: None,
        },
        Expect {
            file: "prores-4444.mov",
            container: F::Mp4,
            video: Some(Video {
                bit_depth: 12,
                ..video(0, C::ProRes, (48, 32), 5, 0.0, 0.16)
            }),
            audio: None,
        },
    ]
}

/// Files whose only video stream has no decoder anywhere (MPEG-4 Part 2).
const UNDECODABLE_VIDEO: [&str; 1] = ["mpeg4-part2.mp4"];

/// Whether this platform has a decoder for `codec`.
fn decodable(codec: &CodecId) -> bool {
    cfg!(windows) || *codec != CodecId::Hevc
}

// ---- harness --------------------------------------------------------------

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn registry() -> Registry {
    let mut r = Registry::with_builtin();
    codec_av1::register(&mut r);
    codec_vp9::register(&mut r);
    codec_vp8::register(&mut r);
    codec_prores::register(&mut r);
    platform_windows::register(&mut r);
    codec_h264::register(&mut r);
    r
}

#[derive(Debug, Default)]
struct SinkState {
    samples: usize,
    flushes: Vec<Timestamp>,
    finished: bool,
}

/// Accepts everything at the stream's own format, so the frame count is
/// exactly what the decoder produced after trimming.
#[derive(Debug)]
struct MemorySink {
    rate: u32,
    channels: u16,
    state: Arc<Mutex<SinkState>>,
}

impl AudioSink for MemorySink {
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn write(&mut self, samples: &[f32]) -> usize {
        if let Ok(mut s) = self.state.lock() {
            s.samples += samples.len();
        }
        samples.len()
    }
    fn flush(&mut self, position: Timestamp) {
        if let Ok(mut s) = self.state.lock() {
            s.samples = 0;
            s.flushes.push(position);
            s.finished = false;
        }
    }
    fn finish(&mut self) {
        if let Ok(mut s) = self.state.lock() {
            s.finished = true;
        }
    }
    fn is_drained(&self) -> bool {
        self.state.lock().is_ok_and(|s| s.finished)
    }
    fn set_speed(&mut self, _: Speed) -> bool {
        true
    }
}

/// What one run through the pipeline produced.
#[derive(Debug, Default)]
struct Run {
    audio_stream: Option<usize>,
    video_stream: Option<usize>,
    /// Frame times in seconds, in the order they were taken.
    frames: Vec<f64>,
    sizes: Vec<(u32, u32)>,
    bit_depths: Vec<u32>,
    hdr: Vec<bool>,
    audio_frames: usize,
    last_flush: Option<f64>,
    skipped: Vec<MediaType>,
    errors: Vec<String>,
}

fn play(file: &str, audio: Option<&Audio>, seek: Option<Duration>) -> Result<Run, String> {
    let state = Arc::new(Mutex::new(SinkState::default()));
    let (rate, channels) = audio.map_or((48_000, 2), |a| (a.rate, a.channels));
    let config = PipelineConfig {
        registry: registry(),
        decoder: DecoderOptions {
            hardware: HardwarePolicy::Disable,
            ..DecoderOptions::default()
        },
        ..PipelineConfig::default()
    };
    let sink = MemorySink {
        rate,
        channels,
        state: Arc::clone(&state),
    };
    let p = Pipeline::open(&Source::from(fixture(file)), config, Some(Box::new(sink)))
        .map_err(|e| e.to_string())?;
    if let Some(t) = seek {
        p.seek(t);
    }
    let mut run = Run {
        audio_stream: p.audio_stream().map(|s| s.index),
        video_stream: p.video_stream().map(|s| s.index),
        ..Run::default()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if Instant::now() > deadline {
            return Err(format!("timed out after {} frames", run.frames.len()));
        }
        if let Some(f) = p.take_next_frame() {
            run.frames
                .push(f.pts_timestamp().map_or(f64::NAN, Timestamp::as_secs_f64));
            run.sizes.push((f.width, f.height));
            run.bit_depths.push(f.format.bit_depth());
            run.hdr.push(f.color.is_hdr());
            continue;
        }
        let video_done = p.video_stream().is_none() || p.video_decoded();
        let audio_done = p.audio_stream().is_none() || p.audio_finished();
        if video_done && audio_done && p.queued_frames() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    while let Some(e) = p.poll_event() {
        match e {
            PipelineEvent::StreamSkipped { media, .. } => run.skipped.push(media),
            other => run.errors.push(format!("{other:?}")),
        }
    }
    if let Ok(s) = state.lock() {
        run.audio_frames = s.samples / usize::from(channels.max(1));
        run.last_flush = s.flushes.last().map(|t| t.as_secs_f64());
    }
    Ok(run)
}

/// Collects mismatches instead of stopping at the first.
#[derive(Default)]
struct Report(String);

impl Report {
    fn check<T: PartialEq + std::fmt::Debug>(&mut self, file: &str, what: &str, got: T, want: T) {
        if got != want {
            let _ = writeln!(self.0, "{file}: {what}: got {got:?}, want {want:?}");
        }
    }
    fn fail(&mut self, file: &str, what: &str) {
        let _ = writeln!(self.0, "{file}: {what}");
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-3
}

// ---- tests ----------------------------------------------------------------

/// The table covers every media fixture, so a new file cannot be forgotten.
#[test]
fn matrix_covers_every_fixture() {
    let dir = fixture("");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        panic!("{}", dir.display());
    };
    let known: Vec<&str> = matrix()
        .iter()
        .map(|e| e.file)
        .chain(UNDECODABLE_VIDEO)
        .collect();
    let mut missing: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| !n.ends_with(".yuv") && !n.ends_with(".rs"))
        // Subtitle files and their references: engine-subtitle's tests
        // cover them.
        .filter(|n| {
            ![
                ".srt", ".ass", ".vtt", ".sup", ".idx", ".sub", ".rgb", ".js",
            ]
            .iter()
            .any(|e| n.ends_with(e))
        })
        .filter(|n| !known.contains(&n.as_str()))
        .collect();
    missing.sort();
    assert!(
        missing.is_empty(),
        "fixtures without expectations: {missing:?}"
    );
}

#[test]
fn every_fixture_plays_as_expected() {
    let mut report = Report::default();
    for e in matrix() {
        let f = e.file;
        let Ok(demuxer) = engine_demux::open_source(&Source::from(fixture(f))) else {
            report.fail(f, "does not open");
            continue;
        };
        report.check(f, "container", demuxer.format(), e.container);
        let streams = demuxer.streams();
        let run = match play(f, e.audio.as_ref(), None) {
            Ok(r) => r,
            Err(err) => {
                report.fail(f, &err);
                continue;
            }
        };
        report.check(f, "errors", run.errors.as_slice(), &[][..]);

        match &e.audio {
            Some(a) => {
                report.check(f, "audio stream", run.audio_stream, Some(a.stream));
                let codec = streams.get(a.stream).map(|s| s.codec.codec.clone());
                report.check(f, "audio codec", codec, Some(a.codec.clone()));
                report.check(f, "audio frames", run.audio_frames, a.frames);
            }
            None => report.check(f, "audio stream", run.audio_stream, None),
        }

        let Some(v) = &e.video else {
            report.check(f, "video stream", run.video_stream, None);
            continue;
        };
        let stream = streams.get(v.stream);
        report.check(
            f,
            "video codec",
            stream.map(|s| s.codec.codec.clone()),
            Some(v.codec.clone()),
        );
        let display = stream
            .and_then(|s| s.codec.video())
            .and_then(|p| Some((p.display_width?, p.display_height?)));
        report.check(f, "display size", display, v.display);
        let rotation = stream.and_then(|s| s.codec.video()).map(|p| p.rotation);
        report.check(f, "rotation", rotation, Some(v.rotation));
        let hdr = stream
            .and_then(|s| s.codec.video())
            .map(|p| p.color.is_hdr());
        report.check(f, "container HDR", hdr, Some(v.hdr));
        if !decodable(&v.codec) {
            report.check(
                f,
                "skipped",
                run.skipped.as_slice(),
                &[MediaType::Video][..],
            );
            continue;
        }
        report.check(f, "video stream", run.video_stream, Some(v.stream));
        report.check(f, "skipped", run.skipped.as_slice(), &[][..]);
        report.check(f, "video frames", run.frames.len(), v.frames);
        if !run.frames.windows(2).all(|w| w[0] < w[1]) {
            report.fail(f, &format!("timestamps not increasing: {:?}", run.frames));
        }
        let (first, last) = (run.frames.first(), run.frames.last());
        if !first.is_some_and(|&t| close(t, v.first)) || !last.is_some_and(|&t| close(t, v.last)) {
            report.fail(
                f,
                &format!("first/last {first:?}/{last:?}, want {}/{}", v.first, v.last),
            );
        }
        if run.sizes.iter().any(|&s| s != v.size) {
            report.fail(
                f,
                &format!("frame sizes {:?}, want {:?}", run.sizes, v.size),
            );
        }
        if run.bit_depths.iter().any(|&d| d != v.bit_depth) {
            report.fail(
                f,
                &format!("bit depths {:?}, want {}", run.bit_depths, v.bit_depth),
            );
        }
        if run.hdr.iter().any(|&h| h != v.hdr) {
            report.fail(f, &format!("frame HDR flags {:?}, want {}", run.hdr, v.hdr));
        }
    }
    assert!(report.0.is_empty(), "\n{}", report.0);
}

/// Seeking to the middle shows the frame on screen at the target first,
/// then every later frame, and restarts the audio exactly at the target.
#[test]
fn seeking_to_the_middle_is_exact() {
    let mut report = Report::default();
    for e in matrix() {
        let f = e.file;
        let video = e.video.as_ref().filter(|v| decodable(&v.codec));
        let end = match (video, &e.audio) {
            (Some(v), _) => v.last,
            (None, Some(a)) => a.end(),
            (None, None) => continue,
        };
        // Whole milliseconds, so the expected sample count is exact.
        let target = (end * 500.0).round() / 1000.0;
        let run = match play(f, e.audio.as_ref(), Some(Duration::from_secs_f64(target))) {
            Ok(r) => r,
            Err(err) => {
                report.fail(f, &err);
                continue;
            }
        };
        report.check(f, "errors", run.errors.as_slice(), &[][..]);
        if let Some(a) = &e.audio {
            let want = ((a.end() - target.max(a.start)) * f64::from(a.rate)).round() as usize;
            // Matroska stores timestamps in whole milliseconds, so the packet a
            // seek resumes from is placed to within half a millisecond.
            let tolerance = match e.container {
                ContainerFormat::Matroska | ContainerFormat::WebM => a.rate as usize / 2000 + 1,
                _ => 1,
            };
            if run.audio_frames.abs_diff(want) > tolerance {
                report.fail(
                    f,
                    &format!(
                        "{} audio frames after the seek, want {want}",
                        run.audio_frames
                    ),
                );
            }
            if !run.last_flush.is_some_and(|t| close(t, target)) {
                report.fail(f, &format!("audio flushed at {:?}", run.last_flush));
            }
        }
        if video.is_some() {
            let first = run.frames.first().copied();
            let second = run.frames.get(1).copied();
            let on_screen = first.is_some_and(|t| t <= target + 1e-9)
                && second.is_none_or(|t| t > target + 1e-9);
            if !on_screen {
                report.fail(
                    f,
                    &format!(
                        "first frames after seeking to {target}: {:?}",
                        &run.frames[..run.frames.len().min(3)]
                    ),
                );
            }
            if !run.frames.windows(2).all(|w| w[0] < w[1]) {
                report.fail(f, &format!("timestamps not increasing: {:?}", run.frames));
            }
        }
    }
    assert!(report.0.is_empty(), "\n{}", report.0);
}

/// A stream without a decoder is skipped with an event; the file still
/// plays its other streams, or fails to open if nothing is left.
#[test]
fn undecodable_video_is_skipped() {
    for f in UNDECODABLE_VIDEO {
        match play(f, None, None) {
            Ok(run) => {
                assert_eq!(run.video_stream, None, "{f}");
                assert!(run.skipped.contains(&MediaType::Video), "{f}: {run:?}");
            }
            Err(e) => assert!(e.contains("nothing to play"), "{f}: {e}"),
        }
    }
}
