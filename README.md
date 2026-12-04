# cadence-engine

A native, modular multimedia engine for **local media files**, written in Rust.

cadence-engine owns the parts that make a media engine an engine: container
demuxing, the decoder abstraction and backend registry, the playback
pipeline, A/V synchronisation, resource management and hardware-acceleration
integration. Codec bitstream decoding is delegated to proven Rust crates and
operating-system APIs rather than re-implemented.

Network streaming (HTTP, HLS, DASH, RTSP, ...) is explicitly out of scope.

## Status

| Step | Scope | State |
|---|---|---|
| 1 | Workspace, demuxers (WAV, MP4, Matroska/WebM), `cadence-probe` | done |
| 2 | Decoder abstraction, backend registry, PCM/MP3/AAC, Media Foundation H.264/HEVC | done |
| 3 | Audio output (cpal/WASAPI), resampling, channel mixing, lock-free ring, audio master clock, `cadence-play` | done |
| 4 | Pipeline, A/V sync, D3D11 renderer, player API, `cadence-player`, `cadence` facade crate | done |

Primary platform today is Windows; Linux and macOS follow.

## Workspace

```text
crates/
  engine-core       time bases, timestamps, playback speed, display rotation (no dependencies)
  engine-io         local seekable sources, binary read helpers
  engine-media      data model: streams, codec parameters, packets, tags
  engine-demux      WAV, MP4/MOV (also fragmented), Matroska/WebM, Ogg, FLAC, raw MP3/MP2 and ADTS AAC demuxers
  engine-metadata   media inspection (probe_file)
  engine-audio      decoded audio frames (interleaved f32), channel mixing, resampling, time stretching, lock-free ring
  engine-sync       audio master clock, system clock, playback speed, frame selection for A/V sync
  engine-video      decoded video frames (CPU planes or GPU surfaces), pixel formats, YUV conversion
  engine-codec      decoder traits, backend registry, PCM/MP3/AAC/Vorbis/FLAC/Opus backends (pure Rust), Annex B conversion
  engine-pipeline   demux/decode threads, bounded queues, generation-based seeking
  engine-player     high-level player: play, pause, seek, clock selection, frame to show
  platform-windows  Media Foundation H.264/HEVC/VP9/VP8/AV1 decoding (D3D11/DXVA or software), shared D3D11 device
  codec-av1         software AV1 decoding through rav1d (Rust port of dav1d)
  codec-vp9         software VP9 decoding through vp9-mt (pure Rust, multi-threaded)
  codec-vp8         software VP8 decoding through vp8-decoder (pure Rust)
  codec-prores      software Apple ProRes decoding (422 and 4444) through oxideav-prores
  audio-output      sound card output through cpal (WASAPI on Windows)
  video-renderer    D3D11 video-processor rendering to windows and textures
  cadence           facade for applications: one dependency, Player::open, BGRA frame conversion
  cadence-gpui      gpui integration: VideoPlayer entity and video_view element (Windows, macOS)
tools/
  cadence-probe     command-line media inspector
  cadence-decode    decodes a file and reports backends, frame counts and speed
  cadence-play      plays the audio of a file (test bed for output, resampling and clock)
  cadence-player    windowed video player (Windows): Space, Left/Right, Up/Down, F, Esc
tests/fixtures/     small FFmpeg-generated media files (see scripts/gen-fixtures.sh), played
                    end to end by crates/cadence/tests/matrix.rs
```

## Try it

```console
cargo run -p cadence-probe -- path/to/video.mkv
cargo run -p cadence-probe -- --scan --packets 20 path/to/video.mp4
cargo run -p cadence-decode -- path/to/video.mp4          # prefer hardware
cargo run -p cadence-decode -- --sw --wav out.wav song.mkv
cargo run -p cadence-play -- --list-devices
cargo run -p cadence-play -- --start 30 --volume 0.5 song.mp3
cargo run --release -p cadence-player -- movie.mp4
cargo run --release -p cadence-gpui --example player -- movie.mp4
```

## Using it from an application

```toml
[dependencies]
cadence = { path = "../cadence-engine/crates/cadence" }
```

```rust
let mut player = cadence::Player::open("movie.mp4")?;
player.play()?;
player.set_speed(1.5); // optional: 0.25x to 4x, pitch unchanged
// once per displayed frame:
player.update();
if let Some(frame) = player.current_frame() {
    // Windows + hardware decoding: cadence::d3d11_texture(frame) gives the
    // frame's D3D11 texture and slice; draw it with cadence::windows::VideoRenderer.
}
```

To tune the player, open with a `PlayerConfig`:

```rust
use cadence::{HardwarePolicy, PlayerConfig, Source};

let config = PlayerConfig {
    hardware: HardwarePolicy::Prefer,
    decoder_threads: std::num::NonZeroUsize::new(4),
    frame_queue: 4,
    packet_queue: 128,
    ..PlayerConfig::default()
};
let player = cadence::Player::open_with(Source::file("movie.mkv"), config)?;
```

Rust 1.95 or newer is required (oxideav-prores needs it). On Windows, rav1d's assembly is built with the NASM
in `build-tools/` (wired up in `.cargo/config.toml`). On Linux, audio output needs the ALSA
development package (`libasound2-dev` / `alsa-lib-devel`).

## Checks

```console
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
cargo deny check            # licenses, advisories, sources (needs cargo-deny)
```

Dependencies must be under permissive licenses compatible with
MIT OR Apache-2.0; `deny.toml` lists what is allowed and the few scoped
exceptions.

### In a gpui application

```toml
[dependencies]
cadence-gpui = { path = "../cadence-engine/crates/cadence-gpui" }
```

```rust
let player = cadence_gpui::cadence::Player::open("movie.mp4")?;
let video = cx.new(|cx| cadence_gpui::VideoPlayer::new(player, cx));
// in render():
div().size_full().child(cadence_gpui::video_view(video.clone()).size_full())
```

gpui 0.2.2 does not build on Linux at the moment, so `cadence-gpui` is
empty there.

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
* MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
