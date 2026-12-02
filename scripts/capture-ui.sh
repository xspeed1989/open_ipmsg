#!/usr/bin/env bash
# Capture a fresh binary, not the user's desktop. Usage: capture-ui.sh BINARY NEW_OUTPUT_DIR
set -euo pipefail
[[ $# = 2 ]] || { echo "usage: $0 BINARY NEW_OUTPUT_DIR" >&2; exit 2; }
BIN=$(realpath "$1")
OUT=$(realpath -m "$2")
export BIN OUT
[[ -x $BIN ]] && mkdir -m 700 "$OUT" || exit 1
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME=$work XDG_DATA_HOME=$work/data XDG_CONFIG_HOME=$work/config XDG_CACHE_HOME=$work/cache XDG_RUNTIME_DIR=$work/run
export XDG_CURRENT_DESKTOP=X11 XDG_SESSION_TYPE=x11 GDK_BACKEND=x11 GDK_SCALE=1 GDK_DPI_SCALE=1 TZ=Asia/Shanghai
unset WAYLAND_DISPLAY WAYLAND_SOCKET HYPRLAND_INSTANCE_SIGNATURE DBUS_SESSION_BUS_ADDRESS
mkdir -m 700 "$XDG_RUNTIME_DIR"
python3 - <<'PY'
from pathlib import Path
import json, os
profile = Path(os.environ['XDG_DATA_HOME']) / 'io.github.open-ipmsg.app'
(profile / 'logs').mkdir(parents=True)
(profile / 'config.json').write_text(json.dumps(dict(nickname='林夏', group='设计组', theme='light', lang='zh-CN', download_dir='/home/demo/Downloads')))
for ip, host, name, group, messages in [
    ('192.0.2.12', 'studio-02', '陈晨', '设计组', [('in','新图标的两个版本都放在共享目录了。'),('out','收到了，下午一起过一下？'),('in','好，三点见。')]),
    ('192.0.2.29', 'dev-01', '周宁', '研发组', [('out','打包好了，我把测试结果发给你。')]),
]:
    peer = dict(key=ip, ip=ip, host=host, nickname=name, group=group, user=name, port=2425)
    with (profile / 'logs' / (ip+'.jsonl')).open('w') as f:
        for i, (direction, body) in enumerate(messages):
            print(json.dumps(dict(dir=direction, pkt=i+1, text=body, ts=1795510800+i*60, read=True, peer=peer)), file=f)
PY
# Fail closed if unprivileged namespaces are disabled: never broadcast on the host LAN.
unshare -Urn sh -ec 'ip link set lo up; exec xvfb-run -a -s "-screen 0 1200x800x24 -dpi 96" dbus-run-session -- bash -se' <<'X11'
"$BIN" >"$HOME/app.log" 2>&1 & pid=$!
trap 'kill "$pid" 2>/dev/null || :; wait "$pid" 2>/dev/null || :' EXIT
w=''
for ((i=0;i<150;i++)); do
    w=$(xdotool search --onlyvisible --name '^Open IPMsg( v[0-9].*)?$' 2>/dev/null | tail -1)
    [[ -z $w ]] || break
    kill -0 "$pid" 2>/dev/null || break
    sleep .2
done
[[ -n $w ]] || { tail -30 "$HOME/app.log" >&2; exit 1; }
xdotool windowmove "$w" 60 40 windowsize "$w" 980 660 windowfocus "$w"
click(){ xdotool mousemove --window "$w" "$1" "$2" click "${3:-1}"; }
snap(){ xdotool mousemove --window "$w" 75 32; sleep 2; import -window root -crop 980x660+60+40 +repage "$OUT/$1.png"; }
# A mapped Vulkan window can still have a black backbuffer on its first frame.
ready=0
for ((i=0;i<10;i++)); do
    snap empty-light
    if python3 -c 'from PIL import Image, ImageStat; import sys; sys.exit(max(ImageStat.Stat(Image.open(sys.argv[1]).convert("RGB")).stddev) <= 5)' "$OUT/empty-light.png" 2>/dev/null; then ready=1; break; fi
    xdotool mousemove --window "$w" 100 32
done
[[ $ready = 1 ]] || { echo 'Timed out waiting for the first painted frame' >&2; exit 1; }
click 126 125; snap chat-light
click 319 508; snap emoji; click 370 458; snap stickers; click 800 380; sleep .5
click 430 159 3; snap menu; xdotool key Escape; sleep .5; click 800 380
click 922 60; snap confirm; xdotool key Escape; sleep .5
xdotool key ctrl+f; snap find; xdotool key Escape; sleep .5
click 31 626; snap settings
X11
