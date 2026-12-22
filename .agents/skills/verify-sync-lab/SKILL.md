---
name: verify-sync-lab
description: Verify scanning, plans, settings previews, folder checks, Stop and daemon speed with the shipped daemon in the offline lab. Use after changes to the catalog, planner, folder binding, preview or apply, daemon commands, put.io listing, or the lab itself.
---

# Verify the daemon in the lab

The lab runs the shipped daemon code against a local put.io stand-in.
[#218](https://github.com/putdotio/putio-sync-next/issues/218) owns the promises. Commands, tools and exit codes are in
[CONTRIBUTING](../../../CONTRIBUTING.md#run-the-shipped-daemon-offline).

synced-at: `329f843341938535ce5d1f906489e79ef7cb927f`

At that revision, macOS caught 17 of 17 planted bugs and passed 1,000 hunt runs with seed 2181.
[Linux CI](https://github.com/putdotio/putio-sync-next/actions/runs/51170610968) caught the same bugs and stayed within budget.
The last 5,000-run Linux hunt ran on [#231](https://github.com/putdotio/putio-sync-next/pull/231), before its final commit.
[Timing](https://github.com/putdotio/putio-sync-next/pull/233) failed on a planted slowdown and a planted leak.

## Run

From a clean checkout root, in this order:

| Change | Command | Pass |
| --- | --- | --- |
| Any covered file | `cargo test --frozen -p sync-lab` | every test passes |
| Any covered file | `cargo xtask lab check` | exit 0, every planted bug caught |
| Scan, planner, folder checks, preview or apply | `cargo xtask lab hunt --runs 1000` | exit 0, every coverage line met |
| Requests, storage, startup, idle work | `cargo xtask lab bench` | exit 0, `Within budget.` |
| Hot loops, buffers, concurrency | `cargo xtask lab time origin/main` | exit 0 |

Before you merge a change to scanning or planning, hunt with 5,000 runs on Linux.
Its file names differ from macOS in letter case and Unicode form.
CI runs the first, second and fourth rows. Run the hunt and the timing yourself.

## Red

`lab check` is the red proof. It first requires each check to pass, then plants each
[bug](../../../xtask/src/lab/planted.rs) and requires the check it names to fail.
For a new promise or check, add a bug that breaks the shipped code, and see it caught.
A `MISSED` line names the check that failed instead. Correct the name only if that check guards the same promise.
For the counts, plant one extra request, disk sync or allocation per item. Require exit 1 and only the matching counts.
Use `std::hint::black_box` on a planted allocation, or the compiler removes it.

## Covers

- [Catalog scan](../../../crates/sync-daemon/src/service/auth/catalog.rs), [listing](../../../crates/putio-sdk/src/files.rs) and rate limits.
- [Planner](../../../crates/sync-core/src/planner.rs) and [folder plan](../../../crates/sync-core/src/folders/plan.rs).
- [Folder identity and marker](../../../crates/sync-core/src/folders/local.rs).
- Preview and apply in [Profile](../../../crates/sync-core/src/profile.rs) and [pages](../../../crates/sync-daemon/src/service/folders.rs).
- Status, Stop, queued commands, sign-in and restart in the [service](../../../crates/sync-daemon/src/service.rs).

The [expected plan](../../../crates/sync-lab/src/bin/lab-host/expected.rs) is worked out without daemon code.
Keep it that way. A shared helper would share its bugs.

## Limits

| Boundary | Here |
| --- | --- |
| Local IPC, storage, folders, TLS, scan and plan | exercised |
| put.io | [stand-in](../../../crates/sync-lab/src/cloud.rs) built from the SDK contracts |
| DNS, certificates, system credential store | [replaced](../../../crates/sync-lab/src/host.rs) |
| Request limit window | two seconds instead of one minute |
| Downloads and uploads | the daemon refuses them until #19 and #20. The [transfer tests](../../../crates/sync-lab/tests/transfers.rs) check only the stand-in and the SDK |
| Edits or a kill in the middle of a scan | untested by the hunt |
| A second real volume | use `verify-drive-replacement` |
| Keychain and Secret Service | use `verify-native-vault` |
| Windows, power loss, live put.io | untested |

A pass says nothing about live put.io. That needs an approved check with a test account.
The hunt uses few items and eight names. `lab time` misses a slowdown of 3% or less.

## On red

Keep the replay token and seed, then replay at the same revision with `cargo xtask lab replay TOKEN --twice`.
Report the failed check, the shrunk steps and the harm. Judge the change with the base branch's lab.
A count that differs between two unchanged runs is a race in the lab or the daemon. Find it before you widen a margin.
Use `--accept` only when the extra work is intended, and say why in the PR.

## Upkeep

Run `sync-verify-skill` in Update mode when covered code changes.
Advance `synced-at` only after fresh red and green evidence. Ship check changes separately.
