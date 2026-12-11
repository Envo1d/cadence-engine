//! `cadence-decode`: decodes the first audio and video stream of a file and
//! reports which backend was used, how many frames came out and how fast.
//!
//! ```text
//! cadence-decode [--hw | --sw] [--threads N] [--backend NAME] [--hashes] [--wav OUT.wav]
//!                [--convert WxH [--snapshot OUT.ppm]] <file>
//! ```
//!
//! * `--hw` requires a hardware video decoder, `--sw` forbids one
//!   (default: prefer hardware, fall back to software).
//! * `--threads` sets the worker threads of software decoders (default: auto).
//! * `--backend NAME` decodes video only with that backend (e.g.
//!   `media-foundation`, `oxideav-h264`), to compare backends on one file.
//! * `--hashes` prints a content hash per video frame in presentation order;
//!   H.264, HEVC, VP8, VP9 and AV1 decoding is bit-exact, so the hashes must
//!   match FFmpeg's.
//! * `--wav` writes the decoded audio (32-bit float, pre-roll trimmed).
//! * `--convert WxH` (Windows) decodes on a shared GPU device and converts
//!   every video frame to BGRA in system memory with the GPU frame
//!   converter, scaled to fit `W` x `H`, as the gpui view does, and reports
//!   the cost per frame: the display path of 2K/4K video.
//! * `--snapshot` saves the last converted frame as a PPM image and prints
//!   the colour description of the frames, e.g. to check HDR tone mapping.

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
    backend: Option<String>,
    wav: Option<PathBuf>,
    convert: Option<(u32, u32)>,
    snapshot: Option<PathBuf>,
    file: PathBuf,
}

const USAGE: &str = "usage: cadence-decode [--hw | --sw] [--threads N] [--backend NAME] [--hashes] \
                     [--wav OUT.wav] [--convert WxH [--snapshot OUT.ppm]] <file>";

fn parse_args() -> Result<Args, String> {
    let mut options = DecoderOptions::default();
    let mut hashes = false;
    let mut backend = None;
    let mut wav = None;
    let mut convert = None;
    let mut snapshot = None;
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
            Some("--backend") => {
                let name = it.next().and_then(|n| n.into_string().ok());
                backend = Some(name.ok_or("--backend needs a name")?);
            }
            Some("--snapshot") => {
                snapshot = Some(PathBuf::from(it.next().ok_or("--snapshot needs a path")?));
            }
            Some("--wav") => wav = Some(PathBuf::from(it.next().ok_or("--wav needs a path")?)),
            Some("--convert") => {
                let size = it.next().and_then(|v| {
                    let (w, h) = v.to_str()?.split_once('x')?;
                    Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
                });
                let size = size.filter(|&(w, h)| w > 0 && h > 0);
                convert = Some(size.ok_or("--convert needs a size like 1920x1080")?);
            }
            Some(s) if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => file = Some(PathBuf::from(a)),
        }
    }
    Ok(Args {
        options,
        hashes,
        backend,
        wav,
        convert,
        snapshot,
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
    // Before the platform, as the facade does: FFmpeg outranks Media
    // Foundation's software decoder (hardware decoders still come first).
    #[cfg(feature = "ffmpeg")]
    codec_ffmpeg::register(&mut registry);
    let mut converter = match args.convert {
        Some(max) => Some(Converter::new(&mut registry, max, args.snapshot.is_some())?),
        None => {
            platform_windows::register(&mut registry);
            None
        }
    };
    // After the platform: Media Foundation keeps the H.264 it decodes;
    // oxideav-h264 takes High 10, 4:2:2 and 4:4:4 (and everything when the
    // platform has no decoder).
    codec_h264::register(&mut registry);
    // Experimental, for comparison only: `--backend rust-h264`.
    codec_rust_h264::register(&mut registry);

    let mut demuxer = engine_demux::open_file(&args.file)?;
    let streams = demuxer.streams().to_vec();
    let audio_stream = streams.iter().find(|s| s.media_type == MediaType::Audio);
    let video_stream = streams.iter().find(|s| s.media_type == MediaType::Video);
    // As the pipeline does: the container fills what the bitstream leaves out.
    if let (Some(c), Some(v)) = (
        converter.as_mut(),
        video_stream.and_then(|s| s.codec.video()),
    ) {
        c.container = v.color;
    }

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
        let exclude: Vec<&str> = match &args.backend {
            Some(only) => {
                let names: Vec<&str> = registry.backends().map(|b| b.name()).collect();
                if !names.contains(&only.as_str()) {
                    return Err(format!("no backend {only}; have {}", names.join(", ")).into());
                }
                names.into_iter().filter(|n| n != only).collect()
            }
            None => Vec::new(),
        };
        match registry.open_video_excluding(s, &args.options, &exclude) {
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
    let mut v_frames: Vec<FrameHash> = Vec::new();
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
            v_stats.time += t.elapsed();
            receive_video(
                dec.as_mut(),
                &mut v_stats,
                &mut converter,
                &mut v_frames,
                keep_video,
            )?;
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
        v_stats.time += t.elapsed();
        receive_video(
            dec.as_mut(),
            &mut v_stats,
            &mut converter,
            &mut v_frames,
            keep_video,
        )?;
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
    if let Some(c) = &converter {
        c.report();
        if let Some(path) = &args.snapshot {
            c.write_snapshot(path)?;
            println!("wrote {}", path.display());
        }
    }
    if args.hashes {
        v_frames.sort_by_key(|f| f.pts.unwrap_or(i64::MIN));
        for f in &v_frames {
            println!(
                "frame pts={:>8} {}x{} {} hash={:016x}",
                f.pts.map_or("-".into(), |p| p.to_string()),
                f.width,
                f.height,
                f.format,
                f.hash
            );
        }
    }
    if let Some(path) = &args.wav {
        write_wav(path, &a_frames)?;
        println!("wrote {}", path.display());
    }
    Ok(())
}

/// Takes every frame the video decoder has ready. Each is converted (and
/// dropped) before the next is asked for: hardware frames hold a texture
/// of the decoder's small pool, and a decoder whose pool is used up blocks.
fn receive_video(
    dec: &mut dyn VideoDecoder,
    stats: &mut Stats,
    converter: &mut Option<Converter>,
    keep: &mut Vec<FrameHash>,
    keep_video: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let t = Instant::now();
        let frame = dec.receive_frame()?;
        stats.time += t.elapsed();
        let Some(mut f) = frame else { return Ok(()) };
        stats.frames += 1;
        if let Some(c) = converter.as_mut() {
            f.color = f.color.or(c.container);
            c.convert(&f)?;
        }
        if keep_video {
            // Only the hash is kept: whole frames of a long 4K file would
            // not fit in memory. GPU frames are read back for it.
            let cpu = if f.is_gpu() { f.to_cpu()? } else { f };
            keep.push(FrameHash {
                pts: cpu.pts,
                width: cpu.width,
                height: cpu.height,
                format: cpu.format.name(),
                hash: cpu.content_hash().unwrap_or(0),
            });
        }
    }
}

/// What `--hashes` prints for a decoded frame.
struct FrameHash {
    pts: Option<i64>,
    width: u32,
    height: u32,
    format: &'static str,
    hash: u64,
}

/// Times the GPU conversion of decoded frames to BGRA (`--convert`).
struct Converter {
    #[cfg(windows)]
    inner: video_renderer::d3d11::FrameConverter,
    max: (u32, u32),
    out: Option<(u32, u32)>,
    times: Vec<Duration>,
    /// The last image, kept for `--snapshot`.
    last: Option<Vec<u8>>,
    keep_last: bool,
    color: Option<engine_video::ColorInfo>,
    /// The stream's colour description from the container.
    container: engine_video::ColorInfo,
}

impl Converter {
    /// Registers the platform decoders on a shared GPU device, so hardware
    /// frames reach the converter without a copy, as in playback.
    #[cfg(windows)]
    fn new(
        registry: &mut Registry,
        max: (u32, u32),
        keep_last: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let gpu = platform_windows::GpuContext::shared()?;
        platform_windows::register_with_gpu(registry, &gpu);
        Ok(Self {
            inner: video_renderer::d3d11::FrameConverter::new(&gpu)?,
            max,
            out: None,
            times: Vec::new(),
            last: None,
            keep_last,
            color: None,
            container: Default::default(),
        })
    }

    #[cfg(not(windows))]
    fn new(_: &mut Registry, _: (u32, u32), _: bool) -> Result<Self, Box<dyn std::error::Error>> {
        Err("--convert needs the D3D11 converter (Windows only)".into())
    }

    fn convert(&mut self, frame: &VideoFrame) -> Result<(), Box<dyn std::error::Error>> {
        let native = (frame.width, frame.height);
        let aspect = f64::from(native.0) / f64::from(native.1.max(1));
        let (w, h) = video_renderer::output_size(aspect, native, self.max)
            .ok_or("empty frame or output size")?;
        self.out = Some((w, h));
        let t = Instant::now();
        #[cfg(windows)]
        let image = self
            .inner
            .convert(frame, engine_video::Rotation::None, w, h)?;
        self.times.push(t.elapsed());
        self.color.get_or_insert(frame.color);
        #[cfg(windows)]
        if self.keep_last {
            self.last = Some(image);
        }
        Ok(())
    }

    fn report(&self) {
        let mut t: Vec<f64> = self.times.iter().map(|d| d.as_secs_f64() * 1e3).collect();
        if t.is_empty() {
            println!("convert: no frames");
            return;
        }
        t.sort_by(f64::total_cmp);
        let mean = t.iter().sum::<f64>() / t.len() as f64;
        let pct = |p: f64| t[((t.len() - 1) as f64 * p).round() as usize];
        let (w, h) = self.out.unwrap_or_default();
        println!(
            "convert to {w}x{h} BGRA: {} frames, mean {mean:.2} ms, p50 {:.2}, \
             p95 {:.2}, max {:.2} ms ({:.0} fps)",
            t.len(),
            pct(0.5),
            pct(0.95),
            pct(1.0),
            1e3 / mean
        );
        if let Some(c) = &self.color {
            println!(
                "frame colour: {:?} / {:?} / {:?} / {:?}, mastering {:?}, light level {:?}",
                c.primaries, c.transfer, c.matrix, c.range, c.mastering, c.light_level
            );
        }
    }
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

impl Converter {
    /// Writes the last converted image as a binary PPM.
    fn write_snapshot(&self, path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
        let (Some(bgra), Some((w, h))) = (&self.last, self.out) else {
            return Err("--snapshot: no frame was converted".into());
        };
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        for px in bgra.as_chunks::<4>().0 {
            out.extend([px[2], px[1], px[0]]);
        }
        std::fs::write(path, out)?;
        Ok(())
    }
}
