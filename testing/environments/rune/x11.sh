#!/bin/bash
set -euo pipefail
[[ "${XAUTHORITY:-}" == */xvfb-run.*/Xauthority ]]
test "$(ip -o link show | wc -l)" -eq 1
start=$(date +%s%3N)
"$1" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT
window=$(timeout 10 xdotool search --sync --onlyvisible --all --pid "$pid" --name '^Sync Rune Probe$')
echo "map_ms=$(($(date +%s%3N) - start))"
xdotool windowfocus --sync "$window"
test "$(xdotool getwindowfocus)" = "$window"
top -b -d 2 -n 2 -p "$pid" | awk -v pid="$pid" '$1 == pid { print "cpu_percent=" $9 }'
grep '^VmRSS:' "/proc/$pid/status"
start=$(date +%s%3N)
xdotool key ctrl+q
wait "$pid"
trap - EXIT
echo "exit_ms=$(($(date +%s%3N) - start))"
