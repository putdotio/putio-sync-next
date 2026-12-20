#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
test "$(id -u)" -ne 0
test "$(ip -o link show | wc -l)" -eq 1
ip link show lo >/dev/null
export CARGO_NET_OFFLINE=true RUNE_LOGIN_ITEM=memory RUNE_CREDENTIALS=memory
export XDG_RUNTIME_DIR="$HOME" CARGO_TARGET_DIR="$PWD/target"
export CARGO_BUILD_JOBS=3
cargo fmt --check
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen -- --test-threads=1
cargo build --frozen
out=$(mktemp -d target/render.XXXXXX)
echo "$out"
render() {
    /usr/bin/time -f 'elapsed=%e peak_kib=%M exit=%x' timeout 60 target/debug/sync-rune-probe \
        --snap "$out/$1.png" --tree "$out/$1.json" --frames 40 "${@:2}"
    file "$out/$1.png" | grep 'PNG image data, 840 x 800'
}
render initial
render activity --script activity.json
grep -Fq '"text": "No folder selected"' "$out/initial.json"
grep -Fq '"text": "Drop a file or link here"' "$out/initial.json"
grep -Fq '"text": "src"' "$out/activity.json"
grep -Fq '"text": "Magnet received"' "$out/activity.json"
if cmp -s "$out/initial.png" "$out/activity.png"; then
    echo "Input did not change the rendered frame" >&2
    exit 1
fi
