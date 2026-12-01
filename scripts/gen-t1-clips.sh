#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Makes the synthetic T1 test clips (docs/m0.md section 8) from a 1080p
# video: camera pans over a still taken from it, 1920x1080 at 60 fps, two
# seconds each, lossless FFV1 in Matroska.
#
#   pan_hud.mkv   10 px/frame right and 2 down, under a static HUD (panels,
#                 text, a crosshair): overlays must stay put (FR-FI-05)
#   pan_fast.mkv  24 px/frame right and 6 down: search range
#
# Usage: scripts/gen-t1-clips.sh SOURCE OUTDIR [SECONDS]
# SECONDS picks the still (default 500). Feed a clip to t1bench with
#   ffmpeg -i OUTDIR/pan_hud.mkv -f yuv4mpegpipe -pix_fmt yuv420p - | t1bench eval -
set -euo pipefail

if [ $# -lt 2 ]; then
	sed -n '4,17p' "$0" | sed 's/^# \{0,1\}//'
	exit 2
fi
src=$1
out=$2
at=${3:-500}
mkdir -p "$out"

# 2.5x the picture, so that the window can travel 2880 px across it.
still="$out/still.png"
ffmpeg -v error -ss "$at" -i "$src" -frames:v 1 -vf scale=4800:2700:flags=lanczos -y "$still"

hud="drawbox=x=40:y=40:w=440:h=130:color=black@0.55:t=fill"
hud+=",drawtext=font=Sans:text='HP 87/100':x=64:y=56:fontsize=44:fontcolor=white"
hud+=",drawbox=x=64:y=124:w=300:h=22:color=red@0.9:t=fill"
hud+=",drawbox=x=1560:y=900:w=320:h=130:color=black@0.55:t=fill"
hud+=",drawtext=font=Sans:text='AMMO 24 | 120':x=1584:y=944:fontsize=40:fontcolor=white"
hud+=",drawbox=x=955:y=520:w=10:h=40:color=white@0.9:t=fill"
hud+=",drawbox=x=940:y=535:w=40:h=10:color=white@0.9:t=fill"

# pan NAME DX DY [FILTERS]: DX, DY in pixels per frame.
pan() {
	local vf="crop=1920:1080:x='n*$2':y='100+n*$3'"
	if [ -n "${4:-}" ]; then
		vf+=",$4"
	fi
	ffmpeg -v error -loop 1 -framerate 60 -i "$still" -frames:v 120 \
		-vf "$vf,format=yuv420p" -c:v ffv1 -y "$out/$1.mkv"
	echo "$out/$1.mkv"
}

pan pan_hud 10 2 "$hud"
pan pan_fast 24 6
rm -f "$still"
