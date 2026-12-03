#!/usr/bin/env bash
# Run in a disposable Hyprland session with a screenshot portal and tiled clients.
# Start Open IPMsg with WAYLAND_DEBUG=1 and redirect stderr to TRACE.
# Usage: tests/omarchy-screenshot.sh APP_PID TRACE [BIN].
# SHOT_DRAG enables a pixel check on two equal, side-by-side outputs at 125%.
# The test portal must return red on the left and blue on the right;
# SHOT_DRAG takes x1 y1 desktop_width desktop_height x2 y2 (logical pixels).
set -euo pipefail
pid=${1:?provide test app PID}
trace=${2:?provide Wayland trace path}
bin=${3:-/proc/$pid/exe}
clients(){ hyprctl -j clients; }
overlays(){ clients | jq -c --argjson pid "$pid" '[.[] | select(.mapped and .pid == $pid and .fullscreen == 2)]'; }
geometry(){ clients | jq -c '[.[] | select(.mapped and (.floating | not) and .fullscreen == 0) | {address,at,size}] | sort_by(.address)'; }
wait_for(){ for _ in {1..100}; do "$@" && return; sleep .1; done; return 1; }
geometry_before=$(geometry)
[[ $(jq length <<<"$geometry_before") -ge 1 ]]
[[ $(overlays | jq length) == 0 ]]
outputs=$(hyprctl -j monitors | jq length)
mark=$(wc -l <"$trace")
toplevel=$(grep -m1 -oE 'new id xdg_toplevel#[0-9]+' "$trace" | awk '{print $3}')
"$bin" --screenshot
fullscreen(){ overlays | jq -e --argjson n "$outputs" 'length == $n and (map(.monitor) | unique | length) == $n' >/dev/null; }
wait_for fullscreen
[[ $(geometry) == "$geometry_before" ]] || { echo 'FAIL: screenshot resized a tiled client'; exit 1; }
if [[ -n ${SHOT_DRAG:-} ]]; then
    read -r x width height < <(hyprctl -j monitors | jq -er '
        sort_by(.x) | select(length == 2 and all(.[]; .scale == 1.25 and .y == 0))
        | .[1] as $r | [$r.x, ($r.x + $r.width / $r.scale), ($r.height / $r.scale)] | @tsv')
    sleep .8 # Wait for both fullscreen surfaces to receive input after mapping.
    "$SHOT_DRAG" "$((x+16))" 200 "$width" "$height" "$((x+80))" 320
    wtype -s 200 -k Return
    wait_for bash -c 'wl-paste --list-types 2>/dev/null | grep -qx image/png'
    pixel=$(timeout 5 wl-paste --type image/png | magick png:- -format '%wx%h %[pixel:p{10,10}]' info:)
    [[ $pixel =~ ^80x150.*\(0,0,255[,\)] ]] || { echo "FAIL: wrong right-output crop: $pixel"; exit 1; }
else
    wtype -k Escape
fi
closed(){ [[ $(overlays | jq length) == 0 ]]; }
wait_for closed
[[ $(geometry) == "$geometry_before" ]]
# Focus changes can emit another configure, but its size must not change.
python3 - "$trace" "$mark" "$toplevel" <<'PY'
import re, sys
p, mark, toplevel = sys.argv[1:]
pattern = re.compile(re.escape(toplevel) + r'\.configure\((\d+), (\d+),')
with open(p) as f:
    before, after = [], []
    for i, line in enumerate(f):
        if m := pattern.search(line):
            if all(int(n) > 0 for n in m.groups()):
                (before if i < int(mark) else after).append(m.groups())
assert before and all(size == before[-1] for size in after), (before, after)
PY
echo 'PASS: fullscreen capture on each output without retiling; all overlays closed'
