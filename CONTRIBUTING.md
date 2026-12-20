# Verify a clean checkout

Install [rustup](https://rustup.rs/) and a native linker (Ubuntu: `build-essential`, macOS: Xcode Command Line Tools, Windows: MSVC Build Tools with the Windows SDK).
Install `tar` with gzip support and make sure it is on `PATH` for SDK verification.
Clear any `RUSTUP_TOOLCHAIN` override. Run these commands from the repository root:

```sh
rustup toolchain install --no-self-update
cargo fetch --locked
```

Rustup installs the [pinned compiler and components](rust-toolchain.toml).
Keep that toolchain and Cargo's cache available. You can disconnect now.

```sh
cargo xtask doctor
cargo xtask verify
```

`doctor` checks prerequisites. `verify` repeats those checks and runs the [workspace gates](xtask/src/main.rs).
Review the CLI's full normal and build dependency tree before extending the allowlist.
Keep desktop and GPU libraries out of that tree.

Append `--json` to either command for one JSON object per check on stdout.
Diagnostics go to stderr. Exit codes: `0` passed, `1` failed, `2` invalid arguments.
If Cargo fails before xtask starts, check the linker and repeat locked setup.

The [Linux job](.github/workflows/verify.yml) runs both commands with an empty home and only loopback networking.
Local commands use Cargo's offline mode. It does not restrict sockets opened by tests.

## Replay shared settings

Use Linux or macOS with a pseudo-terminal, loopback and a temporary filesystem
that supports atomic file exchange. Other platforms fail this part of `verify`.
Remove `PUTIO_*`, `AUTHORIZATION`, `OAUTH_TOKEN` and `ACCESS_TOKEN` from the environment first.

```sh
cargo xtask scenario shared-state --seed 42 --json
cargo xtask scenario shared-state --seed 42 --drop-persistence --json
```

The [scenario](crates/sync-testkit/src/scenario/mod.rs) starts two isolated profiles with the same seed.
Each daemon validates a synthetic token against its own loopback fixture. A CLI edit must reach
the TUI and survive a killed daemon. The second command should exit `1`: the disposable daemon
acknowledges revision 2 but returns revision 1 after restart. `verify` requires both outcomes.

The fixture probes range requests, TUS and transfers directly. The Sync clients only change settings.
The optional [Go v2.1.4 replay](testing/legacy) needs a separate source archive and Go toolchain.
