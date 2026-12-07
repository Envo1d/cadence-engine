//! `cadence::prewarm` is optional and safe to repeat.

use cadence::{AudioMode, PlayerConfig, prewarm, release_audio_device};

#[test]
fn prewarming_twice_without_audio_succeeds() {
    let config = PlayerConfig {
        audio: AudioMode::Disabled,
        ..PlayerConfig::default()
    };

    assert!(prewarm(&config).is_ok());
    assert!(prewarm(&config).is_ok());
    release_audio_device();
}
