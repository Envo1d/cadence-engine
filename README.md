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
| 4 | Pipeline, A/V sync, D3D11 renderer, player API, CLI player | planned |

Primary platform today is Windows; Linux and macOS follow.

## Workspace

```text
crates/
  engine-core       time bases, timestamps (no dependencies)
  engine-io         local seekable sources, binary read helpers
  engine-media      data model: streams, codec parameters, packets, tags
  engine-demux      WAV, MP4, Matroska/WebM demuxers
  engine-metadata   media inspection (probe_file)
  engine-audio      decoded audio frames (interleaved f32), channel mixing, resampling, lock-free ring
  engine-sync       audio master clock
  engine-video      decoded video frames, pixel formats
  engine-codec      decoder traits, backend registry, PCM/MP3/AAC backends, Annex B conversion
  platform-windows  Media Foundation H.264/HEVC decoding (D3D11/DXVA or software)
  audio-output      sound card output through cpal (WASAPI on Windows)
tools/
  cadence-probe     command-line media inspector
  cadence-decode    decodes a file and reports backends, frame counts and speed
  cadence-play      plays the audio of a file (test bed for output, resampling and clock)
docs/
  architecture.md
  design-decisions/ ADRs
  learn/            explanations of the media and Rust concepts used
tests/fixtures/     small FFmpeg-generated media files (see scripts/gen-fixtures.sh)
```

## Try it

```console
cargo run -p cadence-probe -- path/to/video.mkv
cargo run -p cadence-probe -- --scan --packets 20 path/to/video.mp4
cargo run -p cadence-decode -- path/to/video.mp4          # prefer hardware
cargo run -p cadence-decode -- --sw --wav out.wav song.mkv
cargo run -p cadence-play -- --list-devices
cargo run -p cadence-play -- --start 30 --volume 0.5 song.mp3
```

Rust 1.87 or newer is required. On Linux, audio output needs the ALSA
development package (`libasound2-dev` / `alsa-lib-devel`).

## Checks

```console
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
```
