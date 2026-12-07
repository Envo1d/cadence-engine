//! Measures how picture and sound come back after a seek during playback.
//!
//! ```text
//! cargo run --release -p cadence --example seek_sync -- [--seeks N] [--anonymous] FILE...
//! ```
//!
//! For each file it plays, then seeks `N` times (default 10) to positions
//! spread over the file, each between two keyframes as far as the file
//! allows, and reports the medians of:
//!
//! * `picture`: from the seek until `update` shows the frame at the target;
//! * `ahead`: how far the clock (the sound, with an audio device) had run
//!   past the target when that picture appeared, i.e. how much the picture
//!   started late relative to the sound;
//! * `lag`: the clock minus the shown frame's time 300 ms later, once
//!   playback has settled.
//!
//! `--anonymous` prints "file 1", "file 2", ... instead of file names.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cadence::{Player, PlayerConfig};

fn main() {
    let mut seeks = 10usize;
    let mut anonymous = false;
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--seeks" => seeks = args.next().and_then(|n| n.parse().ok()).unwrap_or(seeks),
            "--anonymous" => anonymous = true,
            _ => files.push(PathBuf::from(a)),
        }
    }
    if files.is_empty() {
        eprintln!("usage: seek_sync [--seeks N] [--anonymous] FILE...");
        std::process::exit(2);
    }
    for (index, file) in files.iter().enumerate() {
        let name = match file.file_name() {
            Some(n) if !anonymous => n.to_string_lossy().into_owned(),
            _ => format!("file {}", index + 1),
        };
        if let Err(e) = measure(&name, file, seeks.max(1)) {
            eprintln!("{name}: {e}");
        }
    }
}

fn measure(name: &str, file: &Path, seeks: usize) -> Result<(), String> {
    let mut player = Player::open_with(file, PlayerConfig::default()).map_err(|e| e.to_string())?;
    let duration = player.duration().ok_or("unknown duration")?;
    if player.video_stream().is_none() {
        return Err("no video".into());
    }
    player.play().map_err(|e| e.to_string())?;
    run(&mut player, Duration::from_millis(300));
    let (mut picture, mut ahead, mut lag) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..seeks {
        // Spread over the file, off any round keyframe position.
        let at =
            duration.mul_f64((i as f64 + 0.5) / seeks as f64 * 0.9) + Duration::from_millis(137);
        let target = at.min(duration.saturating_sub(Duration::from_secs(1)));
        let start = Instant::now();
        player.seek(target);
        let deadline = start + Duration::from_secs(5);
        loop {
            player.update();
            let pts = player.current_frame().and_then(|f| f.pts_timestamp());
            // The frame covering the target, or one just after it.
            let window = Duration::from_millis(100);
            let shown = pts
                .and_then(|t| t.to_duration())
                .is_some_and(|t| t + window > target && t < target + window);
            if shown || Instant::now() > deadline {
                picture.push(start.elapsed());
                ahead.push(player.position().saturating_sub(target));
                break;
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        run(&mut player, Duration::from_millis(300));
        let frame = player
            .current_frame()
            .and_then(|f| f.pts_timestamp())
            .and_then(|t| t.to_duration())
            .unwrap_or_default();
        lag.push(player.position().saturating_sub(frame));
    }
    let decoder = player.video_decoder().map_or("-", |d| d.backend);
    println!(
        "{name} [{decoder}, audio {}]: picture {} ms, ahead {} ms, lag {} ms (medians of {seeks}); ahead max {} ms",
        if player.has_audio_output() {
            "on"
        } else {
            "off"
        },
        ms(median(&picture)),
        ms(median(&ahead)),
        ms(median(&lag)),
        ms(ahead.iter().max().copied()),
    );
    Ok(())
}

/// Calls `update` like a 500 Hz display for `time`.
fn run(player: &mut Player, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        player.update();
        std::thread::sleep(Duration::from_millis(2));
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
