//! `cadence-probe`: prints what cadence-engine knows about a media file.
//!
//! ```text
//! cadence-probe [--scan] [--packets N] <file>...
//! ```
//!
//! * `--scan` reads every packet for exact per-stream statistics.
//! * `--packets N` lists the first N packets (stream, timestamps, size, flags).

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use engine_media::{MediaParams, StreamInfo};
use engine_metadata::{MediaInfo, ProbeOptions, StreamStats, probe_file};

struct Args {
    scan: bool,
    packets: usize,
    files: Vec<PathBuf>,
}

const USAGE: &str = "usage: cadence-probe [--scan] [--packets N] <file>...";

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        scan: false,
        packets: 0,
        files: Vec::new(),
    };
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--scan") => args.scan = true,
            Some("--packets") => {
                let n = it.next().ok_or("--packets needs a number")?;
                args.packets = n
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or("--packets needs a number")?;
            }
            Some("-h" | "--help") => return Err(String::new()),
            Some(s) if s.starts_with("--") => return Err(format!("unknown option {s}")),
            _ => args.files.push(PathBuf::from(a)),
        }
    }
    if args.files.is_empty() {
        return Err("no input file".to_owned());
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("error: {e}");
            }
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut failed = false;
    for path in &args.files {
        let options = ProbeOptions {
            scan_packets: args.scan,
        };
        match probe_file(path, options) {
            Ok(info) => print!("{}", render(path, &info)),
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                failed = true;
                continue;
            }
        }
        if args.packets > 0
            && let Err(e) = list_packets(path, args.packets)
        {
            eprintln!("{}: {e}", path.display());
            failed = true;
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn render(path: &std::path::Path, info: &MediaInfo) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "File:      {}", path.display());
    let _ = writeln!(o, "Format:    {}", info.format);
    if let Some(size) = info.file_size {
        let _ = writeln!(o, "Size:      {}", human_bytes(size));
    }
    let _ = writeln!(
        o,
        "Duration:  {}",
        info.duration.map_or("unknown".into(), fmt_duration)
    );
    if let Some(br) = info.bit_rate {
        let _ = writeln!(o, "Bit rate:  {}", fmt_bitrate(br));
    }
    for (k, v) in info.tags.iter() {
        let _ = writeln!(o, "  {k}: {v}");
    }
    for p in info.tags.pictures() {
        let _ = writeln!(
            o,
            "  picture: {:?}, {}, {} bytes{}",
            p.kind,
            if p.mime.is_empty() {
                "unknown type"
            } else {
                &p.mime
            },
            p.data.len(),
            if p.description.is_empty() {
                String::new()
            } else {
                format!(", \"{}\"", p.description)
            }
        );
    }
    for (i, s) in info.streams.iter().enumerate() {
        let stats = info.stats.as_ref().and_then(|v| v.get(i));
        render_stream(&mut o, s, stats);
    }
    o.push('\n');
    o
}

fn render_stream(o: &mut String, s: &StreamInfo, stats: Option<&StreamStats>) {
    let c = &s.codec;
    let mut line = format!(
        "Stream #{} [{}]: {} {}",
        s.index, s.container_id, s.media_type, c.codec
    );
    if let Some(p) = &c.profile {
        let _ = write!(line, " ({p})");
    }
    match &c.params {
        MediaParams::Video(v) => {
            let _ = write!(line, ", {}x{}", v.width, v.height);
            if let (Some(dw), Some(dh)) = (v.display_width, v.display_height) {
                let _ = write!(line, " (display {dw}x{dh})");
            }
            if v.rotation.degrees() != 0 {
                let _ = write!(line, ", rotated {} degrees clockwise", v.rotation.degrees());
            }
            if let Some(fr) = s.frame_rate {
                let _ = write!(line, ", {:.3} fps", fr.as_f64());
            }
        }
        MediaParams::Audio(a) => {
            let _ = write!(line, ", {} Hz, {} ch", a.sample_rate, a.channels);
            if let Some(b) = a.bits_per_sample {
                let _ = write!(line, ", {b} bit");
            }
        }
        MediaParams::None => {}
    }
    if let Some(br) = c.bit_rate {
        let _ = write!(line, ", {}", fmt_bitrate(br));
    }
    if let Some(l) = &s.language {
        let _ = write!(line, ", lang {l}");
    }
    if s.is_default {
        line.push_str(" (default)");
    }
    let _ = writeln!(o, "{line}");

    let mut detail = format!("    time base {}", s.time_base);
    if let Some(d) = s.duration_as() {
        let _ = write!(detail, ", duration {}", fmt_duration(d));
    }
    if let Some(n) = s.packet_count {
        let _ = write!(detail, ", {n} packets");
    }
    if let Some(tag) = &c.codec_tag {
        let _ = write!(detail, ", tag {tag}");
    }
    if let Some(x) = &c.extra_data {
        let _ = write!(detail, ", extradata {} B", x.len());
    }
    let _ = writeln!(o, "{detail}");
    if let Some(t) = &s.title {
        let _ = writeln!(o, "    title: {t}");
    }
    if let Some(st) = stats {
        let _ = writeln!(
            o,
            "    scanned: {} packets, {} keyframes, {}",
            st.packets,
            st.keyframes,
            human_bytes(st.bytes)
        );
    }
    for (k, v) in s.tags.iter() {
        let _ = writeln!(o, "    {k}: {v}");
    }
}

fn list_packets(path: &std::path::Path, n: usize) -> Result<(), engine_demux::DemuxError> {
    let mut d = engine_demux::open_file(path)?;
    println!(
        "{:>6} {:>12} {:>12} {:>8} {:>8}  flags",
        "stream", "pts", "dts", "dur", "size"
    );
    for _ in 0..n {
        let Some(p) = d.read_packet()? else { break };
        let ts = |t: Option<i64>| t.map_or("-".to_owned(), |v| v.to_string());
        println!(
            "{:>6} {:>12} {:>12} {:>8} {:>8}  {}",
            p.stream_index,
            ts(p.pts),
            ts(p.dts),
            ts(p.duration),
            p.data.len(),
            if p.is_keyframe { "K" } else { "" }
        );
    }
    println!();
    Ok(())
}

fn fmt_duration(d: Duration) -> String {
    let ms = d.as_millis();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn fmt_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.2} Mb/s", bps as f64 / 1e6)
    } else {
        format!("{} kb/s", bps / 1000)
    }
}

fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}
