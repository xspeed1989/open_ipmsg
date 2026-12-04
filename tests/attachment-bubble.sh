#!/usr/bin/env bash
# X11 视觉回归：三张文件卡片和右下角回执应共用同一块绿色背景。
set -euo pipefail
bin=$(realpath "${1:-target/release/open-ipmsg}")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
export HOME=$work XDG_DATA_HOME=$work/data XDG_CONFIG_HOME=$work/config XDG_CACHE_HOME=$work/cache XDG_RUNTIME_DIR=$work/runtime
export XDG_SESSION_TYPE=x11 XDG_CURRENT_DESKTOP=X11 GPUI_X11_SCALE_FACTOR=1
unset WAYLAND_DISPLAY WAYLAND_SOCKET HYPRLAND_INSTANCE_SIGNATURE DBUS_SESSION_BUS_ADDRESS
mkdir -pm700 "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME/io.github.open-ipmsg.app/logs"
python3 - <<'PY'
import json, os, time
from pathlib import Path
root = Path(os.environ['XDG_DATA_HOME']) / 'io.github.open-ipmsg.app'
(root / 'config.json').write_text(json.dumps(dict(nickname='Me', lang='en', theme='light')))
peer = dict(key='192.0.2.12', ip='192.0.2.12', nickname='Test', host='test', group='Test')
m = dict(dir='out', kind='text', ts=int(time.time()), peer=peer, enc=True, rcpt=True, delivered=True)
files = []
for i, (name, size) in enumerate([('AutoTelegram_0.1.1_x64-setup.exe', 71101972), ('IPMSG for Win.lnk', 1126), ('open-ipmsg.exe', 73819750)]):
    p = root / name
    p.touch()
    files.append(dict(id=i+1, name=name, path=str(p), size=size))
rows = [dict(m, pkt=1, text='previous'), dict(m, pkt=2, text='', files=files)]
(root / 'logs/192.0.2.12.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in rows))
PY
unshare -Urn sh -ec 'ip link set lo up; exec xvfb-run -a -s "-screen 0 1200x800x24 -dpi 96" dbus-run-session -- bash -se -- "$1"' _ "$bin" <<'X11'
"$1" >"$HOME/app.log" 2>&1 & app=$!
trap 'kill "$app" 2>/dev/null || :' EXIT
w=$(timeout 10 xdotool search --sync --onlyvisible --name '^Open IPMsg$')
xdotool windowmove "$w" 60 40 windowsize "$w" 980 660 windowfocus "$w"
sleep .5
xdotool mousemove --window "$w" 126 125; sleep .3; xdotool click 1
sleep 1
import -window root -crop 11x400+960+126 +repage -depth 8 rgb:"$HOME/columns"
python3 - <<'PY'
import itertools, os
from pathlib import Path
rgb = (Path(os.environ['HOME']) / 'columns').read_bytes()
rows = [rgb[i:i+33] for i in range(0, len(rgb), 33)]
runs = [(c, len(list(g))) for c, g in itertools.groupby(tuple(row[:3]) for row in rows)]
card = (236, 252, 228)
indices = [i for i, (color, height) in enumerate(runs) if color == card and height > 10]
assert len(indices) == 3, f'Expected three visible file cards, got {len(indices)}'
heights = [runs[i][1] for i in indices]
assert max(heights) - min(heights) <= 1, f'File card heights diverged: {heights}'
# 在锁图标和气泡右侧内边距各取一列，确认图标旁、图标下都还是绿底。
after_card = sum(h for _, h in runs[:indices[-1] + 1])
green = bytes((149, 236, 105))
padding = list(itertools.takewhile(lambda row: row[-3:] == green, rows[after_card:]))
assert len(padding) >= 20, 'Green bubble ended before the receipt and bottom padding'
assert any(r < 120 and g < 200 and b < 100 for r, g, b in (row[:3] for row in padding[:-8])), 'Lock was not painted inside the green bubble'
assert all(row[:3] == green for row in padding[-8:]), 'Missing green padding below the lock'
print('PASS: all three English file cards leave room for the receipt inside the bubble')
PY
X11
