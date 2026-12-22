#!/bin/bash
set -euo pipefail
unset RUSTUP_TOOLCHAIN
test "$CARGO_NET_OFFLINE" = true
test "$RUNE_CREDENTIALS" = memory
test "$RUNE_LOGIN_ITEM" = memory
case "$RUNNER_OS" in
    macOS)
        export MACOSX_DEPLOYMENT_TARGET=13.0
        formats=app
        bin=sync-rune-probe
        ;;
    Windows)
        formats=win-dir,win-setup
        bin=sync-rune-probe.exe
        ;;
    *) exit 2 ;;
esac

cargo build --frozen
cargo test --frozen -- --test-threads=1
cargo build --frozen --manifest-path "$RUNE_SOURCE/crates/rune-cli/Cargo.toml" \
    -p rune-cli --target-dir target/cli
target/cli/debug/rune bundle --debug --name 'Sync Rune Probe' --id org.example.sync-rune-probe \
    --bin-path "target/debug/$bin" --format "$formats" --out-dir target/native

if [[ "$RUNNER_OS" == macOS ]]; then
    app='target/native/Sync Rune Probe.app'
    plutil -lint "$app/Contents/Info.plist"
    codesign --verify --strict "$app"
    cargo test --frozen --test macos_floor -- --ignored --nocapture
    executable="$app/Contents/MacOS/$bin"
else
    executable="target/native/sync-rune-probe-windows-x86_64/$bin"
    cmp "target/debug/$bin" "$executable"
    perl -e 'binmode STDIN; while (<STDIN>) { exit 0 if /RNWININSTALL_V1\x00/ } exit 1' < "$executable"
    tail -c 80 target/native/*-setup.exe > target/footer
    printf 'RNWINSETUP_V1\0\0\0' > target/magic
    head -c 16 target/footer | cmp - target/magic
fi
"$executable" --script activity.json --frames 40 --tree target/activity.json
grep -Fq '"text": "src"' target/activity.json
grep -Fq '"text": "Magnet received"' target/activity.json
