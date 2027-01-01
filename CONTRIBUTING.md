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
`scenario` and `replay` report `usage` and exit `2` for invalid arguments.
They report `blocked` and exit `3` when a prerequisite or bundle blocks execution.
If Cargo fails before xtask starts, check the linker and repeat locked setup.

A pull request runs the [quick checks](.github/workflows/verify.yml) with an [empty home and only loopback networking](testing/environments/ci.sh).
The `quick verify` job runs `verify --lint`, the recovery tests and every other test outside `sync-core` and `sync-lab`. The `quick files` job runs `sync-core` and the lab suites named in the workflow. The `verify` check waits for both. The SDK package, first launch and shared settings checks run only in the full checks.
Changes to filenames, pipes or `xtask` also need the [Windows checks](.github/workflows/filenames.yml); they run in the full checks, not on a pull request.
A push to `main` runs the quick checks only when their saved dependency builds can change.

The [full checks](.github/workflows/full.yml) are manual and run everything, including every lab suite, the planted bugs, the work budget and the Windows, macOS, drive, login and vault checks.
A release must call them with the exact commit it ships and need their result. Nothing else starts them.
Each slow workflow also takes a `revision` and can run alone.
Local commands use Cargo's offline mode. It does not restrict sockets opened by tests.

## Run the full checks before a merge

Before you merge a change to the code that scans, plans, moves, restores, downloads or deletes files, or to login, vault or drive handling, run the full checks on the head commit of the pull request and wait for them to pass.
That code is in these paths:

- `crates/sync-core/src/`, `crates/sync-daemon/src/`, `crates/sync-client/src/` and `crates/putio-sdk/src/`
- `crates/putio-sync/src/autostart.rs` and `crates/putio-sync/src/service.rs`
- `Cargo.lock`, `rust-toolchain.toml` and any `Cargo.toml`, because they change how that code is built
- `crates/sync-testkit/`, `xtask/`, `.cargo/config.toml`, `crates/putio-sync/examples/fixture-client.rs`, `crates/putio-sync/src/settings.rs`, `crates/sync-daemon/tests/named_pipe.rs` and `crates/sync-core/tests/filenames.rs`, because the Windows checks run only in the full checks

```sh
gh workflow run full.yml --ref main -f revision="$(gh pr view NUMBER --json headRefOid --jq .headRefOid)"
```

The run is named `Full checks of` and the commit. After a new push to the pull request, run them again.
Changes only to docs, UI or CI do not need them.

## Verify sign-in offline

Run `cargo test --frozen -p sync-daemon` on macOS or Linux. The
[terminal test](crates/sync-daemon/src/service/auth/tests/terminal.rs) runs the CLI against a separate
daemon test process. It uses a private socket, a temporary profile, loopback TLS and an in-memory vault.
The [settings fixture](crates/sync-daemon/tests/first_launch.rs) keeps its fixed catalog and refuses sign-in.
Neither test needs a login or an unlocked keychain.

The normal daemon contacts the live API, and downloads real files into each applied download folder. Keep live checks separate.
Use a dedicated test profile and one sign-in at a time. Never pipe real credentials into a fixture.

- Build both programs, then run `putio-sync --profile PROFILE login` in a terminal. PROFILE is a private directory (mode `0700`).
  Enter the code at [put.io](https://app.put.io/link). Without `--profile`, Sync uses the
  [profile of your user](crates/putio-sync/src/service.rs).
  Every command except `status`, `problems`, `stop`, `logout` and `autostart` starts the `sync-daemon` next to `putio-sync`, or joins the running one.
  Its output is in `sync.log` in the profile. `stop` ends the daemon and holds until `start`.
  To watch a daemon in a terminal, run `sync-daemon PROFILE`. It keeps answering while Sync is stopped.
- The [start at login](crates/putio-sync/src/autostart.rs) registers with launchd or systemd.
  Its [test](crates/sync-lab/tests/login.rs) registers a service of its own for your user, so it does nothing without `SYNC_LAB_LOGIN`.
  Run it only in [CI](.github/workflows/login.yml) or on a disposable machine.
  After a restart, the daemon signs in with the saved credential from Keychain or Secret Service.
  It tries again by itself while the store is locked or put.io does not answer. `status` shows the reason.
  These tries never open a password dialog. Run `restore` to try at once. On Linux it allows the dialog.
  macOS lets only the build that saved the credential read it. Another build says so. Run `login` to replace it.
  After a sign-out or a refused credential, run `login`. While Sync is stopped, it signs in after `start`.
  `start` also ends the stop without a sign-in. Then follow the reason in `status`.
  A sign-out holds after a restart, even when the store was closed. `login` or `restore` ends it.
  If a link expires or polling fails, start a fresh `login` after any rate limit.
  A lost response can consume the code.
- For headless use, pipe a single API token from a secret manager to `sync-daemon PROFILE --token-stdin`.
  Close the input. Only that daemon process uses the token. Never pass it as an argument.
  The daemon never saves this token or falls back to a saved sign-in.
  `logout` ends the piped session and removes the profile's saved sign-in, even for a different account.
  If the keyring is unavailable, Sync reports the failure and blocks automatic sign-in after a restart.
  Malformed input stops startup before any request. A refused token leaves the daemon signed out.
  Check `status` before restarting with a credential. Without an answer from put.io, the daemon tries again.
  After validation, `status` and `logout` work during the initial folder scan.
  If the scan fails, folders stay paused. Run `folders` to retry after the server wait.
- Use `folders` to list the root. `folders list ACCOUNT PARENT` opens a folder.
  Follow `Next page` for more results. Preview and confirmation each verify the account, ancestry and selected trees.
  Incomplete listings cannot authorize changes.
- Download folders get a full check on connection and every two hours while change notifications work.
  Without notifications, Sync checks every 15 minutes. It still compares local files every 15 minutes while connected.
  If a listing fails, periodic comparisons wait for a successful listing because they can move local files.
- Run `putio-sync --profile PROFILE plan ACCOUNT NAME` to preview a configured pair.
  Each request polls both trees. The daemon reports a conflict when it cannot verify matching content.
  An incomplete scan returns an error without a partial plan. The command cannot apply changes.
  Long previews and plans show a total and one page. Run `Next page` to continue the same list.
  Run `cargo test --frozen -p sync-core --test planner` for the [Go comparison](testing/legacy)
  and `cargo test --frozen -p sync-daemon plan_polls_both_trees` for the isolated CLI replay.
- Use `logout` before switching accounts. It ends local access and clears the saved credential for this profile.
  If removal fails, unlock the vault and repeat `logout`. Remote revocation is separate.

## Run the shipped daemon offline

Run `cargo test --frozen -p sync-lab` on Linux or macOS. The [lab daemon](crates/sync-lab/src/bin/lab-daemon.rs)
runs the same library as `sync-daemon`. Offline, it replaces [two things](crates/sync-lab/src/host.rs):

- Every hostname resolves to loopback, and only the lab certificate is trusted.
- Credentials go to a file in the run's temporary directory.

It downloads only when a test sets a schedule. The shipped daemon always has one.

[`Cloud`](crates/sync-lab/src/cloud.rs) is a stateful put.io stand-in built from the SDK contracts.
A passing run cannot show that live put.io matches it.
To check a new assertion, break the code it covers and confirm that it fails.
Run `cargo test --frozen -p sync-lab --test crash -- --ignored --nocapture` to kill the daemon 2,000 times during updates. It takes about four minutes.

The [Linux drives workflow](.github/workflows/linux-drives.yml) swaps ext4, Btrfs and XFS images under a stopped daemon.
The [drive tests](crates/sync-lab/tests/drives.rs) use `sudo -n` to manage mounts, loop devices and file permissions.
To reproduce them, use a disposable Linux runner already set up for those operations with `btrfs-progs`, `e2fsprogs` and `xfsprogs` installed.
Run `cargo test --frozen -p sync-lab --test drives -- --ignored --test-threads 1`.

## Check downloads with a real account

Linux and macOS only. This changes files on the account of the token. Use a test account, and get its owner's approval first.
Pipe one API token from a secret manager. Never put it in an argument.

```sh
YOUR_SECRET_COMMAND | cargo xtask lab live --change-files-on-this-account
```

The [run](crates/sync-lab/src/live.rs) creates one folder with a unique name in the root folder and uploads four files (28 MiB) into it.
It kills the daemon in one download, stops Sync in another, and requires that both resume and that every SHA-256 matches.
Then it uploads a new version over the smallest file. It requires that the local file gets the new bytes, without a second copy or a second download of the other files.
It says if put.io gave the new version another ID. Right before the overwrite, the rename and the move, it checks that the root folder and the run's folder hold exactly the expected items.
Then it renames the first file on put.io, and moves it into a new folder inside the run's folder. Each time it requires that Sync moves the same local file and downloads nothing.
Then it changes nothing for three minutes and checks that the daemon is still running.
It uploads the fourth file and requires that Sync gets it without a command, within two minutes.
It reports when it first saw bytes of that file and when the file appeared at its final path.
If it missed the private copy, arrival gives only an upper bound on when the download started.
For a slow arrival, set `SYNC_LAB_TIMELINE=1` on the lab command during an approved run.
Daemon times are millisecond ranges relative to the end of the last upload. The snapshot round trip bounds the uncertainty. Negative times include the quiet period.
`WaitMs` is the scheduled wait. `Download` counts authenticated attempts and excludes redirects.
`Full 1 [...]` marks a full scan and lists the reasons observed together. `UnplacedId` means an ID-only message could not be placed; `UnplacedParent` means a named folder could not be placed. `Broad` means the message did not safely identify a change.
`NoSource` means there was no previous pair listing. `Due` includes scheduled and requested checks. `Retry` means a previous check failed. `Connected` and `Reconnected` mark the first and later openings of this listener.
After `Targeted`, `MissingCompanion` means the listing did not confirm every new file. `UnsafeReplacement`, `OutsidePair` and `MissingFolder` also require a full scan. Reasons identify neither the files nor the order of messages.
`Deferred` means publication had to wait. `Installed` marks the file in place. `CommitReturned` marks a successful return from the commit, which can come after the snapshot.
The lab keeps up to 128 events. `lost` counts omissions since this daemon started, including before the quiet period.
It reports disconnects in the daemon log through the file's arrival. A reconnect can also trigger a check.
It ends the daemon before deleting that file by ID. First it checks that the root still holds the exact run folder
and that the file in it still matches by name, ID and type. An ambiguous name stops the delete.
It reports what put.io answers for the deleted ID and, if the overwrite changed the ID, for the old one.
At the end it deletes that folder, which can stay in the Trash, like the replaced file and the deleted one. It sends each change once. After a lost reply it looks for the unique name.
Everything on this computer is in a private temporary directory. The run does not use your Sync profile or credential store.

Exit `0` means that it passed and cleaned up. Exit `1` means that a check or the cleanup failed, and keeps the run directory.
Exit `3` means that it did not run and changed nothing on put.io.

Ctrl-C and SIGTERM end the run early and still clean up, within seven minutes. A second one skips the cleanup. If the folder is still on put.io, finish the cleanup with the command below.
After a skipped cleanup, look in the root folder too: put.io can still save the last upload there.

```sh
YOUR_SECRET_COMMAND | cargo xtask lab live --change-files-on-this-account --clean RUN-DIRECTORY
```

`cargo test --frozen -p sync-lab --test live` runs the same steps against the stand-in, with the failures that the check must catch.

## Hunt for bugs

Linux and macOS only. Install the [Tear pinned in .tear-version](./.tear-version) first.
A hunt runs generated edits, faults and restarts against the shipped daemon and a local put.io stand-in.

```sh
cargo xtask lab hunt --runs 1000
cargo xtask lab replay TOKEN --twice
cargo xtask lab hunt downloads --runs 100
cargo xtask lab replay downloads TOKEN
```

The first hunt checks plans and settings. The second lets the daemon download into a download-only folder. It takes one to five seconds for each run, and is slower on macOS.

A hunt prints its seed. A failure prints a replay token for the same revision.
A download run also depends on timing, so replay a token several times before you trust a pass. Add `--no-shrink` to stop at the first failure at once.
Exit `1` means it found a failure, or ran too few times to reach every case. Use at least 100 runs. Exit `3` means it could not run.

## Check that the lab still finds bugs

Linux and macOS only. Install Tear as above.

```sh
cargo xtask lab check
```

It plants each [known bug](xtask/src/lab/planted.rs) in a scratch copy. The named check must fail, and must pass without the bug.
Add part of a name to try one bug. To repeat a [full-run job](.github/workflows/full.yml) on Linux, pass the fraction from its name: `bugs (1/12)` takes `--shard 1/12`.
Exit `1` means a bug got through, or a check failed without a bug. Exit `3` means it could not run, or a bug no longer fits the sources.
When you add a promise or a check, add a bug that breaks it.

To check only a change, use its merge checkout and the first parent as the base. Include the entire change, not just the last commit. Stage new files first.

```sh
cargo xtask lab matrix HEAD^1
cargo xtask lab check --since HEAD^1
```

`matrix` prints each shard name and whether it needs Tear. Append `--shard I/N` to the second command to repeat one part.
The [selector](xtask/src/lab/planted/affected.rs) checks changes to bug definitions, files they break and suites that catch them. Changes to the hunt host select both hunts. Shared inputs such as the lockfile or the lab runner require the full list.
This selection can miss indirect effects. CI checks planted bugs only in the [full checks](.github/workflows/full.yml), which check every bug.
Investigate a failure or missing result on [#218](https://github.com/putdotio/putio-sync-next/issues/218). A skipped, cancelled or missing run cannot qualify a release.

## Count the work

x86-64 Linux only. Install `strace` first.

```sh
cargo xtask lab bench
cargo xtask lab bench --accept
```

It counts put.io requests, disk syncs, file opens and allocations for each step, in a release build.
It does not count bytes, time, file writes outside the database or memory that SQLite allocates.
It skips one file that the C library opens at random moments, `/proc/sys/vm/overcommit_memory`.
Exit `1` means a count differs from the [budget](crates/sync-lab/budget.json), up or down, or two runs disagree.
Use `--accept` only for an intended change, and explain it in the PR. Exit `3` means it could not run.

## Compare speed and memory

x86-64 Linux only, on a machine without other work. It takes about eight minutes.

```sh
cargo xtask lab time origin/main
```

It builds the daemon at that revision with the current toolchain, then runs it and the current one in turns.
Exit `1` means that scan time, CPU or peak memory was worse in at least 18 of 20 rounds, and more than 3% worse in the median.
It keeps the fastest scan of each process, so it can miss a scan that is only sometimes slow.
Exit `3` means it could not run. If dependencies are missing, run `cargo fetch --locked` at that revision.

## Replay an interrupted filename change

Use a clean checkout on Windows (NTFS), Linux or macOS. Remove `PUTIO_*`,
`AUTHORIZATION`, `OAUTH_TOKEN` and `ACCESS_TOKEN` from the environment.
Choose a new bundle path outside the checkout. Replay at the same revision.

```sh
cargo xtask scenario rename-recovery --seed 42 --bundle ../rename.json --json
cargo xtask replay ../rename.json --scenario rename-recovery --json
```

The [fixture](xtask/src/scenario/rename.rs) reopens the filename map after a rename.
It must reject a different file with identical bytes. Windows also checks a denied rename
while another handle blocks deletion. This scenario runs without the daemon or IPC.

## Replay shared settings

Use Linux or macOS with a pseudo-terminal, loopback and a temporary filesystem
that supports atomic file exchange. Other platforms fail this part of `verify`.
Remove `PUTIO_*`, `AUTHORIZATION`, `OAUTH_TOKEN` and `ACCESS_TOKEN` from the environment first.
Keep `git`, `stty` and the system SHA-256 tool on `PATH`.
Linux also needs `findmnt` from `util-linux` to identify the scratch filesystem.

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
Keep both copies until you choose which one to install as `config.toml`, then move `config.pending` aside. Until then the daemon uses the old settings.

### Replay a bundle in another checkout

Start from a clean commit. Keep evidence outside the checkout.

```sh
evidence="$(mktemp -d)"
cargo xtask scenario shared-state --seed 42 --drop-persistence --json --bundle "$evidence/first.json"
```

Copy `first.json` to the other machine. Check out `input.revision` and repeat locked setup.
Use the path to the copied file:

```sh
cargo xtask replay "$evidence/first.json" --json --bundle "$evidence/replay.json"
```

Both commands must exit `1` with `lost_both: true`. A different failure needs investigation.
Use a new filename in an existing, writable directory for every retry.
The runner checks the destination before building and refuses to overwrite prior evidence.
If saving fails after execution, the command exits `1` and prints the sanitized JSON report even without `--json`.
Save that output under a new name to retain the first failure.
The [versioned contract](crates/sync-testkit/src/runner.rs) pins the scenario, fixture, fault schedule, expected result and budget.
Version 2 requires Unix socket IPC. Replay version 1 bundles with the original checkout at `input.revision`.
Replay rebuilds local executables. Compare each run's SHA-256 values separately because debug builds include checkout paths.
Review the allowlisted observations before sharing. Keep raw diagnostics private.

Use `cargo xtask doctor --json` from the checkout root to check the runner.
On Linux or macOS, if `unix_socket` is false, set `TMPDIR` to a filesystem that permits Unix sockets.
The probe binds and connects to `./owner.sock` inside a private directory.
A detected desktop session cannot establish isolated input coverage.
`cargo xtask scenario shared-state --require interactive_desktop --json` must report `blocked`.
The same applies to `volume_mount` and `installed_client`.

### Windows runner

On Windows, `cargo xtask doctor --json` reports the runner as `blocked` and exits `1`.
`cargo xtask scenario shared-state --seed 42 --json` exits `3` with the same blocker.
`cargo xtask replay FILE --json` exits `3` before reading or writing a bundle.
Run shared-state on Linux or macOS until Windows clients and IPC are available.
With the workspace prerequisites installed, `verify` runs the other gates and fails at `sync-scenario`.

The [Windows probe](crates/sync-testkit/src/runner/windows.rs) checks the temporary volume and loopback.
`null` means unknown or untested. `false` means a check failed or the runner lacks that capability.
The [hosted job](.github/workflows/filenames.yml) opts into [stricter checks](xtask/tests/windows.rs) on NTFS with at least 2 GiB free:

- `file_symlink`: create and read a file link. This needs Developer Mode or symlink privileges.
- `directory_junction`: read through a junction, remove it and verify that the target file survives.
- `rename_sharing`: confirm a reader can block a rename, then allow it with delete sharing. Check the bytes both times.
- `cleanup`: remove the probe directory and confirm it is gone.

### Disposable Ubuntu

The optional [Lima guest](testing/environments/ubuntu.yaml) needs Apple silicon, the
`minimumLimaVersion` in [its template](testing/environments/ubuntu.yaml), network access for
setup, and 20 GiB free for the disk and image cache. Use a short, private temporary directory.

```sh
scratch="$(mktemp -d /tmp/sync.XXXXXX)"
TMPDIR="$scratch" cargo xtask ubuntu
rmdir "$scratch"
```

The [driver](crates/sync-testkit/src/ubuntu.rs) sends a Git archive of `HEAD` over SSH.
It creates a fresh Lima home without host mounts or agent forwarding.
[Setup](testing/environments/ubuntu.sh) installs build tools inside the guest.
[Offline verification](testing/environments/offline.sh) runs with only loopback networking.
Keep the guardian running if you interrupt the runner. It deletes only its own guest.
If deletion fails, use the reported directory's `l` subdirectory as `LIMA_HOME` for manual inspection.

### Fixture substitutions

The [loopback service](crates/sync-testkit/src/api.rs) implements the subset below.
Use the SDK schemas for full response validation.

| Probe | What the fixture substitutes |
|---|---|
| [OAuth](https://github.com/putdotio/putio-sdk-typescript/blob/63723cf3c2119367078b27d83aa98c21fcdfeadf/src/domains/auth.ts) | A single-use synthetic code replaces browser consent. The form omits client credentials and the redirect URI. Validation uses the [Go SDK](https://github.com/putdotio/go-putio/blob/v1.7.0/client.go) bearer header to keep tokens out of URLs. |
| [Files](https://github.com/putdotio/putio-sdk-typescript/blob/63723cf3c2119367078b27d83aa98c21fcdfeadf/src/domains/files.ts) and [transfers](https://github.com/putdotio/putio-sdk-typescript/blob/63723cf3c2119367078b27d83aa98c21fcdfeadf/src/domains/transfers.ts) | One page with abbreviated file and transfer objects. The Go walker reads the directory and file fields. Media, timestamps and transfer statistics are omitted. |
| [Range](https://github.com/putdotio/go-putio/blob/v1.7.0/files.go) | `/media/2` serves eight seed bytes with open-ended ranges. It replaces URL discovery, redirects and media authorization with a local bearer check. |
| [TUS](https://github.com/putdotio/go-putio/blob/v1.7.0/upload.go) | `/tus` and `/tus/1` replace the upload host and `/files/`. The probe requires `Tus-Resumable: 1.0.0`, uses a relative location and fixed lengths, and omits upload metadata and final file ID and CRC headers. |
