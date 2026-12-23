#!/bin/bash
# Run a command on a hosted Linux runner with an empty home and only loopback networking.
set -euo pipefail
unset RUSTUP_TOOLCHAIN
rustup toolchain install --no-self-update
export CARGO_HOME="$RUNNER_TEMP/cargo"
echo "CARGO_HOME=$CARGO_HOME" >> "$GITHUB_ENV"
cargo fetch --locked
tools="$(dirname "$(rustup which cargo)")"
sudo unshare --net bash -ec 'ip link set lo up; exec "$@"' bash \
    setpriv --reuid "$(id -u)" --regid "$(id -g)" --clear-groups \
    env -i HOME="$(mktemp -d)" CARGO_HOME="$CARGO_HOME" PATH="$tools:/usr/bin:/bin" \
    CARGO_PROFILE_DEV_DEBUG="$CARGO_PROFILE_DEV_DEBUG" \
    bash -ec "$1"
