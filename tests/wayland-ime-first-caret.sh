#!/usr/bin/env bash
# Run Open IPMsg with WAYLAND_DEBUG=client, open a chat from the initial
# contact list, and pass the trace here before typing in the composer.
set -euo pipefail

awk '
    /-> .*zwp_text_input_v3.*\.enable\(/ { enabled = 1; pending = committed = 0 }
    /-> .*zwp_text_input_v3.*\.disable\(/ { enabled = 0 }
    enabled && /-> .*zwp_text_input_v3.*\.set_cursor_rectangle\(/ {
        pending = /set_cursor_rectangle\([1-9][0-9]*, [1-9][0-9]*, [0-9]+, [1-9][0-9]*\)/
    }
    enabled && /-> .*zwp_text_input_v3.*\.commit\(/ { committed = pending }
    enabled && /zwp_text_input_v3.*\.(preedit_string|commit_string)\(|wl_keyboard.*\.key\(/ { exit }
    END {
        if (!committed) {
            print "FAIL: no valid composer caret rectangle committed before typing" > "/dev/stderr"
            exit 1
        }
        print "PASS: composer caret rectangle committed before typing"
    }
' "${1:?usage: bash tests/wayland-ime-first-caret.sh WAYLAND_TRACE}"
