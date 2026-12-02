#!/usr/bin/env bash
# Run in a disposable Hyprland session with Open IPMsg and the Omarchy tray running.
# Usage: tests/omarchy-tray.sh APP_PID. Click × then the tray icon when prompted.
# CI: TRAY_CLICK names a virtual-pointer helper taking x y output_width output_height;
# pass tray icon x/y as the second/third arguments (one output at scale 1).
set -euo pipefail
pid=${1:?provide the test app PID}
[[ "$pid" =~ ^[0-9]+$ ]]
window() {
    hyprctl -j clients | jq -ce --argjson pid "$pid" \
      '.[] | select(.pid == $pid and .class == "io.github.open-ipmsg.app" and .mapped)'
}
gone() { ! window >/dev/null; }
wait_for() {
    for ((i=0;i<150;i++)); do kill -0 "$pid" && "$@" && return 0; sleep .1; done
    return 1
}
geom=$(window)
if [[ -n ${TRAY_CLICK:-} ]]; then
    : "${2:?provide tray icon x}" "${3:?provide tray icon y}"
    read -r width height < <(hyprctl -j monitors | jq -er 'select(length == 1 and .[0].scale == 1) | .[0] | [.width,.height] | @tsv')
fi
for n in 1 2; do
    echo "[$n/2] Click × on the main window."
    if [[ -n ${TRAY_CLICK:-} ]]; then
        "$TRAY_CLICK" "$(jq '.at[0]+.size[0]-22' <<<"$geom")" "$(jq '.at[1]+17' <<<"$geom")" "$width" "$height"
    fi
    wait_for gone || { echo 'FAIL: × did not hide the window' >&2; exit 1; }
    echo "Single left-click the Omarchy tray icon."
    if [[ -n ${TRAY_CLICK:-} ]]; then "$TRAY_CLICK" "$2" "$3" "$width" "$height"; fi
    wait_for window >/dev/null || { echo 'FAIL: the original process did not remap a window' >&2; exit 1; }
    geom=$(window)
    echo "PASS: Omarchy single click $n"
done
