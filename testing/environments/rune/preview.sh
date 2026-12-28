#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_NET_OFFLINE=true RUNE_LOGIN_ITEM=memory RUNE_CREDENTIALS=memory
export XDG_RUNTIME_DIR="$HOME" CARGO_TARGET_DIR="$PWD/target" CARGO_BUILD_JOBS=3
cargo test --frozen --example preview -- --test-threads=1
cargo build --frozen --example preview
out=$(mktemp -d target/preview.XXXXXX)
echo "$out"

render() {
    local frame=$1 expected=$2 n=0 key
    shift 2
    {
        echo '['
        for key in "$@"; do
            if ((n)); then echo ','; fi
            n=$((n + 4))
            printf '{"t":0.%02d,"type":"key","name":"%s"}' "$n" "$key"
        done
        echo ']'
    } > "$out/$frame.keys.json"
    timeout 60 target/debug/examples/preview --frames 40 --script "$out/$frame.keys.json" \
        --snap "$out/$frame.png" --tree "$out/$frame.json"
    file "$out/$frame.png" | grep 'PNG image data, 896 x 696'
    grep -Fq "\"text\": \"$expected\"" "$out/$frame.json"
}

start=(Tab Tab Enter Enter)
render welcome 'Download from put.io'
render confirm 'Confirm folders' Tab Tab Enter
render activity 'Downloading 2 files' "${start[@]}"
grep -Fq '"text": "952 MB of 1.4 GB"' "$out/activity.json"
render paused 'Downloads paused' "${start[@]}" Enter
render resumed 'Downloading 2 files' "${start[@]}" Enter Enter
render disconnected 'Drive disconnected' "${start[@]}" Tab Tab Enter
render reconnected 'Downloading 2 files' "${start[@]}" Tab Tab Enter Enter
render tray 'Show Activity' "${start[@]}" Tab Enter
render stop 'Stop syncing and quit?' "${start[@]}" Tab Enter Tab Tab Tab Enter
render dark 'Downloading 2 files' Tab Enter Tab Enter Enter
if cmp -s "$out/activity.png" "$out/dark.png"; then
    echo "Appearance did not change" >&2
    exit 1
fi
