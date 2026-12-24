# cadence-engine

A native, modular multimedia engine for **local media files**, written in Rust.

cadence-engine owns the parts that make a media engine an engine: container
demuxing, the decoder abstraction and backend registry, the playback
pipeline, A/V synchronisation, resource management and hardware-acceleration
integration. Codec bitstream decoding is delegated to proven Rust crates and
operating-system APIs rather than re-implemented.

Network streaming (HTTP, HLS, DASH, RTSP, ...) is explicitly out of scope.

## Status

**Platform: Windows only for now** (Windows 10/11, x86-64). Video decoding
and rendering use Media Foundation and Direct3D 11; there are no Linux or
macOS backends yet, and nothing outside Windows is built or tested.

What works today:

| Area | State |
|---|---|
| Containers | WAV (also RF64/BW64), MP4/MOV (also fragmented), Matroska/WebM, Ogg, FLAC, raw MP3/MP2, ADTS AAC |
| Video | H.264, HEVC (incl. Main10), VP9, AV1 through Media Foundation with D3D11 hardware decoding; software AV1 (rav1d), VP9 (vp9-mt), VP8, ProRes 422/4444; automatic fallback to the next decoder mid-stream |
| Audio | PCM, MP3, AAC, Vorbis, FLAC, Opus; resampling, channel mixing, WASAPI output through cpal; several audio tracks: listed with language/title/codec/channels, chosen by language at open, switched during playback (`A` in the example players) |
| Playback | play/pause, frame-accurate seek, A/V sync on the audio clock, speed 0.25x–4x with pitch kept (WSOLA), FrameReady waker for on-demand redraw |
| Picture | 10/12-bit and 4:2:2/4:4:4 formats, 4K, rotation from container metadata, colour metadata, HDR10 tone mapping to SDR |
| Stereo and VR | side-by-side and top-bottom 3D shown as one flat picture; VR180/VR360 (equirectangular, fisheye) through a camera with look-around and zoom; the mode is chosen by the app, not detected |
| Subtitles | SRT, ASS/SSA, WebVTT, mov_text from MKV/MP4 and sidecar files (UTF-8, UTF-16 or a detected legacy code page such as CP1251); track switching; adjustable delay; drawing in `cadence-gpui` with an app-set style (font, size, colours, outline, shadow, background box, margins) or by the app itself |
| Metadata | tags and cover art (FLAC, Ogg, MP3 ID3v2, MP4, Matroska attachments) |
| Integration | `cadence` facade, `cadence-gpui` element, command-line tools |

Known gaps: H.264 High 10 / 4:2:2 is reported as unsupported, there is no
HDR display output (HDR is tone-mapped to SDR), PGS/VobSub bitmap subtitles
are skipped, and ProRes alpha is dropped.
## Workspace

```text
crates/
  engine-core       time bases, timestamps, playback speed, display rotation (no dependencies)
  engine-io         local seekable sources, cancellable reads, binary read helpers
  engine-media      data model: streams, codec parameters, packets, tags and cover art
  engine-demux      WAV/RF64, MP4/MOV (also fragmented), Matroska/WebM, Ogg, FLAC, raw MP3/MP2 and ADTS AAC demuxers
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
  cadence-gpui      gpui integration: VideoPlayer entity and video_view element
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

Dropping a player never waits for the disk, even one that stopped answering
in the middle of a read. Opening does, unless `PlayerConfig::io_timeout` is
set; it then fails with `PlayerError::TimedOut`, and a read that takes longer
during playback ends it with `PlayerEvent::ReadTimedOut`. On a UI thread load
subtitle files with `player.load_subtitle_file(path)`, which does not block.

Local data that is not a file of its own (in memory, inside an archive) plays
through your own `cadence::MediaSource`:

```rust
let bytes: std::sync::Arc<[u8]> = load()?;
let source = Source::custom(move || Ok(Box::new(std::io::Cursor::new(bytes.clone()))));
```

The file's metadata, including cover art, is available as `player.tags()`
(`tags.cover()` gives the encoded image bytes and MIME type).

Rust 1.95 or newer is required (oxideav-prores needs it). rav1d's assembly
is built with the NASM in `build-tools/` (wired up in `.cargo/config.toml`).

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
gpui = "0.3"            # the same 0.3 line as cadence-gpui
gpui_platform = "0.3"   # gpui_platform::application() starts the app
```

```rust
let player = cadence_gpui::cadence::Player::open("movie.mp4")?;
let video = cx.new(|cx| cadence_gpui::VideoPlayer::new(player, cx));
// in render():
div().size_full().child(cadence_gpui::video_view(video.clone()).size_full())
```

Audio tracks: `video.read(cx).audio_tracks()` lists them (`AudioTrack::label()`
gives `"eng · English Stereo · AAC 2ch"`), `audio_track()` is the one
playing, and `video.update(cx, |v, cx| v.select_audio_track(id, cx))`
switches at the current position, keeping play or pause.
`VideoPlayerEvent::AudioTrackChanged(id)` follows. To prefer a language at
open, set `PlayerConfig::audio_language` (e.g. `Some("rus".into())`) and
open with `Player::open_with`.

Side-by-side (SBS) and VR videos: `set_view_mode` shows them as an ordinary
flat video.

```rust
use cadence_gpui::cadence::{Projection, StereoLayout, ViewMode};
// VR180, side by side. For a 3D film: Projection::Flat with
// StereoLayout::HalfSideBySide (or SideBySide for a double-width file).
let vr180 = ViewMode::new(Projection::HalfEquirectangular, StereoLayout::SideBySide);
video.update(cx, |v, cx| v.set_view_mode(vr180, cx));
// From your mouse handlers:
video.update(cx, |v, cx| v.drag_camera(event.position - last_position, cx));
video.update(cx, |v, cx| v.zoom_camera(0.95, cx));
```

In the example player `V` steps through the modes, `E` switches the eye,
dragging looks around, the wheel zooms and `R` resets the camera.

Closing: dropping the entity takes milliseconds, also with a disk that does
not answer. To keep even that off the UI thread, take the player out and drop
it elsewhere:

```rust
if let Some(player) = video.update(cx, |v, _| v.take_player()) {
    cx.background_executor().spawn(async move { drop(player) }).detach();
}
```


## FFmpeg

H.264 and HEVC are decoded in software by FFmpeg's libavcodec when the
user has FFmpeg's shared libraries installed (`ffmpeg` feature, on by
default; see ADR 0026). FFmpeg is not shipped and not needed to run:
the libraries are loaded when the first video opens, and without them,
or with a different major version than the build expects, the platform's
decoders are used. `cadence::ffmpeg::load` reports what was found;
`cadence::ffmpeg::load_from` takes a folder chosen by the application.

Building with the feature needs FFmpeg's headers and import libraries
(`FFMPEG_DIR` pointing at a "shared" build with `include/` and `lib/`)
and libclang (`LIBCLANG_PATH`) for bindgen; `default-features = false`
builds without FFmpeg. The engine's own licence is unaffected: no FFmpeg
code is part of it or distributed with it.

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
