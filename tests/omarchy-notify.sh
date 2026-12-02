#!/usr/bin/env bash
# In a disposable Hyprland session: start the native app and Omarchy shell,
# hide the main window, then run: tests/omarchy-notify.sh APP_PID SHELL_PID [display]
# Uses the actual Omarchy card handlers. Requires an otherwise empty inbox/deck.
set -euo pipefail
app=${1:?test app PID}; shell=${2:?test Quickshell PID}
[[ $(ip -o link show | wc -l) == 1 && -n ${XDG_DATA_HOME:-} ]] || { echo 'Requires an isolated loopback-only test session' >&2; exit 2; }
logs=$XDG_DATA_HOME/io.github.open-ipmsg.app/logs
older=127.77.0.2; newer=127.77.0.3
[[ ! -e $logs/$older.jsonl && ! -e $logs/$newer.jsonl ]]
card() { qs ipc --pid "$shell" call notifications "$@"; }
mapped() { hyprctl -j clients | jq -e --argjson p "$app" 'any(.[]; .pid == $p and .mapped)' >/dev/null; }
wait_for() { for _ in {1..50}; do "$@" && return 0; sleep .1; done; return 1; }
count_is() { [[ $(card count) == "$1" ]]; }
read_by_app() { jq -se 'length > 0 and all(.[]; .read == true)' "$logs/$1.jsonl" >/dev/null; }
message() {
    python3 - "$1" <<'PY'
import socket, sys, time
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
    s.bind((sys.argv[1], 0))
    pkt = time.time_ns() // 1000000 % 2**32
    s.sendto(f"1:{pkt}:peer:test:32:test message\0".encode(), ("127.0.0.1", 2425))
PY
}
kill -0 "$app"; if mapped; then echo 'Hide the test window first' >&2; exit 2; fi
count_is 0
message "$older"; wait_for count_is 1
sleep 1.1 # The generic tray action would now choose the newer unread peer.
message "$newer"; wait_for count_is 2
if [[ -n ${3:-} ]]; then card probe | jq -e --arg d "$3" '.targetDisplay == $d' >/dev/null; fi
[[ $(card dismissOne) == ok ]]; wait_for count_is 1
sleep .2
if mapped; then echo 'FAIL: dismissing a card opened the app' >&2; exit 1; fi
[[ $(card invokeLast) == ok ]]
wait_for mapped; wait_for read_by_app "$older"
jq -se 'length == 1 and .[0].read == false' "$logs/$newer.jsonl" >/dev/null
echo 'PASS: body restores the hidden window and opens only the clicked peer; dismiss does not'
wait_for count_is 0
message "$newer"; wait_for count_is 1
[[ $(card invokeAction 1) == ok ]]; wait_for read_by_app "$newer"
echo 'PASS: Open button switches the visible window to its sender'
