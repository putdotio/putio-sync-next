#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
test "$(id -u)" -ne 0
test "$(ip -o link show | wc -l)" -eq 1
ip link show lo >/dev/null
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=3 CARGO_TARGET_DIR="$PWD/target"
export RUNE_LOGIN_ITEM=memory RUNE_CREDENTIALS=memory XDG_RUNTIME_DIR="$HOME"
source_dir=${1:?Pass the pinned Rune checkout}
test "$(git -C "$source_dir" rev-parse HEAD)" = 966489f0d58087b2ae6b415f23ec2662a6bbf7c6
git -C "$source_dir" diff --quiet HEAD
cargo build --frozen --manifest-path "$source_dir/crates/rune-cli/Cargo.toml" \
    -p rune-cli --target-dir "$PWD/target/cli"
out=$(mktemp -d "$PWD/target/packages.XXXXXX")
echo "$out"
bundle() {
    target/cli/debug/rune bundle --name 'Sync Rune Probe' --id org.example.sync-rune-probe \
        --debug "$@"
}
cargo build --frozen
bundle --out-dir "$out/linux" --bin-path target/debug/sync-rune-probe --format linux-dir,deb
dpkg-deb -x "$out/linux"/*.deb "$out/unpacked"
linux="$out/unpacked/usr/bin/sync-rune-probe"
cmp "$linux" target/debug/sync-rune-probe
timeout 60 "$linux" --script activity.json --frames 40 --snap "$out/deb.png" --tree "$out/deb.json"
grep -Fq '"text": "Magnet received"' "$out/deb.json"
file "$out/deb.png" | grep 'PNG image data, 840 x 800'
timeout 25 xvfb-run -a bash x11.sh "$linux"

target=x86_64-pc-windows-gnu
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
cargo build --frozen --target "$target"
exe="target/$target/debug/sync-rune-probe.exe"
x86_64-w64-mingw32-objdump -p "$exe" > "$out/headers"
grep -F '(Windows GUI)' "$out/headers"
if ! LC_ALL=C grep -aPq 'RNWININSTALL_V1\x00' "$exe"; then
    echo 'Missing Windows install handler marker' >&2
    exit 1
fi
bundle --out-dir "$out" --target "$target" --bin-path "$exe" --format win-dir,win-setup
cmp "$exe" "$out"/*-windows-x86_64/sync-rune-probe.exe
tail -c 80 "$out"/*-setup.exe > "$out/footer"
LC_ALL=C grep -aPq '^RNWINSETUP_V1\x00\x00\x00' "$out/footer"
wc -c "$out/linux"/*.deb "$out"/*-setup.exe

MACOSX_DEPLOYMENT_TARGET=13.0 cargo check --frozen --target aarch64-apple-darwin
