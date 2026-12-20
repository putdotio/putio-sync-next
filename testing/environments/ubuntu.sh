#!/bin/bash
set -euo pipefail
cloud-init status --wait --long >&2 || test "$?" -eq 2
test "$(uname -m)" = aarch64
test "$(id -un)" = contributor
test -z "${SSH_AUTH_SOCK:-}"
if findmnt -rn -t virtiofs,9p,fuse.sshfs; then exit 1; fi
sudo apt-get -qq update >&2
sudo env DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends build-essential git curl ca-certificates iproute2 >&2
git get-tar-commit-id < ../source.tar > .archive-revision
curl -qfsSL --proto '=https' https://static.rust-lang.org/rustup/archive/1.29.0/aarch64-unknown-linux-gnu/rustup-init -o rustup-init
echo '9732d6c5e2a098d3521fca8145d826ae0aaa067ef2385ead08e6feac88fa5792  rustup-init' | sha256sum -c - >&2
chmod 700 rustup-init
./rustup-init -y --no-modify-path --default-toolchain none >&2
export PATH="$HOME/.cargo/bin:/usr/bin:/bin"
rustup toolchain install --no-self-update >&2
tools="$(dirname "$(rustup which cargo)")"
cache="$(mktemp -d)"
CARGO_HOME="$cache" "$tools/cargo" fetch --locked
exec sudo unshare --net bash -ec 'ip link set lo up; exec "$@"' bash \
    setpriv --reuid "$(id -u)" --regid "$(id -g)" --clear-groups \
    env -i HOME="$(mktemp -d)" CARGO_HOME="$cache" PATH="$tools:/usr/bin:/bin" \
    bash testing/environments/offline.sh
