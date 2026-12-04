//! `cadence-decode`: decodes the first audio and video stream of a file and
//! reports which backend was used, how many frames came out and how fast.
//!
//! ```text
//! cadence-decode [--hw | --sw] [--threads N] [--hashes] [--wav OUT.wav] <file>
//! ```
//!
//! * `--hw` requires a hardware video decoder, `--sw` forbids one
//!   (default: prefer hardware, fall back to software).
//! * `--threads` sets the worker threads of software decoders (default: auto).
//! * `--hashes` prints a content hash per video frame in presentation order;
//!   H.264, HEVC, VP8, VP9 and AV1 decoding is bit-exact, so the hashes must
//!   match FFmpeg's.
//! * `--wav` writes the decoded audio (32-bit float, pre-roll trimmed).

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use engine_audio::AudioFrame;
use std::num::NonZeroUsize;

use engine_codec::{AudioDecoder, DecoderOptions, HardwarePolicy, Registry, VideoDecoder};
use engine_media::MediaType;
use engine_video::VideoFrame;

struct Args {
    options: DecoderOptions,
    hashes: bool,
    wav: Option<PathBuf>,
    file: PathBuf,
}

const USAGE: &str =
    "usage: cadence-decode [--hw | --sw] [--threads N] [--hashes] [--wav OUT.wav] <file>";

fn parse_args() -> Result<Args, String> {
    let mut options = DecoderOptions::default();
    let mut hashes = false;
    let mut wav = None;
    let mut file = None;
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--hw") => options.hardware = HardwarePolicy::Require,
            Some("--sw") => options.hardware = HardwarePolicy::Disable,
            Some("--threads") => {
                let n = it
                    .next()
                    .and_then(|n| n.to_str()?.parse::<NonZeroUsize>().ok());
                options.threads = Some(n.ok_or("--threads needs a positive number")?);
            }
            Some("--hashes") => hashes = true,
            Some("--wav") => wav = Some(PathBuf::from(it.next().ok_or("--wav needs a path")?)),
            Some(s) if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => file = Some(PathBuf::from(a)),
        }
    }
    Ok(Args {
        options,
        hashes,
        wav,
        file: file.ok_or("no input file")?,
    })
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{}: {e}", args.file.display());
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Stats {
    packets: u64,
    frames: u64,
    errors: u64,
    time: Duration,
}

fn run(args: &Args) -> Result<(), Box<dyn std::error::Error>> {
    let mut registry = Registry::with_builtin();
    // Pure-Rust software decoders before the platform's software ones;
    // hardware decoders still come first (see HardwarePolicy).
    codec_av1::register(&mut registry);
    codec_vp9::register(&mut registry);
    codec_vp8::register(&mut registry);
    codec_prores::register(&mut registry);
    platform_windows::register(&mut registry);

    let mut demuxer = engine_demux::open_file(&args.file)?;
    let streams = demuxer.streams().to_vec();
    let audio_stream = streams.iter().find(|s| s.media_type == MediaType::Audio);
    let video_stream = streams.iter().find(|s| s.media_type == MediaType::Video);

    let mut audio: Option<(usize, Box<dyn AudioDecoder>)> = None;
    if let Some(s) = audio_stream {
        match registry.open_audio(s, &args.options) {
            Ok(o) => {
                println!(
                    "audio #{}: {} via {} ({:?})",
                    s.index, s.codec.codec, o.backend, o.kind
                );
                audio = Some((s.index, o.decoder));
            }
            Err(e) => println!("audio #{}: not decoded: {e}", s.index),
        }
    }
    let mut video: Option<(usize, Box<dyn VideoDecoder>)> = None;
    if let Some(s) = video_stream {
        match registry.open_video(s, &args.options) {
            Ok(o) => {
                println!(
                    "video #{}: {} via {} ({:?})",
                    s.index, s.codec.codec, o.backend, o.kind
                );
                video = Some((s.index, o.decoder));
            }
            Err(e) => println!("video #{}: not decoded: {e}", s.index),
        }
    }

    let mut a_stats = Stats::default();
    let mut v_stats = Stats::default();
    let mut a_frames: Vec<AudioFrame> = Vec::new();
    let mut v_frames: Vec<VideoFrame> = Vec::new();
    let keep_video = args.hashes;

    while let Some(p) = demuxer.read_packet()? {
        if let Some((idx, dec)) = audio.as_mut().filter(|(i, _)| *i == p.stream_index) {
            let _ = idx;
            a_stats.packets += 1;
            let t = Instant::now();
            if let Err(e) = dec.send_packet(&p) {
                a_stats.errors += 1;
                eprintln!("audio packet error: {e}");
            }
            while let Some(f) = dec.receive_frame()? {
                a_stats.frames += 1;
                a_frames.push(f);
            }
            a_stats.time += t.elapsed();
        } else if let Some((_, dec)) = video.as_mut().filter(|(i, _)| *i == p.stream_index) {
            v_stats.packets += 1;
            let t = Instant::now();
            if let Err(e) = dec.send_packet(&p) {
                v_stats.errors += 1;
                eprintln!("video packet error: {e}");
            }
            while let Some(f) = dec.receive_frame()? {
                v_stats.frames += 1;
                if keep_video {
                    v_frames.push(f);
                }
            }
            v_stats.time += t.elapsed();
        }
    }
    if let Some((_, dec)) = audio.as_mut() {
        dec.send_eof()?;
        while let Some(f) = dec.receive_frame()? {
            a_stats.frames += 1;
            a_frames.push(f);
        }
    }
    if let Some((_, dec)) = video.as_mut() {
        let t = Instant::now();
        dec.send_eof()?;
        while let Some(f) = dec.receive_frame()? {
            v_stats.frames += 1;
            if keep_video {
                v_frames.push(f);
            }
        }
        v_stats.time += t.elapsed();
    }

    if audio.is_some() {
        let samples: usize = a_frames.iter().map(AudioFrame::frames).sum();
        println!(
            "audio: {} packets -> {} frames, {} samples/channel, {} errors, decode {:.1} ms",
            a_stats.packets,
            a_stats.frames,
            samples,
            a_stats.errors,
            a_stats.time.as_secs_f64() * 1e3
        );
    }
    if video.is_some() {
        let fps = v_stats.frames as f64 / v_stats.time.as_secs_f64().max(1e-9);
        println!(
            "video: {} packets -> {} frames, {} errors, decode {:.1} ms ({fps:.0} fps)",
            v_stats.packets,
            v_stats.frames,
            v_stats.errors,
            v_stats.time.as_secs_f64() * 1e3
        );
    }
    if args.hashes {
        v_frames.sort_by_key(|f| f.pts.unwrap_or(i64::MIN));
        for f in &v_frames {
            println!(
                "frame pts={:>8} {}x{} {} hash={:016x}",
                f.pts.map_or("-".into(), |p| p.to_string()),
                f.width,
                f.height,
                f.format.name(),
                f.content_hash().unwrap_or(0)
            );
        }
    }
    if let Some(path) = &args.wav {
        write_wav(path, &a_frames)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}

/// Writes 32-bit float WAV, dropping samples with negative timestamps.
fn write_wav(path: &PathBuf, frames: &[AudioFrame]) -> std::io::Result<()> {
    let Some(first) = frames.first() else {
        return Err(std::io::Error::other("no audio decoded"));
    };
    let (rate, ch) = (first.sample_rate, first.channels);
    let mut data: Vec<u8> = Vec::new();
    for f in frames {
        let skip = usize::try_from(-f.pts.unwrap_or(0))
            .unwrap_or(0)
            .min(f.frames());
        for s in &f.samples[skip * usize::from(f.channels)..] {
            data.extend_from_slice(&s.to_le_bytes());
        }
    }
    let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
    let block = u32::from(ch) * 4;
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data.len() as u32).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&3u16.to_le_bytes())?; // IEEE float
    w.write_all(&ch.to_le_bytes())?;
    w.write_all(&rate.to_le_bytes())?;
    w.write_all(&(rate * block).to_le_bytes())?;
    w.write_all(&(block as u16).to_le_bytes())?;
    w.write_all(&32u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&(data.len() as u32).to_le_bytes())?;
    w.write_all(&data)?;
    w.flush()
}
