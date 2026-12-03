#!/usr/bin/env bash
set -euo pipefail

llvm-readobj --coff-resources "${1:?usage: bash tests/windows-icon.sh <open-ipmsg.exe>}" |
  awk '/^  Type:/ { group = /GROUP_ICON \(ID 14\)/ } group && /Name: \(ID 1\)/ { found = 1 } END { if (!found) { print "Missing Windows icon group #1" > "/dev/stderr"; exit 1 } }'
