---
name: verify-drive-replacement
description: Verify the APFS drive swap journey and model after changes to folder binding, volume identity, planner scans, destination staging, automatic reconnect, daemon restart or the hosted APFS fixture.
---

# Verify drive replacement

Sync must refuse a replacement drive even when its folder and marker look identical.
Accepting it can expose another volume's files for upload.

synced-at: `0a3d8bb65640e26695ebdca95b7f3aadaa56aea0`

[Hosted macOS replay, attempt 1](https://github.com/putdotio/putio-sync-next/actions/runs/51002552800):
both controls exited 101 for the expected reasons. The candidate rejected the copied marker after restart.
Both images reported attachment order. The nested volume blocked planning without writes. Planning succeeded after detach.
The [interrupted download](https://github.com/putdotio/putio-sync-next/issues/19#issuecomment-7916678226) resumed at byte three and kept the staged inode.
The [automatic reconnect](features/drive.md#automatic-reconnect) completed the original request and left the replacement unchanged.
The [competing download](https://github.com/putdotio/putio-sync-next/issues/10#issuecomment-7925994218) stayed blocked.
Rollback restored the previous bytes and inode only after the original drive returned.
The next download completed. Restart preserved the tree and cursor.
The probe detected its open file and confirmed release. All three cases released the profile, detached the images and removed scratch.

## Run

Use [everystate 0.4.13](https://github.com/mattzcarey/everystate/releases/tag/v0.4.13) on `PATH`.
Check `everystate -version` and the release asset digest. From this skill's `model/` directory, run red first:

```sh
everystate -json -config Broken.cfg Drive.tla
```

Require exit 12, `OriginalOnly`, and an accepted replacement after `Swap`, `Swap`, `Open`, `CheckIdentity`, `CheckMarker`.
Then check [Drive.cfg](model/Drive.cfg):

```sh
everystate -json Drive.tla
```

Require exit 0, `status: ok` and an empty queue. [Linux x86-64 replay](https://github.com/putdotio/putio-sync-next/issues/10#issuecomment-7942199303): 63 distinct states.
Exit 13 indicates a liveness violation. Any unexpected exit or property fails verification.

For planning, staging or reconnect changes, run [folder loss and planning](features/drive.md#folder-loss-and-planning).
Trace a missing root through [Root::inspect](../../../crates/sync-core/src/folders/local.rs).
Trace a missing parent through both the [focused scan](../../../crates/sync-core/src/folders/plan.rs)
and [destination open](../../../crates/sync-core/src/profile/operation/removals.rs).
Check that [DownloadWakeups](../../../crates/sync-daemon/src/service/recovery.rs) schedules a retry even if the path already returned.

## Hosted macOS

From the checkout root, use the [drive journey](features/drive.md) on a clean, reviewed main revision.
Confirm `git merge-base --is-ancestor HEAD origin/main`. Record `git rev-parse HEAD`.
Launch the [workflow](../../../.github/workflows/apfs.yml) with:

```sh
gh workflow run apfs.yml -R putdotio/putio-sync-next --ref main -f revision="$(git rev-parse HEAD)"
```

Set `RUN` to the returned run ID. Check `gh run view "$RUN" --json headSha,event,jobs,url`.
`headSha` identifies the dispatch branch. Require `APFS revision=` in the log to match the requested SHA.
Use `gh run watch "$RUN" --exit-status` and keep the run URL and attempt number.
Set `PROOF` to a private directory outside the checkout. Save `gh run view "$RUN" --log > "$PROOF/apfs-$RUN.log"`, including failures.
Never attach images on a developer machine.

## Covers and limits

[Drive.tla](model/Drive.tla) starts with one saved original, a matching inode and copied marker.
`Swap` changes the path. `Open` captures the handle used by [Root::inspect](../../../crates/sync-core/src/folders/local.rs).
`CheckIdentity` compares the saved identity, including the volume UUID. `CheckMarker` assumes both markers match.
`InspectAgain` follows the three inspections in [Settings::poll](../../../crates/sync-core/src/folders/plan.rs).
`Restart` discards the inspection and assumes the binding survived. The journey checks that assumption.
The invariant covers accepted handles. It assumes durable bindings and excludes descendant traversal, baselines and publication.
A later path change still requires validation before a write.
The [interrupted download](features/drive.md#interrupted-download) and [automatic reconnect](features/drive.md#automatic-reconnect) use loopback media.
The model ends at handle acceptance. Both fixture replays check the reconnect deadline and staged inode.
Only the hosted replay checks them across volumes.
The [first download](features/drive.md#first-download) uses a synthetic replica.
Exact clones, physical unplug, live transfers and power loss remain untested.
Installed and live checks require a disposable machine, approved test account and deployed candidate.

## On red

Keep the base branch's check. Report the first wrong transition, error, revision and affected files.
Preserve logs. Never retry a busy detach or force an eject to get green.
The [recurring busy detach](https://github.com/putdotio/putio-sync-next/issues/10#issuecomment-7892602496) has no confirmed cause.
For [image cleanup](../../../crates/sync-daemon/tests/apfs/images.rs), distinguish `stage=unmount` from `stage=eject`.
The fixture consumes the claim once. Require unique ownership before unmount and again before eject.
On `first-device-not-whole`, keep `attach_order` and `info_attach_indices` when available.
The indices are zero-based attachment positions in inventory order. Never select a different device from that order.
Leave unclaimed images to the disposable runner. Keep device names and raw property lists out of reports.

Record the native failure, `visible_holders` or probe error, and any mount or image state.
The overwrite case also reports `profile_released`. Restart probes run before detach and again on failure.
The [probe](../../../crates/sync-daemon/tests/apfs/busy.rs) can miss other users' processes, event-only handles and short-lived holders.
An empty set cannot rule them out. A released profile lock says nothing about other processes.

## Upkeep

Run `sync-verify-skill` in Update mode when covered code changes.
Advance `synced-at` only after fresh red and green evidence. Ship check changes separately.
