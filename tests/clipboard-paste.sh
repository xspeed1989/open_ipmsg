#!/usr/bin/env bash
# Verify that Ctrl+V stages the clipboard image in a direct chat, not as text.
set -euo pipefail
bin=$(realpath "${1:-target/debug/open-ipmsg}")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
export HOME=$work XDG_DATA_HOME=$work/data XDG_CONFIG_HOME=$work/config XDG_RUNTIME_DIR=$work/runtime
export XDG_SESSION_TYPE=x11 GPUI_X11_SCALE_FACTOR=1
unset WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS
root=$XDG_DATA_HOME/io.github.open-ipmsg.app
mkdir -pm700 "$XDG_RUNTIME_DIR" "$root/logs"
printf '%s\n' '{"nickname":"Paste test","lang":"en"}' >"$root/config.json"
printf '%s\n' '{"dir":"out","kind":"text","ts":1,"peer":{"key":"192.0.2.12","ip":"192.0.2.12","nickname":"Test","host":"test","group":"Test"},"pkt":1,"text":"test"}' >"$root/logs/192.0.2.12.jsonl"
magick -size 16x16 xc:red "$work/clipboard.png"
unshare -Urn sh -ec 'ip link set lo up; exec xvfb-run -a -s "-screen 0 1200x800x24 -dpi 96" dbus-run-session -- bash -se -- "$@"' _ "$bin" "$root" <<'X11'
"$1" >"$HOME/app.log" 2>&1 & app=$!
trap 'kill "$app" 2>/dev/null || :' EXIT
w=$(timeout 10 xdotool search --sync --onlyvisible --name '^Open IPMsg$')
xdotool windowmove "$w" 60 40 windowsize "$w" 980 660 windowfocus "$w"
sleep .5
xdotool mousemove --window "$w" 126 125 click 1
sleep .4
xdotool mousemove --window "$w" 500 540 click 1
xclip -selection clipboard -t image/png -i "$HOME/clipboard.png"
xdotool key ctrl+v
for _ in {1..20}; do
    for staged in "$2/剪贴板图片"/ipmsgclip*.png; do
        if [[ -f $staged ]]; then
            cmp "$HOME/clipboard.png" "$staged"
            echo 'PASS: Ctrl+V staged the PNG in the direct chat'
            exit 0
        fi
    done
    sleep .1
done
echo 'FAIL: Ctrl+V did not stage the PNG' >&2
exit 1
X11
