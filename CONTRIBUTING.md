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
The CLI currently has no dependencies. Review its full normal and build dependency tree before extending the allowlist.
Keep desktop and GPU libraries out of that tree.

Append `--json` to either command for one JSON object per check on stdout.
Diagnostics go to stderr. Exit codes: `0` passed, `1` failed, `2` invalid arguments.
An `unimplemented` entry identifies future coverage and does not count as a pass or failure.
If Cargo fails before xtask starts, check the linker and repeat locked setup.

The [Linux job](.github/workflows/verify.yml) runs both commands with an empty home and no network access.
Local commands use Cargo's offline mode. It does not restrict sockets opened by tests.
