//! Tests against the real default output device. They play silence, so they
//! are inaudible, and print "SKIPPED" when the machine has no audio device
//! (CI containers, headless servers).

use std::time::{Duration, Instant};

use audio_output::{AudioOutput, AudioWriter, OutputConfig};
use engine_core::{Rational, Timestamp};

fn open() -> Option<(AudioOutput, AudioWriter)> {
    match AudioOutput::open(&OutputConfig::default()) {
        Ok((o, w)) => {
            println!(
                "device: {} via {} ({:?})",
                o.device_name(),
                o.host_name(),
                o.format()
            );
            Some((o, w))
        }
        Err(e) => {
            println!("SKIPPED: no usable audio output ({e})");
            None
        }
    }
}

#[test]
fn plays_silence_and_clock_follows() {
    let Some((mut out, mut w)) = open() else {
        return;
    };
    let f = out.format();
    let total = f.sample_rate as usize * usize::from(f.channels) * 3 / 10; // 300 ms
    let silence = vec![0.0f32; total];
    let mut written = w.write(&silence);
    assert!(written > 0);
    assert!(out.play().is_ok());
    let deadline = Instant::now() + Duration::from_secs(3);
    while written < total && Instant::now() < deadline {
        written += w.write(&silence[written..]);
        std::thread::sleep(Duration::from_millis(5));
    }
    w.finish();
    while !w.is_drained() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(out.clock().latency() + Duration::from_millis(30));
    let pos = out.clock().position().as_secs_f64();
    let stats = out.stats();
    println!(
        "position {pos:.3} s, latency {:?}, {stats:?}",
        out.clock().latency()
    );
    assert!(w.is_drained(), "ring did not drain");
    assert!(
        (pos - 0.3).abs() < 0.02,
        "clock at {pos} s after 300 ms of audio"
    );
    assert_eq!(stats.underruns, 0);
    assert!(out.poll_error().is_none());
}

#[test]
fn pause_freezes_and_seek_while_paused_moves_clock() {
    let Some((mut out, mut w)) = open() else {
        return;
    };
    let f = out.format();
    let silence = vec![0.0f32; f.sample_rate as usize * usize::from(f.channels) / 10];
    w.write(&silence);
    assert!(out.play().is_ok());
    std::thread::sleep(Duration::from_millis(60));
    assert!(out.pause().is_ok());
    let a = out.clock().position();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(out.clock().position(), a, "clock moved while paused");

    let Some(ms) = Rational::new(1, 1000) else {
        panic!("rational");
    };
    w.flush(Timestamp::new(42_000, ms));
    let pos = out.clock().position().as_secs_f64();
    assert!((pos - 42.0).abs() < 1e-9, "{pos}");
    assert_eq!(w.queued(), w.capacity() - w.free());
}

/// The clock never steps back, also during the first callbacks after a
/// start, when WASAPI's reported latency is still settling.
#[test]
fn clock_never_moves_back_after_play() {
    let Some((mut out, mut w)) = open() else {
        return;
    };
    let f = out.format();
    let total = f.sample_rate as usize * usize::from(f.channels) / 2; // 500 ms
    let silence = vec![0.0f32; total];
    let mut written = w.write(&silence);
    assert!(out.play().is_ok());
    let clock = out.clock();
    let start = Instant::now();
    let mut last = 0.0f64;
    let mut worst = 0.0f64;
    let mut samples = 0;
    while start.elapsed() < Duration::from_millis(400) {
        if written < total {
            written += w.write(&silence[written..]);
        }
        let pos = clock.position().as_secs_f64();
        worst = worst.max(last - pos);
        last = pos;
        samples += 1;
        std::hint::spin_loop();
    }
    println!(
        "{samples} reads, largest step back {:.3} ms, latency {:?}",
        worst * 1e3,
        clock.latency()
    );
    // A reader that reads the old state just before a callback publishes
    // can be ahead of the new state by the few microseconds the callback
    // took; anything under one sample period is noise.
    let sample = 1.0 / f64::from(f.sample_rate);
    assert!(worst < sample, "clock moved back by {:.3} ms", worst * 1e3);
    assert!(last > 0.2, "clock at {last} s after 400 ms");
}

#[test]
fn a_reused_output_starts_like_a_new_one() {
    let config = OutputConfig::default();
    let (mut out, mut w) = match AudioOutput::open_reusable(&config) {
        Ok(ow) => ow,
        Err(e) => {
            println!("SKIPPED: no usable audio output ({e})");
            return;
        }
    };
    let f = out.format();
    let chunk = vec![0.0f32; f.sample_rate as usize * usize::from(f.channels) / 20];
    assert!(w.write(&chunk) > 0);
    out.set_volume(0.5);
    assert!(out.play().is_ok());
    std::thread::sleep(Duration::from_millis(30));
    assert!(w.set_speed(engine_core::Speed::new(2.0)));
    // Left queued: the next user must not hear it.
    w.write(&chunk);
    drop(w);
    drop(out);

    let started = Instant::now();
    let Ok((out, mut w)) = AudioOutput::open_reusable(&config) else {
        panic!("reopen failed");
    };
    let reopen = started.elapsed();
    println!("reopened in {reopen:?}");
    assert!(!out.is_playing());
    assert_eq!(out.volume(), 1.0);
    assert_eq!(out.stats().underruns, 0);
    assert_eq!(w.queued(), 0);
    assert_eq!(w.free(), w.capacity());
    assert!(out.clock().position().as_secs_f64().abs() < 1e-9);
    // Speed 1 again: setting 1 is a no-op.
    assert!(w.set_speed(engine_core::Speed::ONE));
    // The whole buffer can be written before playing.
    let full = vec![0.0f32; w.capacity()];
    assert_eq!(w.write(&full), w.capacity());
    drop(w);
    drop(out);
    audio_output::release_idle();
}
