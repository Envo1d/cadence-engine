#!/usr/bin/env bash
# Regenerates the small media fixtures in tests/fixtures/ with FFmpeg.
# The fixtures are committed (all together under 200 KiB), so running
# the tests does not require FFmpeg. Re-run only to change or add fixtures,
# then update the expectations in crates/engine-demux/tests/fixtures.rs.
set -euo pipefail
cd "$(dirname "$0")/../tests/fixtures"
FF="ffmpeg -hide_banner -loglevel error -y -fflags +bitexact"
SRC_V="testsrc2=size=64x48:rate=25:duration=1"
SRC_A="sine=frequency=440:sample_rate=44100:duration=1"

# 1 s stereo 16-bit PCM WAV with a title tag.
$FF -f lavfi -i "sine=frequency=440:sample_rate=8000:duration=1" -ac 2 -c:a pcm_s16le \
    -metadata title="Fixture Tone" sine-8k-s16.wav
# MP3 audio in an MP4-family container is uncommon; keep MP3 in MKV instead.
# H.264 (with B-frames) + AAC-LC in MP4.
$FF -f lavfi -i "$SRC_V" -f lavfi -i "$SRC_A" -c:v libx264 -preset ultrafast -bf 2 -g 10 \
    -pix_fmt yuv420p -c:a aac -b:a 64k -shortest -metadata title="Fixture MP4" \
    -movflags +faststart h264-aac.mp4
# HEVC + MP3 in Matroska.
$FF -f lavfi -i "$SRC_V" -f lavfi -i "$SRC_A" -c:v libx265 -preset ultrafast \
    -x265-params log-level=error:keyint=10 -pix_fmt yuv420p -c:a libmp3lame -b:a 64k \
    -shortest -metadata title="Fixture MKV" hevc-mp3.mkv
# H.264 + AAC in Matroska written to a pipe, as a live recorder would: the
# Segment has an unknown size and there are no Cues, so seeking must scan.
$FF -f lavfi -i "$SRC_V" -f lavfi -i "$SRC_A" -c:v libx264 -preset ultrafast -g 10 \
    -pix_fmt yuv420p -c:a aac -b:a 64k -shortest -f matroska pipe:1 > h264-aac-live.mkv
# VP9 + Opus in WebM (stereo 48 kHz).
$FF -f lavfi -i "$SRC_V" -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" \
    -c:v libvpx-vp9 -g 10 -b:v 100k -pix_fmt yuv420p -c:a libopus -b:a 48k -ac 2 -shortest \
    vp9-opus.webm
# VP8 + Vorbis in WebM (stereo 44.1 kHz).
$FF -f lavfi -i "$SRC_V" -f lavfi -i "$SRC_A" -c:v libvpx -g 10 -b:v 100k -pix_fmt yuv420p \
    -c:a libvorbis -q:a 0 -ac 2 -shortest vp8-vorbis.webm
# AV1 + FLAC in Matroska (stereo 44.1 kHz).
$FF -f lavfi -i "$SRC_V" -f lavfi -i "$SRC_A" -c:v libsvtav1 -svtav1-params log-level=0 -g 10 \
    -pix_fmt yuv420p -c:a flac -ac 2 -shortest av1-flac.mkv
# AV1 in MP4, video only (also the "file without audio" case).
$FF -f lavfi -i "$SRC_V" -c:v libsvtav1 -svtav1-params log-level=0 -g 10 -pix_fmt yuv420p av1.mp4
ls -l
