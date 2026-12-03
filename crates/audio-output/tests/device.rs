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
