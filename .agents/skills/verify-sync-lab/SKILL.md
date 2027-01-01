---
name: verify-sync-lab
description: Verify scanning, plans, settings previews, folder checks, Stop and daemon speed with the shipped daemon in the offline lab. Use after changes to the catalog, planner, folder binding, preview or apply, daemon commands, put.io listing, or the lab itself.
---

# Verify the daemon in the lab

The lab runs the shipped daemon code against a local put.io stand-in.
[#218](https://github.com/putdotio/putio-sync-next/issues/218) owns the promises. Commands, tools and exit codes are in
[CONTRIBUTING](../../../CONTRIBUTING.md#run-the-shipped-daemon-offline).

synced-at: `329f843341938535ce5d1f906489e79ef7cb927f`

At that revision, a local macOS run caught 17 of 17 planted bugs and passed 1,000 hunt runs with seed 2181.
[Linux CI](https://github.com/putdotio/putio-sync-next/actions/runs/51170610968) caught the same bugs and stayed within budget.
The last 5,000-run Linux hunt, also a local observation, ran on [#231](https://github.com/putdotio/putio-sync-next/pull/231), before its final commit.
[Timing](https://github.com/putdotio/putio-sync-next/pull/233) failed on a planted slowdown and a planted leak.

## Run

From the checkout root, with your change in place. Run `cargo fetch --locked` first.

| Change | Command | Pass |
| --- | --- | --- |
| Any covered file | `cargo test --frozen -p sync-lab` | every test passes |
| Any covered file | `cargo xtask lab check` | exit 0, every planted bug caught |
| Planner, folder plan or reading existing files | `cargo test --frozen -p sync-core --test planner --test folders` | every test passes |
| Scan, planner, folder checks, preview or apply | `cargo xtask lab hunt --runs 1000` | exit 0, every coverage line met |
| Downloads, local edits, Stop or restarts | `cargo xtask lab hunt downloads --runs 1000 --no-shrink` | exit 0, every coverage line met |
| Scan, planner, requests, storage, startup, idle work | `cargo xtask lab bench` | exit 0, `Within budget.` |
| Hot loops, buffers, concurrency | `cargo xtask lab time origin/main` | exit 0 |

Exit 1 is a failed check. Exit 3 means the command could not run, so it proves nothing.
`check` and `hunt` need the Tear version pinned in [.tear-version](../../../.tear-version). `bench` and `time` need x86-64 Linux. `bench` also needs `strace` and no `TMPDIR`.
Run `time` on a quiet machine. Compare with the merge base if your branch is behind.

Before you merge a change to scanning or planning, hunt with 5,000 runs on Linux.
Its file names differ from macOS in letter case and Unicode form.
The manual [full checks](../../../.github/workflows/full.yml) run everything except the hunt and the timing, on Linux; they must pass on the exact commit before anything ships, and a future release workflow must call them itself. Pull requests run only the quick lab suites. Starting the full checks earlier is optional and is not a merge rule. Run the first two rows on macOS yourself.

## Red

`lab check` is the red proof. It first requires each check to pass, then plants each
[bug](../../../xtask/src/lab/planted.rs) and requires the check it names to fail.
For a new promise or check, add a bug that breaks the shipped code, and see it caught.
A `MISSED` line names the check that should have failed. The lines below it show what happened.
Change the expected check only if the one that failed guards the same promise.
For the counts, plant one extra request, disk sync or allocation per item in a scratch worktree.
Require exit 1 and the matching count in the output. Discard the worktree.
Use `std::hint::black_box` on a planted allocation, or the compiler removes it.

## Covers

- [Catalog scan](../../../crates/sync-daemon/src/service/auth/catalog.rs), [listing](../../../crates/putio-sdk/src/files.rs) and [rate limits](../../../crates/sync-daemon/src/service/auth/transport.rs).
- [Planner](../../../crates/sync-core/src/planner.rs) and [folder plan](../../../crates/sync-core/src/folders/plan.rs).
- [Background reading](../../../crates/sync-core/src/profile/reads.rs) of existing files, and what a restart keeps.
- [Folder identity and marker](../../../crates/sync-core/src/folders/local.rs).
- Preview [contents](../../../crates/sync-core/src/folders/mod.rs), and apply in [Profile](../../../crates/sync-core/src/profile.rs) and [pages](../../../crates/sync-daemon/src/service/folders.rs).
- Status, Stop, queued commands and restart in the [service](../../../crates/sync-daemon/src/service.rs), and [sign-in](../../../crates/sync-daemon/src/service/auth/mod.rs).

The [expected plan](../../../crates/sync-lab/src/bin/lab-host/expected.rs) and the [expected folder](../../../crates/sync-lab/src/bin/lab-host/settled.rs) are worked out without daemon code.
Keep them that way. A shared helper would share its bugs.

## Limits

| Boundary | Here |
| --- | --- |
| Local IPC, storage, folders, TLS, scan and plan | exercised |
| `putio-sync` CLI and TUI | not run. Use the `shared-state` scenario |
| Folders that synced before: saved baselines, renames, missing files | not reached. Use the `sync-core` tests |
| put.io | [stand-in](../../../crates/sync-lab/src/cloud.rs) built from the SDK contracts |
| DNS, certificates, system credential store | [replaced](../../../crates/sync-lab/src/host.rs) |
| Request limit window | two seconds instead of one minute |
| Uploads | the daemon refuses them until [#20](https://github.com/putdotio/putio-sync-next/issues/20). Cancel waits for a later step of [#19](https://github.com/putdotio/putio-sync-next/issues/19). The [transfer tests](../../../crates/sync-lab/tests/transfers.rs) check only the stand-in and the SDK |
| Edits or a kill in the middle of a scan | untested. The tests cover only Stop, logout and a lost client |
| A second real volume | use `verify-drive-replacement` |
| Keychain and Secret Service | use `verify-native-vault` |
| Windows, power loss, live put.io | untested |

A pass says nothing about live put.io. That needs `verify-sync-live` with a test account.
The plan hunt uses one folder pair, few items and eight names. It never sends Stop, links a device, hits a rate limit or sets exclusions.
The download hunt uses one download-only pair, three folders and three names. It never renames or moves anything, and it runs no uploads.
While the daemon runs, it deletes a file only after Sync saved that it arrived. After a kill it also deletes files that Sync may not have saved yet. Only such a version may come back, which is an accepted limit of [#19](https://github.com/putdotio/putio-sync-next/issues/19).
It misses a delay that ends by itself within 29 seconds while the daemon still sends requests, and a download that starts and ends within milliseconds after Stop.
`lab time` misses a slowdown of 3% or less, and a scan that is only sometimes slow.

## On red

Keep the replay token and seed, then replay at the same revision with `cargo xtask lab replay TOKEN --twice`.
Report the failed check, the shrunk steps and the harm. Judge the change with the base branch's lab.
A count that differs between two unchanged runs is a race in the lab or the daemon. Find it before you widen a margin.
Use `--accept` only when the extra work is intended, and say why in the PR.

## Upkeep

Run `sync-verify-skill` in Update mode when covered code changes.
Advance `synced-at` only after fresh red and green evidence. Ship check changes separately, with two exceptions:

- Your edit changes the text that a planted bug replaces. Update that bug in the same PR, keep the same break, and see it caught.
- The change has an intended cost. Ship the new budget with the code that causes it.
