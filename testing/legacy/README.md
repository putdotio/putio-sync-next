# Replay the Go v2.1.4 size comparison

This optional baseline requires Go, a native compiler and a local clone of
[putio-sync](https://github.com/putdotio/putio-sync/tree/1d3581a6eb02e8dddc5b1c8d4ce48dbd0afc7e0a).
Change the archive source path if needed. Start at the Rust checkout root with
an unused `target/legacy` directory. Only module setup needs network access.

```bash
set -euo pipefail
revision=1d3581a6eb02e8dddc5b1c8d4ce48dbd0afc7e0a
mkdir -p target
mkdir target/legacy
mkdir target/legacy/src target/legacy/home
git -C ../putio-sync archive "$revision" | tar -x -C target/legacy/src
(
  cd target/legacy/src
  export HOME="$PWD/../home"
  tools="$(dirname "$(command -v go)"):/usr/bin:/bin"
  env -i HOME="$HOME" PATH="$tools" GOTOOLCHAIN=local GOFLAGS=-modcacherw GOPROXY=https://proxy.golang.org go mod download
  env -i HOME="$HOME" PATH="$tools" GOTOOLCHAIN=local GOFLAGS=-modcacherw GOPROXY=off go build -mod=readonly \
    -overlay ../../../testing/legacy/overlay.json \
    -ldflags "-X main.version=2.1.4 -X main.commit=$revision" \
    -o ../legacy-sync ./cmd/putio-sync
  env -i HOME="$HOME" PATH="$tools" GOTOOLCHAIN=local GOFLAGS=-modcacherw GOPROXY=off go build -mod=readonly \
    -o ../inspect ../../../testing/legacy/inspect/main.go
)
cargo xtask scenario legacy --seed 42
```

The [build overlay](overlay.json) replaces only the [HTTP transport](http.go).
It sends the client's API GETs to the fixture over loopback HTTP and refuses
other targets and methods. The client gets a synthetic OAuth token and an
empty home with a seeded library. `once` disables the WebSocket. No installed
client, live login or transfer runs here.

The [scenario](../../crates/sync-testkit/src/scenario/legacy.rs) starts the CLI
twice. It checks the local bytes, the exact API requests and the [read-only
Bolt inspection](inspect/main.go) after each exit. Different eight-byte files
must remain unsynced. A successful reproduction means v2.1.4 instead recorded
`synced` with the remote CRC while retaining different local bytes.
Remove the disposable `target/legacy` build and module cache when finished.
