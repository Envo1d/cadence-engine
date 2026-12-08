//! Opening a player leaves the calling thread's COM apartment alone, so a
//! UI thread can still become single-threaded (`OleInitialize`, which
//! winit and gpui call for drag and drop) before or after it.
#![cfg(windows)]
// The tests call COM's initialisation functions directly.
#![allow(unsafe_code)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use cadence::windows::api::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use cadence::windows::api::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
};
use cadence::windows::api::Win32::System::Ole::{OleInitialize, OleUninitialize};
use cadence::{AudioMode, Player, PlayerConfig, PlayerState, prewarm};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn silent() -> PlayerConfig {
    PlayerConfig {
        audio: AudioMode::Disabled,
        ..PlayerConfig::default()
    }
}

/// Opens the fixture and plays it to the end on this thread.
fn open_and_play() {
    let mut p = match Player::open_with(fixture("h264-aac.mp4"), silent()) {
        Ok(p) => p,
        Err(e) => panic!("open: {e}"),
    };
    assert!(p.play().is_ok());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frames = 0;
    while p.state() != PlayerState::Ended {
        assert!(Instant::now() < deadline, "did not finish");
        if p.update() && p.current_frame().is_some() {
            frames += 1;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(frames > 0, "no frame presented");
}

/// Runs `f` on a fresh thread, so no other test's COM state leaks in.
fn on_fresh_thread(f: impl FnOnce() + Send + 'static) {
    if let Err(panic) = std::thread::spawn(f).join() {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn opens_on_a_single_threaded_apartment_and_keeps_it() {
    on_fresh_thread(|| {
        // SAFETY: no reserved pointer; balanced by OleUninitialize below.
        let ole = unsafe { OleInitialize(None) };
        assert_eq!(ole, Ok(()), "OleInitialize on a fresh thread");

        open_and_play();

        // Still single-threaded: joining the STA again only adds a reference.
        // SAFETY: no reserved pointer; S_OK/S_FALSE are balanced below.
        let again = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        assert!(again == S_OK || again == S_FALSE, "got {again:?}");
        // SAFETY: balances the CoInitializeEx above, then OleInitialize.
        unsafe {
            CoUninitialize();
            OleUninitialize();
        }
    });
}

#[test]
fn opening_first_leaves_the_thread_free_for_ole() {
    on_fresh_thread(|| {
        assert!(prewarm(&silent()).is_ok());
        open_and_play();

        // SAFETY: no reserved pointer; balanced by OleUninitialize below.
        let ole = unsafe { OleInitialize(None) };
        assert!(
            ole.as_ref().err().map(|e| e.code()) != Some(RPC_E_CHANGED_MODE),
            "the engine moved this thread into the multithreaded apartment"
        );
        assert_eq!(ole, Ok(()), "OleInitialize after opening a player");
        // SAFETY: balances the successful OleInitialize above.
        unsafe { OleUninitialize() };
    });
}
