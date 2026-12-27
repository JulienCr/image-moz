#!/usr/bin/env bash
# Regenerates the media fixtures with ffmpeg (needs libx264, libx265, libsvtav1, libvpx-vp9, libopus,
# libmp3lame, libvorbis and prores_ks). Every video is 160x90, about 1 s: left half red, right half
# blue, a green band across the top 16 lines. The audio is a 440 Hz tone for 0.5 s, then silence.
set -euo pipefail
cd "$(dirname "$0")"
run() { ffmpeg -hide_banner -loglevel error -y "$@"; }

V='color=c=red:s=80x90:r=30:d=1[l];color=c=blue:s=80x90:r=30:d=1[r];[l][r]hstack=inputs=2,drawbox=x=0:y=0:w=160:h=16:color=green:t=fill,format=yuv420p[v]'
A="sine=frequency=440:sample_rate=8000:duration=1,volume=enable='gte(t,0.5)':volume=0"
both=(-filter_complex "$V" -f lavfi -i "$A" -map '[v]' -map 0:a -shortest)

run "${both[@]}" -c:v libx264 -preset veryslow -crf 28 -c:a aac -b:a 24k -ac 1 h264_aac.mp4
run "${both[@]}" -c:v libx264 -preset veryslow -crf 28 -c:a aac -b:a 24k -ac 1 h264_aac.mkv
run "${both[@]}" -c:v libx265 -preset slow -crf 28 -x265-params log-level=error -tag:v hvc1 -c:a aac -b:a 24k -ac 1 h265_aac.mov
run "${both[@]}" -c:v libsvtav1 -crf 40 -preset 8 -c:a libopus -b:a 16k -ac 1 av1_opus.webm
run "${both[@]}" -c:v libvpx-vp9 -crf 38 -b:v 0 -c:a libopus -b:a 16k -ac 1 vp9_opus.webm

# Rotation metadata only: stored 160x90, displayed 90x160 with red on top, blue below.
run -display_rotation -90 -i h264_aac.mp4 -c copy rot90.mp4

# Red for the first half second, then blue; video only, a keyframe every 15 frames.
run -f lavfi -i "color=c=red:s=160x90:r=30:d=0.5" -f lavfi -i "color=c=blue:s=160x90:r=30:d=0.5" \
    -filter_complex "[0][1]concat=n=2:v=1:a=0,format=yuv420p[v]" -map '[v]' \
    -c:v libx264 -preset veryslow -crf 28 -g 15 -bf 0 steps.mp4

# A codec Media Foundation does not decode.
run -f lavfi -i "color=c=red:s=160x90:r=30:d=0.2,format=yuv422p10le" -c:v prores_ks -profile:v 2 -frames:v 6 prores.mov

run -f lavfi -i "$A" -c:a pcm_s16le tone.wav
run -f lavfi -i "$A" -c:a libmp3lame -b:a 24k tone.mp3
run -f lavfi -i "$A" -c:a libvorbis -q:a 0 tone.ogg
run -i tone.wav -c:a libopus -b:a 16k audio_only.mkv
# A video container without any picture, in a container macOS reads.
run -f lavfi -i "$A" -c:a aac -b:a 24k sound_only.mp4
