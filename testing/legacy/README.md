# Compare Go v2.1.4 and Rust

You already have `Northbound (2019).mkv` when you pair a folder. The remote
file has the same name and size. Go lists it over loopback HTTP. Rust reads
the same seeded file from a local replica. What does each client report
on first use and after restart?

| Eight-byte fixture | Go `once` (saved record) | Rust `plan` (proposal) |
|---|---|---|
| Different contents | `synced` twice, despite different bytes | `Conflict: keep both copies` twice |
| Identical contents | `synced` twice | The same conflict twice |

Both leave the local bytes intact. Rust avoids a false match but asks for
review even for identical files. [An untracked local file](../../crates/sync-core/src/folders/plan.rs)
has no verified local digest in this plan. A proposal does not create a conflict copy.

## Prepare the baseline on Linux or macOS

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
cargo xtask compare --seed 42
```

## Replay and measure

Run from a clean checkout root. Keep
reports outside the checkout. The first two reports must match byte for byte.

```bash
cargo xtask compare --seed 42 > ../first.json
cargo xtask compare --seed 42 > ../repeat.json
cmp ../first.json ../repeat.json
cargo xtask compare --seed 42 --samples 10 > ../timed.json
```

The seed sets the remote bytes in big-endian order. The mismatch flips every
bit. Both clients use fresh private profiles for each case. Each profile
survives one process restart. Read each array in first-run, restart order.
The two observations refer to one file. The harness checks the exact Go
record, Rust plan, request sequences and local bytes. An unexpected result
stops the run with a nonzero exit and no success report.

`--samples` accepts 2–50 pairs per case. It discards a warmup pair, then
alternates Rust first and Go first. `diagnostic_us` includes raw wall times,
median, minimum and maximum. Each timer covers process launch to observed
exit (100 µs requested sleep between polls). Go runs `once` with loopback requests and a
database write path. Rust runs a debug CLI plan against an already running
fixture daemon with `replica.json`. Setup, builds, daemon startup, Bolt
inspection and post-run checks are outside the timers.

Compare each command against itself on the same machine. These paths do
different work. Neither the elapsed times nor the request counts establish
a speedup. The fixture does not measure transfer throughput, production
network behavior or memory use.

## Go-only reproduction

Use `cargo xtask scenario legacy --seed 42` for the original counterexample.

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
