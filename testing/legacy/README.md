# Compare Go v2.1.4 and Rust

You already have `Northbound (2019).mkv` when you pair a folder. The remote
file has the same name and size. Go lists it over loopback HTTP. Rust reads
the same seeded file from a local replica. What does each client report
on first use and after restart?

| Eight-byte fixture | Go `once` (saved record) | Rust `plan` (proposal) |
|---|---|---|
| Different contents | `synced` twice, despite different bytes | `Conflict: keep both copies` twice |
| Identical contents | `synced` twice | `No changes proposed.` twice |

Both leave the local bytes intact. Rust [checks the local file](../../crates/sync-core/src/folders/plan.rs)
when the replica supplies verified content. A listing with only size and
CRC32 still requires review. A proposal creates no mapping or conflict copy.
Planning and rescan share an 8 MiB limit per scan for hashing untracked
candidates. Hashing runs synchronously. Over-budget files, hard links
and ambiguous names stay in review. Pending operations take priority.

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
cargo xtask compare --release --seed 42 --samples 10 > ../release.json
```

Both comparisons default to debug builds. `--release` builds the Rust
harness, daemon and CLI together with Cargo's release profile. Check
`rust_build_directory` and `rust_debug_assertions` before comparing runs.
The directory identifies the Cargo output location. Profile overrides
can change optimization settings.

The seed sets the remote bytes in big-endian order. The mismatch flips every
bit. Both clients use fresh private profiles for each case. Each profile
survives one process restart. Read each array in first-run, restart order.
The two observations refer to one file. The harness checks the exact Go
record, Rust plan, request sequences and local bytes. An unexpected result
stops the run with a nonzero exit and no success report.

`--samples` accepts 2–50 pairs per case. It discards a warmup pair, then
alternates Rust first and Go first. `diagnostic_us` includes raw wall times,
median, minimum and maximum. Each timer runs from the first launch to the
final observed exit. The harness requests 100 µs between exit polls.
Go runs `once` with loopback requests and a database write path.
Rust timing includes all CLI `plan` launches and the requested 10 ms waits
while the fixture daemon checks the existing file. The daemon is already
running with `replica.json`. Setup, builds, daemon startup, Bolt
inspection and post-run checks are outside the timers.

Compare each command against itself on the same machine. These paths do
different work. Neither the elapsed times nor the request counts establish
a speedup. The fixture does not measure transfer throughput, production
network behavior or memory use.

## Interrupted downloads

```bash
cargo xtask compare resume --seed 42 > ../resume.json
cargo xtask compare resume --seed 42 --samples 2 > ../resources.json
cargo xtask compare resume --release --seed 42 --samples 5 > ../release-resources.json
```

The loopback server advertises eight bytes, sends four and closes the
connection. The destination must stay absent. Restart each process with
its saved state and check every final byte.

| Client | First body | Restart offset | Second body | Bytes fetched again |
|---|---:|---:|---:|---:|
| Go | 4 | 4 | 4 | 0 |
| Rust | 4 | 4 | 4 | 0 |

Rust checks the partial body against its replica before staging. The seeded replica
supplies Rust's expected content outside the network. `body_bytes` counts
media payload written by the server. `refetched_bytes` counts repeated bytes.

Each batch recovers four independent profiles using consecutive seeds.
Workers run in groups of 1, 2 or 4. The same four files run at each
setting. This measures concurrent processes. It cannot establish how
one daemon schedules competing transfers.

With `--samples`, each setting gets a warmup pair and alternating client
order. Read `batch_us` once per batch and the other series once per
profile, in seed order. Preparation, the injected failure and final byte
checks happen outside the batch. Batch time includes worker launch and
cleanup. An unexpected failure stops the run without publishing a sample.

`launch_wait_us` starts when all four profiles are ready and ends just
before the harness spawns that profile's process. It includes thread
scheduling, command setup and the time to run and reap earlier groups.
`completion_us` adds that profile's `restart_us` to its wait. Read each
batch's four samples alongside its `batch_us` value. Compare the same
position across batches. With fewer than four workers, the median mixes profiles that start immediately
with those that wait for an earlier group to exit. These waits describe
the harness schedule. The daemon's internal queue is outside this measurement.

`restart_us` ends at Go process exit or Rust's observed commit receipt.
Rust skips retry backoff using a fixture clock. Its status check includes
CLI startup. For Rust, `target_visible_us` runs from daemon launch until
the harness sees the destination, including the 10 ms polling interval.
`status_us` then covers the CLI call and receipt check. Together these
equal `restart_us` for each sample. `teardown_us` covers termination
and reaping after that check, including the requested 100 µs poll delay.
Go runs to exit without a status CLI.

`user_cpu_us`, `system_cpu_us` and
`peak_rss_bytes` come from `wait4` for the restarted Go process or Rust
daemon. Rust accounting includes serving the status request and any idle
time until termination. The fixture server and status CLI run separately.
`true_peak_rss_bytes` measures `/usr/bin/true` as a launch reference. On
Linux the reported peak may include memory inherited at launch. Do not
subtract the reference or sum peaks across processes.

Use these numbers to track each client over time. The small payload and
different completion checks cannot establish a throughput advantage.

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
