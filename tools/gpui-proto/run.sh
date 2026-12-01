#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-only
# Runs gpui-proto fullscreen for 11 s and prints its per-phase report. On niri
# it also saves one screenshot per phase, but only while the prototype is the
# focused fullscreen window, so nothing else on screen is captured.
#
# Usage: tools/gpui-proto/run.sh OUT_DIR
# Environment is passed through (PROTO_VIDEO_ABOVE=1, PROTO_SECONDS, RUST_LOG).
set -u
here=$(cd "$(dirname "$0")" && pwd)
out=${1:?usage: run.sh OUT_DIR}
mkdir -p "$out"
(cd "$here" && cargo build --quiet --bins) || exit 1
bin=$here/../../target/debug
log=$out/run.log
RUST_LOG=${RUST_LOG:-gpui_wgpu=info,warn} "$bin/gpui-proto" >"$log" 2>&1 &
pid=$!

wait_for() {
    for _ in $(seq 1 400); do
        grep -q "PHASE $1" "$log" && return 0
        kill -0 $pid 2>/dev/null || return 1
        sleep 0.05
    done
    return 1
}

ours_fullscreen() {
    command -v niri >/dev/null || return 1
    python3 -I -c '
import json, subprocess, sys
pid = int(sys.argv[1])
windows = json.loads(subprocess.check_output(["niri", "msg", "-j", "windows"]))
outputs = json.loads(subprocess.check_output(["niri", "msg", "-j", "outputs"]))
sizes = [[o["logical"]["width"], o["logical"]["height"]] for o in outputs.values() if o.get("logical")]
ok = any(w["pid"] == pid and w["is_focused"] and w["layout"]["window_size"] in sizes for w in windows)
sys.exit(0 if ok else 1)' $pid
}

shot() {
    if ours_fullscreen; then
        "$bin/proto-shot" "$out/$1.png"
    else
        echo "no screenshot for $1: not the focused fullscreen window (or not niri)"
    fi
}

wait_for stream-static && sleep 2.5 && shot static
wait_for stream-animated && sleep 2.0 && shot animated
wait_for app-page && sleep 1.5 && shot page
for _ in $(seq 1 200); do kill -0 $pid 2>/dev/null || break; sleep 0.05; done
if kill -0 $pid 2>/dev/null; then echo "still running after the schedule, killing it"; kill $pid; fi
wait $pid
echo "exit $?"
grep -m1 "Selected GPU adapter" "$log"
grep -vE "^\[.*(INFO|DEBUG)" "$log"
