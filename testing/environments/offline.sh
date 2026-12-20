#!/bin/bash
set -euo pipefail
test "$(ip -o link show | wc -l)" -eq 1
cargo xtask doctor --json
cargo xtask verify --offline --json
cargo xtask scenario shared-state --seed 42 --json
bundle="$HOME/control.json"
status=0
cargo xtask scenario shared-state --seed 42 --drop-persistence --bundle "$bundle" --json || status=$?
test "$status" -eq 1
grep -q '"lost_both":true' "$bundle"
status=0
cargo xtask replay "$bundle" --json --bundle "$HOME/replay.json" || status=$?
test "$status" -eq 1
grep -q '"lost_both":true' "$HOME/replay.json"
