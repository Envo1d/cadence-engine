//! `cadence-play`: plays the first audio stream of a local file.
//!
//! ```text
//! cadence-play [--start SECS] [--jump AT:TO] [--volume V] [--device NAME] <file>
//! cadence-play --list-devices
//! ```
//!
//! * `--start` begins playback at `SECS` (seek before starting).
//! * `--jump AT:TO` seeks to `TO` seconds once the clock passes `AT`, to
//!   exercise a seek during playback.
//! * `--volume` is a linear gain (default 1.0).
//!
//! Decoding runs on the main thread and writes into the output's ring
//! buffer, sleeping while the ring is full; the device callback drains it.
//! A status line shows the master clock, how much audio is queued and the
//! underrun count. The full player with video, threads and A/V sync comes
//! in step 4; this tool exists to test the audio path on its own.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use audio_output::{AudioOutput, AudioWriter, OutputConfig};
use engine_audio::{AudioConverter, AudioFrame};
use engine_codec::{AudioDecoder, DecoderOptions, Registry};
use engine_core::{Rational, Timestamp};
use engine_demux::Demuxer;
use engine_media::MediaType;

const USAGE: &str = "usage: cadence-play [--start SECS] [--jump AT:TO] [--volume V] [--device NAME] <file>\n       cadence-play --list-devices";

#[derive(Debug)]
struct Args {
    file: PathBuf,
    start: f64,
    jump: Option<(f64, f64)>,
    volume: f32,
    device: Option<String>,
}

enum Command {
    Play(Args),
    ListDevices,
}

fn parse_args() -> Result<Command, String> {
    let mut file = None;
    let mut start = 0.0;
    let mut jump = None;
    let mut volume = 1.0;
    let mut device = None;
    let mut it = std::env::args_os().skip(1);
    let num = |v: Option<std::ffi::OsString>, what: &str| -> Result<f64, String> {
        v.and_then(|v| v.to_str().and_then(|s| s.parse::<f64>().ok()))
            .filter(|x| x.is_finite() && *x >= 0.0)
            .ok_or_else(|| format!("{what} needs a non-negative number"))
    };
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--list-devices") => return Ok(Command::ListDevices),
            Some("--start") => start = num(it.next(), "--start")?,
            Some("--volume") => volume = num(it.next(), "--volume")? as f32,
            Some("--device") => {
                device = Some(
                    it.next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or("--device needs a name")?,
                );
            }
            Some("--jump") => {
                let v = it.next().and_then(|v| v.into_string().ok());
                let parsed = v.as_deref().and_then(|s| {
                    let (a, b) = s.split_once(':')?;
                    Some((a.parse::<f64>().ok()?, b.parse::<f64>().ok()?))
                });
                jump = Some(parsed.ok_or("--jump needs AT:TO in seconds")?);
            }
            Some(s) if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => file = Some(PathBuf::from(a)),
        }
    }
    Ok(Command::Play(Args {
        file: file.ok_or("no input file")?,
        start,
        jump,
        volume,
        device,
    }))
}

fn main() -> ExitCode {
    let result = match parse_args() {
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
        Ok(Command::ListDevices) => list_devices(),
        Ok(Command::Play(args)) => {
            play(&args).map_err(|e| format!("{}: {e}", args.file.display()).into())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("\nerror: {e}");
            ExitCode::FAILURE
        }
    }
}

type BoxError = Box<dyn std::error::Error>;

fn list_devices() -> Result<(), BoxError> {
    for name in audio_output::list_devices()? {
        println!("{name}");
    }
    Ok(())
}

fn seconds(s: f64) -> Timestamp {
    Timestamp::new((s * 1e9).round() as i64, Rational::NANOSECOND)
}

/// Decoder plus everything needed to turn its frames into device samples.
struct AudioPath {
    stream_index: usize,
    decoder: Box<dyn AudioDecoder>,
    converter: AudioConverter,
    /// Media time before which decoded samples are dropped (pre-roll, seek overshoot).
    trim_before: f64,
    converted: Vec<f32>,
}

impl AudioPath {
    fn convert(&mut self, frame: &AudioFrame) -> Result<(), BoxError> {
        let from = (self.trim_before * f64::from(frame.sample_rate)).round() as i64;
        let samples = frame.samples_from(from);
        if !samples.is_empty() {
            self.converter.push(frame, samples, &mut self.converted)?;
        }
        Ok(())
    }

    fn seek(
        &mut self,
        demuxer: &mut dyn Demuxer,
        writer: &mut AudioWriter,
        to: f64,
    ) -> Result<(), BoxError> {
        demuxer.seek(Duration::from_secs_f64(to))?;
        self.decoder.flush();
        self.converter.reset();
        self.converted.clear();
        self.trim_before = to;
        writer.flush(seconds(to));
        Ok(())
    }
}

fn play(args: &Args) -> Result<(), BoxError> {
    let mut registry = Registry::with_builtin();
    platform_windows::register(&mut registry);

    let mut demuxer = engine_demux::open_file(&args.file)?;
    let duration = demuxer.duration();
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Audio)
        .cloned()
        .ok_or("no audio stream")?;
    let opened = registry.open_audio(&stream, &DecoderOptions::default())?;

    let (mut output, mut writer) = AudioOutput::open(&OutputConfig {
        device: args.device.clone(),
        ..OutputConfig::default()
    })?;
    output.set_volume(args.volume);
    let fmt = output.format();
    let (rate, channels) = stream
        .codec
        .audio()
        .map_or((0, 0), |a| (a.sample_rate, a.channels));
    println!(
        "input : #{} {} {rate} Hz, {channels} ch via {}",
        stream.index, stream.codec.codec, opened.backend
    );
    println!(
        "output: {} ({}), {} Hz, {} ch, device samples {}",
        output.device_name(),
        output.host_name(),
        fmt.sample_rate,
        fmt.channels,
        fmt.device_sample
    );

    let mut path = AudioPath {
        stream_index: stream.index,
        decoder: opened.decoder,
        converter: AudioConverter::new(fmt.sample_rate, fmt.channels)?,
        trim_before: 0.0,
        converted: Vec::new(),
    };
    if args.start > 0.0 {
        path.seek(demuxer.as_mut(), &mut writer, args.start)?;
    }

    let mut jump = args.jump;
    let mut status = Status::new(duration);
    let mut eof = false;
    loop {
        // 1. Hand converted samples to the device, waiting while the ring is full.
        let mut off = 0;
        while off < path.converted.len() {
            off += writer.write(&path.converted[off..]);
            if off < path.converted.len() {
                if !output.is_playing() {
                    // Ring pre-filled: start the device.
                    output.play()?;
                }
                std::thread::sleep(Duration::from_millis(5));
                status.show(&output, &writer);
                if let Some(e) = output.poll_error() {
                    return Err(e.into());
                }
                if let Some((at, to)) = jump {
                    if output.clock().position().as_secs_f64() >= at {
                        jump = None;
                        println!("\njump {at:.2} s -> {to:.2} s");
                        path.seek(demuxer.as_mut(), &mut writer, to)?;
                        eof = false;
                        break;
                    }
                }
            }
        }
        path.converted.clear();
        if eof {
            break;
        }

        // 2. Decode the next audio packet (or drain at end of file).
        match demuxer.read_packet()? {
            Some(p) if p.stream_index == path.stream_index => {
                if let Err(e) = path.decoder.send_packet(&p) {
                    status.decode_errors += 1;
                    eprintln!("\ndecode error: {e}");
                }
            }
            Some(_) => continue,
            None => {
                path.decoder.send_eof()?;
                eof = true;
            }
        }
        while let Some(frame) = path.decoder.receive_frame()? {
            path.convert(&frame)?;
        }
        if eof {
            path.converter.finish(&mut path.converted)?;
        }
    }

    // 3. Let the device play out what is queued.
    writer.finish();
    output.play()?;
    while !writer.is_drained() {
        std::thread::sleep(Duration::from_millis(10));
        status.show(&output, &writer);
        if let Some(e) = output.poll_error() {
            return Err(e.into());
        }
    }
    std::thread::sleep(output.clock().latency() + Duration::from_millis(20));
    status.show(&output, &writer);
    println!();
    let stats = output.stats();
    println!(
        "done: {} callbacks, {} underruns, {} decode errors, latency {:.1} ms",
        stats.callbacks,
        stats.underruns,
        status.decode_errors,
        output.clock().latency().as_secs_f64() * 1e3
    );
    Ok(())
}

struct Status {
    duration: Option<Duration>,
    last: Instant,
    decode_errors: u64,
}

impl Status {
    fn new(duration: Option<Duration>) -> Self {
        Self {
            duration,
            last: Instant::now() - Duration::from_secs(1),
            decode_errors: 0,
        }
    }

    fn show(&mut self, output: &AudioOutput, writer: &AudioWriter) {
        if self.last.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.last = Instant::now();
        let fmt = output.format();
        let per_ms = f64::from(fmt.sample_rate) * f64::from(fmt.channels) / 1e3;
        let total = self
            .duration
            .map_or_else(|| "?".to_string(), |d| format!("{:.2}", d.as_secs_f64()));
        print!(
            "\r{:>7.2} / {total} s   queued {:>4.0} ms   underruns {}   ",
            output.clock().position().as_secs_f64(),
            writer.queued() as f64 / per_ms,
            output.stats().underruns
        );
        let _ = std::io::stdout().flush();
    }
}
