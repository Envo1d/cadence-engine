//! Measures how long opening a file takes, the way a player opens one.
//!
//! ```text
//! cargo run --release -p cadence --example open_latency -- [--runs N] [--anonymous] [--prewarm] FILE...
//! ```
//!
//! For each file it opens a `cadence::Player` `N` times in a row (default
//! 10) and reports, for the first open and the median of the others:
//!
//! * `open`: until `Player::open` returns;
//! * `first frame`: until `update` has a picture to show (or, for files
//!   without video, until the audio decoder has produced samples).
//!
//! The first open of the process pays one-time costs (driver load, Media
//! Foundation start-up, the shared GPU device); the median is what every
//! later open costs. `--anonymous` prints "file 1", "file 2", ... instead
//! of file names. `--prewarm` calls `cadence::prewarm` first and reports
//! its time, so the first open shows what is left after it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use cadence::{Player, PlayerConfig, prewarm};

fn main() {
    let mut runs = 10usize;
    let mut anonymous = false;
    let mut warm = false;
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--runs" => runs = args.next().and_then(|n| n.parse().ok()).unwrap_or(runs),
            "--anonymous" => anonymous = true,
            "--prewarm" => warm = true,
            _ => files.push(PathBuf::from(a)),
        }
    }
    if files.is_empty() {
        eprintln!("usage: open_latency [--runs N] [--anonymous] [--prewarm] FILE...");
        std::process::exit(2);
    }
    if warm {
        let start = Instant::now();
        let result = prewarm(&PlayerConfig::default());
        println!(
            "prewarm: {} ms (ok={})",
            ms(Some(start.elapsed())),
            result.is_ok()
        );
    }
    for (index, file) in files.iter().enumerate() {
        let name = match file.file_name() {
            Some(n) if !anonymous => n.to_string_lossy().into_owned(),
            _ => format!("file {}", index + 1),
        };
        let mut open = Vec::new();
        let mut first = Vec::new();
        let mut decoder = "-";
        for _ in 0..runs.max(1) {
            let start = Instant::now();
            let mut player = match Player::open_with(file.as_path(), PlayerConfig::default()) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("{name}: {e}");
                    break;
                }
            };
            open.push(start.elapsed());
            let has_video = player.video_stream().is_some();
            let deadline = start + Duration::from_secs(5);
            loop {
                player.update();
                let ready = if has_video {
                    player.current_frame().is_some()
                } else {
                    player.audio_decoder().is_some_and(|d| d.frames > 0)
                };
                if ready || Instant::now() > deadline {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            first.push(start.elapsed());
            decoder = player.video_decoder().map_or("-", |d| d.backend);
        }
        let later = |v: &[Duration]| median(v.get(1..).unwrap_or_default());
        println!(
            "{name} [{decoder}]: open first {} / median {} ms; first frame first {} / median {} ms",
            ms(open.first().copied()),
            ms(later(&open)),
            ms(first.first().copied()),
            ms(later(&first)),
        );
    }
}

fn median(v: &[Duration]) -> Option<Duration> {
    let mut v = v.to_vec();
    v.sort();
    v.get(v.len() / 2).copied()
}

fn ms(d: Option<Duration>) -> String {
    d.map_or_else(|| "-".into(), |d| format!("{:.1}", d.as_secs_f64() * 1e3))
}
