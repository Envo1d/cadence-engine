//! Decodes the audio of the shared fixtures with the built-in backends.
//! Every fixture holds a 440 Hz sine, so a correct decode shows a dominant
//! 440 Hz component and the right amount of audio.

use std::path::PathBuf;
use std::time::Duration;

use engine_audio::AudioFrame;
use engine_codec::{DecoderOptions, Registry};
use engine_demux::open_file;
use engine_media::MediaType;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

struct Decoded {
    backend: &'static str,
    frames: Vec<AudioFrame>,
}

fn decode_audio(name: &str) -> Decoded {
    let mut demuxer = open_file(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned()
        .unwrap_or_else(|| panic!("{name}: no audio stream"));
    let opened = Registry::with_builtin()
        .open_audio(&stream, &DecoderOptions::default())
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut decoder = opened.decoder;
    let mut frames = Vec::new();
    let drain = |d: &mut dyn engine_codec::AudioDecoder, out: &mut Vec<AudioFrame>| {
        while let Some(f) = d.receive_frame().unwrap_or_else(|e| panic!("{name}: {e}")) {
            out.push(f);
        }
    };
    while let Some(p) = demuxer
        .read_packet()
        .unwrap_or_else(|e| panic!("{name}: {e}"))
    {
        if p.stream_index != stream.index {
            continue;
        }
        decoder
            .send_packet(&p)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        drain(&mut *decoder, &mut frames);
    }
    decoder.send_eof().unwrap_or_else(|e| panic!("{name}: {e}"));
    drain(&mut *decoder, &mut frames);
    Decoded {
        backend: opened.backend,
        frames,
    }
}

/// Samples of channel 0 with non-negative timestamps (pre-roll removed).
fn presented_mono(frames: &[AudioFrame]) -> Vec<f32> {
    let mut out = Vec::new();
    for f in frames {
        let start = f.pts.unwrap_or(0);
        let ch = usize::from(f.channels);
        for (i, s) in f.samples.chunks_exact(ch).enumerate() {
            if start + i as i64 >= 0 {
                out.push(s[0]);
            }
        }
    }
    out
}

/// Relative power of `freq` (Goertzel) compared with total signal power.
fn tone_ratio(samples: &[f32], rate: u32, freq: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / f64::from(rate);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    let mut energy = 0.0f64;
    for &x in samples {
        let x = f64::from(x);
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
        energy += x * x;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    // A pure tone of N samples has Goertzel power N^2 A^2 / 4 and energy N A^2 / 2.
    power / (energy * samples.len() as f64 / 2.0)
}

fn check_tone(d: &Decoded, rate: u32, expected: Duration) {
    assert!(d.frames.iter().all(|f| f.sample_rate == rate));
    // Timestamps are continuous: each frame starts where the previous ended.
    for w in d.frames.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        assert_eq!(
            a.pts.map(|p| p + a.frames() as i64),
            b.pts,
            "gap in timestamps"
        );
    }
    let mono = presented_mono(&d.frames);
    let secs = mono.len() as f64 / f64::from(rate);
    let want = expected.as_secs_f64();
    assert!(
        (secs - want).abs() < 0.05,
        "decoded {secs:.3}s, expected ~{want:.3}s"
    );
    let ratio = tone_ratio(&mono, rate, 440.0);
    assert!(
        ratio > 0.9,
        "440 Hz carries only {:.1}% of the power",
        ratio * 100.0
    );
    let peak = mono.iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(peak > 0.05 && peak <= 1.1, "implausible peak {peak}");
}

#[test]
fn aac_lc_in_mp4() {
    let d = decode_audio("h264-aac.mp4");
    assert_eq!(d.backend, "rusty-aac");
    // Priming: the first frame starts at -1024 samples.
    assert_eq!(d.frames[0].pts, Some(-1024));
    check_tone(&d, 44_100, Duration::from_millis(1023));
}

#[test]
fn mp3_in_matroska() {
    let d = decode_audio("hevc-mp3.mkv");
    assert_eq!(d.backend, "rusty-mp3");
    check_tone(&d, 44_100, Duration::from_millis(1000));
}

#[test]
fn pcm_in_wav_is_exact() {
    let d = decode_audio("sine-8k-s16.wav");
    assert_eq!(d.backend, "pcm");
    assert_eq!(d.frames.iter().map(AudioFrame::frames).sum::<usize>(), 8000);
    check_tone(&d, 8000, Duration::from_secs(1));
}

#[test]
fn flush_restarts_timestamps_after_seek() {
    let mut demuxer = open_file(fixture("h264-aac.mp4")).unwrap_or_else(|e| panic!("{e}"));
    let stream = demuxer.streams()[1].clone();
    let mut dec = Registry::with_builtin()
        .open_audio(&stream, &DecoderOptions::default())
        .unwrap_or_else(|e| panic!("{e}"))
        .decoder;
    demuxer
        .seek(Duration::from_millis(500))
        .unwrap_or_else(|e| panic!("{e}"));
    dec.flush();
    let p = loop {
        match demuxer.read_packet() {
            Ok(Some(p)) if p.stream_index == 1 => break p,
            Ok(Some(_)) => continue,
            other => panic!("no audio packet after seek: {other:?}"),
        }
    };
    dec.send_packet(&p).unwrap_or_else(|e| panic!("{e}"));
    let f = dec
        .receive_frame()
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("no frame"));
    let t = f.pts_timestamp().map_or(f64::NAN, |t| t.as_secs_f64());
    // The video keyframe for 0.5 s has DTS 0.32 s (B-frame delay); audio resumes just before it.
    assert!((0.25..=0.5).contains(&t), "first frame after seek at {t}s");
}

#[test]
fn vorbis_in_webm() {
    let d = decode_audio("vp8-vorbis.webm");
    assert_eq!(d.backend, "lewton");
    assert!(d.frames.iter().all(|f| f.channels == 2));
    // The first packet (at -3 ms) only primes the window; audio starts at 0.
    assert_eq!(d.frames[0].pts, Some(0));
    check_tone(&d, 44_100, Duration::from_millis(1000));
}

/// FLAC is lossless: the decoded 16-bit samples must equal FFmpeg's exactly
/// (FNV-1a of `ffmpeg -i av1-flac.mkv -map 0:a -f s16le -`).
#[test]
fn flac_in_matroska_is_bit_exact() {
    let d = decode_audio("av1-flac.mkv");
    assert_eq!(d.backend, "claxon");
    assert_eq!(d.frames[0].pts, Some(0));
    check_tone(&d, 44_100, Duration::from_millis(1000));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut count = 0;
    for s in d.frames.iter().flat_map(|f| &f.samples) {
        let v = (s * 32768.0) as i16;
        for b in v.to_le_bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            count += 1;
        }
    }
    assert_eq!((count, hash), (176_400, 0x788e_8cc9_498b_a915));
}

/// Exactly the samples FFmpeg presents: pre-skip (CodecDelay) gives the
/// first 312 samples negative timestamps, and DiscardPadding trims the end.
#[test]
fn opus_in_webm_is_trimmed_like_ffmpeg() {
    let d = decode_audio("vp9-opus.webm");
    assert_eq!(d.backend, "opus-rs");
    assert!(d.frames.iter().all(|f| f.channels == 2));
    assert_eq!(d.frames[0].pts, Some(-312));
    assert_eq!(presented_mono(&d.frames).len(), 48_000);
    check_tone(&d, 48_000, Duration::from_secs(1));
}

/// DiscardPadding trims Vorbis too: FFmpeg presents exactly 1 s.
#[test]
fn vorbis_end_padding_is_trimmed() {
    let d = decode_audio("vp8-vorbis.webm");
    assert_eq!(presented_mono(&d.frames).len(), 44_100);
}

/// FNV-1a over the samples as 16-bit little-endian PCM.
fn s16_hash(d: &Decoded) -> (usize, u64) {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut count = 0;
    for s in d.frames.iter().flat_map(|f| &f.samples) {
        for b in ((s * 32768.0) as i16).to_le_bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
            count += 1;
        }
    }
    (count, hash)
}

/// Native FLAC and FLAC in Ogg decode to exactly FFmpeg's samples
/// (FNV-1a of `ffmpeg -i sine.flac -f s16le -`; both files hold the same audio).
#[test]
fn flac_files_and_flac_in_ogg_are_bit_exact() {
    for name in ["sine.flac", "flac.oga"] {
        let d = decode_audio(name);
        assert_eq!(d.backend, "claxon", "{name}");
        assert_eq!(s16_hash(&d), (88_200, 0x130de682064661b5), "{name}");
    }
}

/// Ogg Vorbis and Ogg Opus present exactly FFmpeg's number of samples:
/// granule positions trim both ends.
#[test]
fn ogg_vorbis_and_opus_are_trimmed_like_ffmpeg() {
    for (name, rate) in [("vorbis.ogg", 44_100), ("opus.opus", 48_000)] {
        let d = decode_audio(name);
        assert_eq!(presented_mono(&d.frames).len(), rate as usize, "{name}");
        check_tone(&d, rate, Duration::from_secs(1));
    }
}

/// The 5.1 fixtures carry one 440 Hz tone at a different level per channel
/// (FL 1, FR 0.8, FC 0.6, LFE 0.4, BL 0.3, BR 0.2), so a channel that is
/// lost, swapped or mapped to the wrong position shows up as a wrong level.
/// Every decoder must deliver WAVE order (FL FR FC LFE BL BR) whatever the
/// codec's own order is (Vorbis and Opus put FC second).
#[test]
fn surround_channels_arrive_in_wave_order() {
    const LEVELS: [f64; 6] = [1.0, 0.8, 0.6, 0.4, 0.3, 0.2];
    // The AAC and Vorbis encoders low-pass the LFE channel (about 120 Hz),
    // which removes the tone there; FFmpeg decodes the same (-42 and -33 dB).
    for (name, lfe_kept) in [
        ("pcm-s24-5.1.wav", true),
        ("aac-5.1.m4a", false),
        ("vorbis-5.1.ogg", false),
        ("opus-5.1.opus", true),
    ] {
        let d = decode_audio(name);
        assert!(d.frames.iter().all(|f| f.channels == 6), "{name}");
        let mut energy = [0.0f64; 6];
        for f in &d.frames {
            for frame in f.samples.as_chunks::<6>().0 {
                for (e, &s) in energy.iter_mut().zip(frame) {
                    *e += f64::from(s) * f64::from(s);
                }
            }
        }
        let rms: Vec<f64> = energy.iter().map(|e| (e / energy[0]).sqrt()).collect();
        for (ch, (&got, &want)) in rms.iter().zip(&LEVELS).enumerate() {
            let want = if ch == 3 && !lfe_kept { 0.0 } else { want };
            assert!(
                (got - want).abs() < 0.05,
                "{name}: channel {ch} level {got:.3}, want {want}"
            );
        }
    }
}
