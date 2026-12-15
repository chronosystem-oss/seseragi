#!/bin/sh
#
# seseragi
# make-fixtures.sh
#
# Created by Kimiharu Miyakoshi on 2026/12/03.
# Copyright © 2003-2026 Chronosystem Co., Ltd.
# SPDX-License-Identifier: MIT OR Apache-2.0
#

# Generates the small synthetic test videos in tests/fixtures.
# ffmpeg is only a development tool here; seseragi itself never calls it.
set -eu
export SVT_LOG=1
out="${1:-$(dirname "$0")/../tests/fixtures}"
mkdir -p "$out"
cd "$out"

ff() { ffmpeg -hide_banner -loglevel error -y "$@"; }
src() { echo "testsrc2=size=$1:rate=30:duration=$2"; }

h264() { # name size seconds gop [extra...]
  name=$1 size=$2 secs=$3 gop=$4; shift 4
  ff -f lavfi -i "$(src "$size" "$secs")" "$@" -c:v libx264 -preset veryfast -profile:v high \
    -crf 34 -g "$gop" -keyint_min "$gop" -sc_threshold 0 -pix_fmt yuv420p -movflags +faststart "$name"
}

# Aligned set: same GOP (1 s), scene-cut detection off, B-frames on (exercises ctts and edit lists).
h264 aligned-360-h264.mp4 640x360 8 30
h264 aligned-180-h264.mp4 320x180 8 30
ff -f lavfi -i "$(src 320x180 8)" -c:v libsvtav1 -preset 10 -crf 50 -g 30 -svtav1-params scd=0 \
  -pix_fmt yuv420p -movflags +faststart aligned-180-av1.mp4
ff -f lavfi -i "$(src 320x180 8)" -c:v libx265 -tag:v hvc1 -preset veryfast -crf 34 \
  -x265-params keyint=30:min-keyint=30:scenecut=0:log-level=error -pix_fmt yuv420p -movflags +faststart \
  aligned-180-hevc.mp4

# With one AAC audio track.
for size in 320x180 160x90; do
  h=${size#*x}
  ff -f lavfi -i "$(src "$size" 8)" -f lavfi -i "sine=frequency=440:duration=8" \
    -c:v libx264 -preset veryfast -profile:v high -crf 34 -g 30 -keyint_min 30 -sc_threshold 0 \
    -pix_fmt yuv420p -c:a aac -b:a 48k -movflags +faststart "audio-$h-h264.mp4"
done

# Misaligned: GOP 37 frames against GOP 30.
h264 misaligned-90-h264.mp4 160x90 8 37

# Different length: 6 s against 8 s.
h264 short-90-h264.mp4 160x90 6 30

# Audio that starts 0.5 s after the video: the audio edit list begins with an empty edit.
# (Every AAC fixture also has the 1024-sample priming edit.)
ff -f lavfi -i "$(src 160x90 8)" -itsoffset 0.5 -f lavfi -i "sine=frequency=440:duration=7.5" \
  -c:v libx264 -preset veryfast -profile:v high -crf 34 -g 30 -keyint_min 30 -sc_threshold 0 \
  -pix_fmt yuv420p -c:a aac -b:a 48k -movflags +faststart edit-90-h264.mp4
