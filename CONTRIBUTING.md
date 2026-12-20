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

`verify` also kills the lease process with its daemon and TUI attached, and interrupts a separate fixture build.
Each run has a private directory and a cleanup process that watches a pipe from the owner.
Only the fixture daemon watches the lease pipe. Closing a client leaves the daemon running.
The save tests cover process death before and after file exchange. They cannot establish power-loss durability.
If an editor replaces the file during the exchange, compare `config.pending` with `config.toml`.
Keep both copies until you choose which one to install as `config.toml`, then move `config.pending` aside and restart.

### Fixture substitutions

The [loopback service](crates/sync-testkit/src/api.rs) implements the subset below.
Use the SDK schemas for full response validation.

| Probe | What the fixture substitutes |
|---|---|
| [OAuth](https://github.com/putdotio/putio-sdk-typescript/blob/63723cf3c2119367078b27d83aa98c21fcdfeadf/src/domains/auth.ts) | A single-use synthetic code replaces browser consent. The form omits client credentials and the redirect URI. Validation uses the [Go SDK](https://github.com/putdotio/go-putio/blob/v1.7.0/client.go) bearer header to keep tokens out of URLs. |
| [Files](https://github.com/putdotio/putio-sdk-typescript/blob/63723cf3c2119367078b27d83aa98c21fcdfeadf/src/domains/files.ts) and [transfers](https://github.com/putdotio/putio-sdk-typescript/blob/63723cf3c2119367078b27d83aa98c21fcdfeadf/src/domains/transfers.ts) | One page with abbreviated file and transfer objects. The Go walker reads the directory and file fields. Media, timestamps and transfer statistics are omitted. |
| [Range](https://github.com/putdotio/go-putio/blob/v1.7.0/files.go) | `/media/2` serves eight seed bytes with open-ended ranges. It replaces URL discovery, redirects and media authorization with a local bearer check. |
| [TUS](https://github.com/putdotio/go-putio/blob/v1.7.0/upload.go) | `/tus` and `/tus/1` replace the upload host and `/files/`. The probe requires `Tus-Resumable: 1.0.0`, uses a relative location and fixed lengths, and omits upload metadata and final file ID and CRC headers. |
