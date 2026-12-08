#!/usr/bin/env bash
# Run a prototype on a private Xvfb (no GPU: software rendering only) and
# save what it shows as a PNG.
#
#   tools/screenshot.sh OUT.png SECONDS [ENV=VALUE ...] -- COMMAND [ARGS...]
#
# Waits SECONDS after start, takes the screenshot, then stops the program.
# The program inherits the environment, so for wgpu or GL on a machine
# without a GPU, export a software driver first (lavapipe, llvmpipe).
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
out=$1 wait=$2; shift 2
envs=()
while [[ $# -gt 0 && $1 != -- ]]; do envs+=("$1"); shift; done
shift
work=$here/.work/xvfb-$$
mkdir -p "$work"
app=
# -displayfd: Xvfb picks a free display and writes its number when ready.
Xvfb -displayfd 3 -screen 0 1400x900x24 -fbdir "$work" -nolisten tcp 3>"$work/display" >/dev/null 2>&1 &
xvfb=$!
trap 'kill $app $xvfb 2>/dev/null || true; rm -rf "$work"' EXIT
for _ in $(seq 50); do [[ -s $work/display ]] && break; sleep 0.1; done
display=:$(cat "$work/display")
env -u WAYLAND_DISPLAY DISPLAY="$display" "${envs[@]}" "$@" >"$work/app.log" 2>&1 &
app=$!
sleep "$wait"
python3 "$here/tools/xwd2png.py" "$work/Xvfb_screen0" "$out"
echo "--- program output (last 20 lines):"
tail -20 "$work/app.log"
