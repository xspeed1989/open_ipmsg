#!/usr/bin/env bash
# Linux GUI regression: Xvfb has no WM to perform a best-effort minimize request.
# A tray close must actually unmap the window; SNI Activate must restore the same session.
set -euo pipefail
bin=$(realpath "${1:-target/debug/open-ipmsg}")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
export HOME=$work XDG_RUNTIME_DIR=$work/run XDG_DATA_HOME=$work/data XDG_CONFIG_HOME=$work/config XDG_CACHE_HOME=$work/cache
export XDG_SESSION_TYPE=x11 XDG_CURRENT_DESKTOP=X11 GDK_BACKEND=x11
unset WAYLAND_DISPLAY WAYLAND_SOCKET HYPRLAND_INSTANCE_SIGNATURE DBUS_SESSION_BUS_ADDRESS
mkdir -pm700 "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME/io.github.open-ipmsg.app"
unshare -Urn sh -ec 'ip link set lo up; exec xvfb-run -a -s "-screen 0 1200x800x24" dbus-run-session -- bash -se -- "$1"' _ "$bin" <<'X11'
set -eu
bin=$1
visible(){ xdotool search --onlyvisible --name '^Open IPMsg$' 2>/dev/null; }
until_true(){ for _ in {1..100}; do "$@" && return; sleep .1; done; return 1; }
closed(){ ! visible >/dev/null; }
click_close(){
    until_true visible >/dev/null; w=$(visible)
    xdotool windowmove "$w" 60 40 windowsize "$w" 980 660 windowfocus "$w" mousemove --window "$w" 958 17
    sleep 1; xdotool click 1
    until_true closed || { echo 'FAIL: main window still visible after clicking ×' >&2; return 1; }
}
"$bin" >"$HOME/app.log" 2>&1 & app=$!
trap 'kill "${app:-}" "${watcher:-}" 2>/dev/null || :' EXIT
click_close; wait "$app"; echo 'PASS: without a tray, × exits even with first-run settings open'
printf '%s\n' '{"nickname":"test"}' > "$XDG_DATA_HOME/io.github.open-ipmsg.app/config.json"
python3 - <<'PY' &
import dbus.service, os
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib
DBusGMainLoop(set_as_default=True)
iface = 'org.kde.StatusNotifierWatcher'
class Watcher(dbus.service.Object):
    @dbus.service.method('org.freedesktop.DBus.Properties', in_signature='ss', out_signature='v')
    def Get(self, interface, name):
        assert interface == iface and name == 'IsStatusNotifierHostRegistered'
        return dbus.Boolean(True)
    @dbus.service.method(iface, in_signature='s', out_signature='')
    def RegisterStatusNotifierItem(self, service):
        with open(os.environ['HOME']+'/tray-item', 'w') as f: f.write(str(service))
watcher = Watcher(dbus.service.BusName(iface, bus=dbus.SessionBus()), '/StatusNotifierWatcher')
GLib.MainLoop().run()
PY
watcher=$!
gdbus wait --session --timeout 5 org.kde.StatusNotifierWatcher
"$bin" >>"$HOME/app.log" 2>&1 & app=$!
until_true test -s "$HOME/tray-item"
check_icon(){
    python3 - "$(<"$HOME/tray-item")" "$1" <<'PY'
import dbus, hashlib, sys, time
props = dbus.Interface(dbus.SessionBus().get_object(sys.argv[1], '/StatusNotifierItem'), 'org.freedesktop.DBus.Properties')
iface = 'org.kde.StatusNotifierItem'
assert not props.Get(iface, 'IconName'), 'a theme icon masks the original artwork'
# The original 0.1.20 IconPixmap, including alpha, in SNI network byte order.
logo = '195f0ba8fd36eeefcb5bbb6993b9c6996e1685e522aef0664f82fd2870f66463'
blank = hashlib.sha256(bytes(64*64*4)).hexdigest()
frames = []
end = time.monotonic() + (3.1 if sys.argv[2] != 'idle' else 0)
while True:
    ((w, h, data),) = props.Get(iface, 'IconPixmap', byte_arrays=True)
    assert (w, h) == (64, 64)
    digest = hashlib.sha256(data).hexdigest()
    if not frames or frames[-1] != digest: frames.append(digest)
    if time.monotonic() >= end: break
    time.sleep(.06)
if sys.argv[2] == 'hide':
    assert frames == [blank, logo, blank, logo], frames
elif sys.argv[2] == 'unread':
    assert len(frames) >= 5 and set(frames) == {blank, logo}, frames
else:
    assert frames == [logo], frames
print('PASS: legacy tray pixels (' + sys.argv[2] + ')')
PY
}
check_icon idle
until_true visible >/dev/null; w=$(visible)
xdotool windowmove "$w" 60 40 windowsize "$w" 980 660 windowfocus "$w"
sleep .5; xdotool mousemove --window "$w" 125 125 click 1; sleep .3
xdotool mousemove --window "$w" 530 560 click 1 type 'unsent draft'
for action in close shortcut; do
    if [[ $action == close ]]; then click_close; else xdotool key ctrl+w; until_true closed; fi
    kill -0 "$app"
    if [[ $action == close ]]; then
        check_icon hide
        gdbus call --session --dest "$(<"$HOME/tray-item")" --object-path /StatusNotifierItem --method org.kde.StatusNotifierItem.Activate 0 0 >/dev/null
    else
        "$bin" # second launch requests that the existing window re-open
    fi
    until_true visible >/dev/null || { echo 'FAIL: window was not restored' >&2; exit 1; }
    [[ $(visible) == "$w" ]]
done
xdotool windowfocus "$w" mousemove --window "$w" 530 560 click 1 key ctrl+a ctrl+c
sleep .25; [[ $(timeout 3 xclip -selection clipboard -out) == 'unsent draft' ]] || { echo 'FAIL: draft lost after restore' >&2; exit 1; }
echo 'PASS: × and Ctrl+W hide; tray and relaunch restore the same window and draft'
logs=$XDG_DATA_HOME/io.github.open-ipmsg.app/logs
mkdir -p "$logs"
xdotool type 'first-line'
xdotool key ctrl+Return
xdotool type 'second-line'
xdotool key Return
until_true grep -Fq '"text":"first-line\nsecond-line"' "$logs/255.255.255.255.jsonl"
echo 'PASS: Ctrl+Enter inserts a newline; Enter sends the multiline draft'
printf '%s\n' '{"dir":"in","pkt":1,"ts":1,"text":"test"}' >"$logs/192.0.2.99.jsonl"
xdotool mousemove --window "$w" 125 125 click 1 # refresh the broadcast view; leave the peer unread
check_icon unread
gdbus call --session --dest "$(<"$HOME/tray-item")" --object-path /StatusNotifierItem --method org.kde.StatusNotifierItem.Activate 0 0 >/dev/null
until_true grep -q '"read":true' "$logs/192.0.2.99.jsonl"
check_icon idle
X11
