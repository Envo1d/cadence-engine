#!/usr/bin/env bash
# Regenerates the small media fixtures in tests/fixtures/ with FFmpeg.
# The fixtures are committed (all together under 512 KiB), so running
# the tests does not require FFmpeg. Re-run only to change or add fixtures,
# then update the expectations in crates/cadence/tests/matrix.rs (every
# fixture needs a row there) and crates/engine-demux/tests/fixtures.rs.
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
# H.264 + 16-bit stereo PCM in MP4: FFmpeg writes ISO/IEC 23003-5 `ipcm`
# with a `pcmC` box and one container sample per audio frame.
$FF -f lavfi -i "testsrc2=size=64x48:rate=25:duration=0.4" \
    -f lavfi -i "sine=frequency=440:sample_rate=8000:duration=0.4" -c:v libx264 -preset ultrafast \
    -g 10 -pix_fmt yuv420p -c:a pcm_s16le -ac 2 -shortest h264-ipcm.mp4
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
# ProRes 422 HQ (10-bit) in MOV and Matroska, and 4444 with alpha, 48x32, 5 frames.
SRC_P="testsrc2=size=48x32:rate=25:duration=0.2"
$FF -f lavfi -i "$SRC_P" -c:v prores_ks -profile:v hq -pix_fmt yuv422p10le -vendor apl0 prores-hq.mov
$FF -f lavfi -i "$SRC_P" -c:v prores_ks -profile:v hq -pix_fmt yuv422p10le -vendor apl0 prores-hq.mkv
$FF -f lavfi -i "$SRC_P,format=yuva444p10le" -c:v prores_ks -profile:v 4444 -pix_fmt yuva444p10le \
    -alpha_bits 16 -vendor apl0 prores-4444.mov
# ProRes is not bit-exact across decoders: keep FFmpeg's first frame for a
# tolerance comparison (crates/codec-prores/tests/decode.rs).
ffmpeg -v error -y -i prores-hq.mov -frames:v 1 -f rawvideo -pix_fmt yuv422p10le prores-hq.frame0.yuv
ffmpeg -v error -y -i prores-4444.mov -frames:v 1 -f rawvideo -pix_fmt yuv444p12le prores-4444.frame0.yuv
# Audio-only Ogg (Vorbis, Opus, FLAC) and native FLAC. Ogg pages are cut every
# 100 ms (FFmpeg defaults to 1 s) so seeking has pages to choose from.
$FF -f lavfi -i "$SRC_A" -ac 1 -c:a flac -metadata title="Fixture FLAC" -metadata artist="Cadence" sine.flac
$FF -f lavfi -i "$SRC_A" -c:a libvorbis -q:a 0 -ac 2 -metadata title="Fixture Vorbis" \
    -page_duration 100000 vorbis.ogg
$FF -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" -c:a libopus -b:a 32k -ac 2 \
    -metadata title="Fixture Opus" -page_duration 100000 opus.opus
$FF -f lavfi -i "$SRC_A" -ac 1 -c:a flac -page_duration 100000 -f ogg flac.oga
# The test matrix (crates/cadence/tests/matrix.rs): multichannel audio in
# every lossy codec and PCM layout, 10-bit video, odd sizes, anamorphic
# pixels, delayed audio, several audio tracks, odd and variable frame rates.
SIX="pan=5.1|FL=c0|FR=0.8*c0|FC=0.6*c0|LFE=0.4*c0|BL=0.3*c0|BR=0.2*c0"
A48="sine=frequency=440:sample_rate=48000"
$FF -f lavfi -i "$A48:duration=0.5" -af "$SIX" -c:a aac -b:a 192k aac-5.1.m4a
$FF -f lavfi -i "$A48:duration=0.5" -af "$SIX" -c:a libopus -b:a 96k opus-5.1.opus
$FF -f lavfi -i "$A48:duration=0.5" -af "$SIX" -c:a libvorbis -q:a 0 vorbis-5.1.ogg
$FF -f lavfi -i "sine=frequency=440:sample_rate=8000:duration=0.1" -af "$SIX" -c:a pcm_s24le pcm-s24-5.1.wav
$FF -f lavfi -i "sine=frequency=440:sample_rate=22050:duration=0.1" -c:a pcm_f32le pcm-f32.wav
$FF -f lavfi -i "sine=frequency=440:sample_rate=11025:duration=0.25" -c:a pcm_u8 pcm-u8.wav
$FF -f lavfi -i "testsrc2=size=66x38:rate=25:duration=0.4" -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=0.4" \
    -c:v libx264 -preset ultrafast -pix_fmt yuv420p -vf setsar=2/1 -c:a aac -b:a 48k -shortest h264-odd-anamorphic.mp4
$FF -f lavfi -i "$SRC_V" -itsoffset 0.3 -f lavfi -i "$A48:duration=0.7" -c:v libx264 -preset ultrafast -g 10 \
    -pix_fmt yuv420p -c:a aac -b:a 48k h264-aac-delay.mp4
$FF -f lavfi -i "$SRC_V" -f lavfi -i "$A48:duration=1" -f lavfi -i "sine=frequency=880:sample_rate=48000:duration=1" \
    -map 0 -map 1 -map 2 -c:v libx264 -preset ultrafast -g 10 -pix_fmt yuv420p -c:a libopus -b:a 32k \
    -disposition:a:0 0 -disposition:a:1 default -metadata:s:a:0 language=eng -metadata:s:a:1 language=jpn \
    -shortest two-audio.mkv
$FF -f lavfi -i "$SRC_V" -c:v libx265 -preset ultrafast -x265-params log-level=error:keyint=10 \
    -pix_fmt yuv420p10le hevc-main10.mkv
# HDR10 (BT.2020, PQ) with mastering display and content light level. The
# metadata reaches the container through frame side data, so the stream
# is encoded twice: once with the SEI, then from its decoded frames.
HDR="log-level=error:keyint=10:hdr10=1:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400"
$FF -f lavfi -i "testsrc2=size=64x48:rate=25:duration=0.4" \
    -vf setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv \
    -c:v libx265 -preset ultrafast -x265-params "$HDR" -pix_fmt yuv420p10le -f hevc hdr10.tmp
for ext in mp4 mkv; do
    $FF -f hevc -i hdr10.tmp -c:v libx265 -preset ultrafast -x265-params "$HDR" -pix_fmt yuv420p10le hevc-hdr10.$ext
done
rm hdr10.tmp
$FF -f lavfi -i "$SRC_V" -c:v libvpx-vp9 -profile:v 2 -g 10 -b:v 100k -pix_fmt yuv420p10le vp9-10bit.webm
$FF -f lavfi -i "$SRC_V" -c:v libsvtav1 -svtav1-params log-level=0 -g 10 -pix_fmt yuv420p10le av1-10bit.mkv
# No decoder handles H.264 High 10 (Media Foundation refuses it): the
# matrix checks that the stream is skipped with a reason.
$FF -f lavfi -i "testsrc2=size=64x48:rate=25:duration=0.4" -c:v libx264 -preset ultrafast -pix_fmt yuv420p10le h264-high10.mp4
$FF -f lavfi -i "testsrc2=size=64x48:rate=24000/1001:duration=1" -c:v libx264 -preset ultrafast -g 12 \
    -pix_fmt yuv420p h264-23976.mp4
# Variable frame rate: 10 frames at 25 fps, then 15 at 12.5 fps.
$FF -f lavfi -i "$SRC_V" -vf "setpts='if(lt(N,10),N*0.04,0.4+(N-10)*0.08)/TB'" -c:v libx264 -preset ultrafast \
    -g 10 -pix_fmt yuv420p -fps_mode vfr vfr.mkv

# Subtitles (step 15). subs.srt, subs.ass and subs.vtt are written by hand
# (they are also the sidecar-file fixtures) and muxed into containers.
$FF -f lavfi -i "$SRC_V" -i subs.srt -i subs.ass -map 0 -map 1 -map 2 -c:v libx264 -preset ultrafast \
    -g 10 -pix_fmt yuv420p -c:s:0 srt -c:s:1 ass -metadata:s:s:0 language=eng -metadata:s:s:1 language=rus \
    -metadata:s:s:1 title=Signs -disposition:s:0 default -disposition:s:1 forced h264-subs.mkv
$FF -f lavfi -i "$SRC_V" -i subs.srt -map 0 -map 1 -c:v libx264 -preset ultrafast -g 10 -pix_fmt yuv420p \
    -c:s mov_text -metadata:s:s:0 language=eng h264-movtext.mp4
$FF -f lavfi -i "$SRC_V" -i subs.vtt -map 0 -map 1 -c:v libvpx-vp9 -g 10 -b:v 50k -c:s webvtt vp9-webvtt.webm

# A minute of video with two subtitle streams, much longer than the packet
# queues: for subtitle delays (ADR 0029). Cues last 1 s, every 5 s: "one N"
# from 5N, "two N" from 5N + 2.
for s in "one 0" "two 2"; do
    set -- $s
    for n in 0 1 2 3 4 5 6 7 8 9 10 11; do
        printf '%d\n00:00:%02d,000 --> 00:00:%02d,000\n%s %d\n\n' \
            $((n + 1)) $((n * 5 + $2)) $((n * 5 + $2 + 1)) "$1" "$n"
    done > "long-$1.srt.tmp"
done
for ext in mkv mp4; do
    [ $ext = mkv ] && codec=srt || codec=mov_text
    $FF -f lavfi -i "testsrc2=size=64x48:rate=10:duration=60" -f srt -i long-one.srt.tmp -f srt -i long-two.srt.tmp \
        -map 0 -map 1 -map 2 -c:v libx264 -preset veryslow -crf 45 -g 20 -pix_fmt yuv420p -c:s $codec \
        -metadata:s:s:0 language=eng -metadata:s:s:1 language=deu -disposition:s:0 default h264-long-subs.$ext
done
rm long-one.srt.tmp long-two.srt.tmp

# Raw elementary streams (step 13b).
# VBR MP3 from LAME: a Xing header with the frame count, TOC and the LAME
# tag (encoder delay and padding) for gapless playback; an ID3v2 tag first.
$FF -f lavfi -i "$SRC_A" -ac 2 -c:a libmp3lame -q:a 6 -metadata title="Fixture MP3" mp3-vbr.mp3
# CBR MPEG-2 Layer III (576 samples per frame) without a Xing header.
$FF -f lavfi -i "sine=frequency=440:sample_rate=22050:duration=1" -c:a libmp3lame -b:a 32k \
    -write_xing 0 -id3v2_version 0 mp3-cbr-22k.mp3
# MPEG-1 Layer II.
$FF -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" -c:a mp2 -b:a 64k mp2.mp2
# AAC-LC in ADTS frames.
$FF -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=1" -ac 2 -c:a aac -b:a 64k aac-adts.aac

# Fragmented MP4 (step 13b), as FFmpeg writes it: no edit list. All samples
# in `moof` boxes with offsets relative to each `moof` (CMAF style), and the
# first fragment in `moov` with explicit base offsets.
FRAG_IN=(-f lavfi -i "$SRC_V" -f lavfi -i "$A48:duration=1" -c:v libx264 -preset ultrafast -bf 2 -g 10
    -pix_fmt yuv420p -c:a aac -b:a 48k -shortest)
$FF "${FRAG_IN[@]}" -movflags frag_keyframe+empty_moov+default_base_moof h264-aac-frag.mp4
$FF "${FRAG_IN[@]}" -movflags frag_keyframe h264-aac-frag-moov.mp4
# Display rotation (step 13b): the frames stay landscape, the container
# says how to turn them. FFmpeg's -display_rotation is counter-clockwise and
# must be set on a stream copy (when encoding, FFmpeg turns the pixels
# instead). MP4 stores a track matrix, Matroska a projection roll.
$FF -f lavfi -i "testsrc2=size=64x48:rate=25:duration=0.2" -c:v libx264 -preset ultrafast \
    -pix_fmt yuv420p rot-src.mp4
$FF -display_rotation:v -90 -i rot-src.mp4 -c copy h264-rot90.mp4
$FF -display_rotation:v 90 -i rot-src.mp4 -c copy h264-rot270.mkv
rm rot-src.mp4
# Two AAC audio tracks to switch between: English stereo 44.1 kHz (default)
# and Russian mono 48 kHz, different rates on purpose. MKV names them with
# Name, MP4 with the hdlr name; MP4 marks the default with tkhd "enabled".
# 64x48: the hardware H.264 decoder here returns no frames for 32x32.
MULTI=(-f lavfi -i "$SRC_V"
    -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=1"
    -f lavfi -i "sine=frequency=880:sample_rate=48000:duration=1"
    -map 0:v -map 1:a -map 2:a -c:v libx264 -preset ultrafast -g 10 -pix_fmt yuv420p
    -c:a aac -b:a 16k -ac:a:0 2 -ac:a:1 1
    -metadata:s:a:0 language=eng -metadata:s:a:1 language=rus
    -disposition:a:0 default -disposition:a:1 0 -shortest)
$FF "${MULTI[@]}" -metadata:s:a:0 title="English Stereo" \
    -metadata:s:a:1 title="Russian Mono" multi-audio.mkv
$FF "${MULTI[@]}" -metadata:s:a:0 handler_name="English Stereo" \
    -metadata:s:a:1 handler_name="Russian Mono" -movflags +faststart multi-audio.mp4
ls -l
