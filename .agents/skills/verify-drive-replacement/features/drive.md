# Preview a reconnected folder

The CLI route is `putio-sync --profile PROFILE plan ACCOUNT NAME`.
The [APFS test](../../../../crates/sync-daemon/tests/apfs.rs) enters through `sync-client` IPC.
It substitutes a loopback catalog for the live account and bypasses argument parsing.

1. Check the workflow revision, pinned [Rust toolchain](../../../../rust-toolchain.toml) and SHA-256 logs for `sync-daemon` and `apfs`.
   Require the terminal authentication, recovery and core checks to pass.
   Require a fresh scratch profile, two distinct image UUIDs, account 7, `films` and `music`.
   Each run owns its images, local socket and loopback fixture. Never share a profile or mount.
   After `APFS case=candidate start`, require `attach_order=` for both `APFS attach=original` and `APFS attach=other`.
   Each [claim](../../../../crates/sync-daemon/tests/apfs/images.rs) must start with a whole disk (`whole`, `guid` or `container`).
   The fixture requests `-layout NONE`. APFS can add entries. Record their order without assuming a fixed count.
2. `start` waits for `Command::Snapshot`. [Socket readiness](../../../../crates/sync-daemon/tests/apfs/events.rs) must skip closed or reused descriptors and reject a bound socket until it listens.
   Check that the original `films` plan repeats.
   Compare the tree, marker and full contents of `config.toml` and `sync.db` around each `pair_plan` call.
   Check `runtime.sqlite` through the operation outcome and cursor during recovery.
3. In `drive_replacement_boundary` → [driver::run](../../../../crates/sync-daemon/tests/apfs/driver.rs) → `scenario`, disconnect the original.
   Reject a stale apply and a replacement with a different inode. Return the renumbered original.
   On the read-only mount, require `Restore write access`. Check status, plan, resume and preview.
4. Require `APFS nested marker=parked` in both `nested` and `candidate`.
   Removing only the device guard must fail with `Music plan crossed a nested volume`.
   The candidate asserts `Select nested volumes separately.` internally. Require `APFS verified=nested-volume plan=rejected writes=none rescan=passed`.
   Here `rescan` repeats `Plan` after detach. Check the restored marker bytes.
5. Reject missing and symlink markers. Require `APFS verified=lost-marker replacement=rejected marker=absent`.
   Record `APFS restart before-detach visible_holders=` even when empty.
   Reject the replacement with matching device number, inode and copied marker before and after restart.
   Reject preview, resume and planning; preserve the replacement tree.
6. Return the original under a different device number. Resume and require the same plan.
   Legacy pairs without saved volume UUIDs must stay unavailable until confirmed removal and addition.
   Require `APFS verified=legacy-bindings removal-and-addition=confirmed`.
7. Require both controls to exit 101 with `oracle=passed`. The overwrite control must report `no-clobber: replacement bytes changed`.
   Require `APFS recovery=complete loopback_validations=6`, [Range recovery](#interrupted-download), [automatic reconnect](#automatic-reconnect), the [first download](#first-download) and candidate exit 0.
   Require `APFS holder-control open=detected closed=released` for the harness's own file.
   Require `cleanup=passed images=detached profile=released scratch=removed` for `overwrite`, `nested` and `candidate`.
   [Cleanup](../../../../crates/sync-daemon/tests/apfs/driver.rs) must acquire each existing `owner.lock` in `profile` and `retry` before removing scratch.
   Require the job's final `apfs-complete` file check to pass.

Retain the hosted logs. A missing control, busy volume, unmatched revision or absent cleanup evidence blocks the claim.
The nested control tests traversal. The [original collision](https://github.com/putdotio/putio-sync-next/actions/runs/50655650503) separately demonstrates the harm of losing volume identity.

## Interrupted download

In the candidate section of the log, check [download::run](../../../../crates/sync-daemon/tests/apfs/download.rs) in order:

1. Require `profile_volume=separate` and `staged=3 volume=destination`.
   The only stage must be in a private `0700` directory on the destination. The target must be absent.
2. Require `absent=unchanged replacement=unchanged`. Neither refusal may request media or change the receipt, runtime or replacement.
3. Require `prefix=verified offset=3` and `bytes=verified inode=preserved`.
   Verify leaves the target absent. Commit installs all eight bytes.
4. Require `APFS download=published ranges=0,3 replacement=unchanged restart=committed next_plan=empty`.
   Rescan must leave the cursor and replica unchanged. Require two ranges, two validations and no uploads.

Preparation, refusal and resume use `Profile` directly. The fixture injects a reset after receiving the loopback response.
Verify, commit, restart inspection, planning and final rescan use daemon IPC.

## Automatic reconnect

Between `APFS download=published` and `APFS first=committed`, require
`APFS automatic=committed replacement=unchanged ranges=0,3 inode=preserved` in the candidate log.
Check [automatic_return](../../../../crates/sync-daemon/tests/apfs/download.rs) against these fixture times in milliseconds:

1. Interrupt `RescanLocal` on loopback media. Save the allocated request, cursor and staged inode.
2. At `100000`, restart with the original absent. Mount the replacement and copy the marker into `Auto`.
   Advance to `130000`. Require an unchanged cursor at both checks and an unchanged `Auto` tree on the replacement.
3. Return the original. At `159900`, keep the snapshot calls so the daemon can recalculate its wait to 100 ms.
   Require the saved cursor and no target.
4. At `160000`, allow five seconds for the same request to commit without another rescan.
   Require `abcdefgh`, the staged inode, offsets `0,3` and no uploads.

The `retry` profile has its own daemon, controlled clock and loopback server.
Snapshot calls exercise IPC while the daemon checks deadlines. This replay does not measure idle wakeup latency.

## Folder loss and planning

Run the [recovery cases](../../../../crates/sync-daemon/tests/recovery/removals.rs) on Linux or macOS.
In a disposable checkout, apply one change at a time. Run the affected test and require the listed failure.
Restore each change before the next control.

| Change | Expected failure |
|---|---|
| In [root_was_missing](../../../../crates/sync-core/src/folders/local.rs), change `NotFound` to `AlreadyExists` | `Staged: timed out` |
| In [the focused scan](../../../../crates/sync-core/src/folders/plan.rs), replace `local::missing_parent(incomplete())` with `incomplete()` | `Staged: timed out` |
| In [Operation::destination](../../../../crates/sync-core/src/profile/operation/removals.rs), append `.map_err(\|e\| io::Error::from(e.kind()))` before `?` on `destination_parent` | `BeforeInstall: timed out` |
| In `nested_exclusion_preserves`, change `Extras/**` to `Elsewhere/**` | The excluded plan is nonempty |
| Remove `self.check_scratch(op)?` from [check_install](../../../../crates/sync-core/src/profile/operation/stage.rs) | One entry appears in the moved directory |

```sh
cargo test --frozen -p sync-daemon --features fixture --test recovery -- folder_lost_during_resume optional_sibling_hash verified_first_match nested_exclusion_preserves
cargo test --frozen -p sync-core --lib nested_install_requires
```

Restore the checkout and require four recovery tests and one core test to pass. All use synthetic content on one filesystem.

1. In `folder_lost_during_resume`, check both `Staged` and `BeforeInstall`. Recovery starts at `100000` ms.
   Lose the root at `120000`. Return it before `ResumeFailed` releases or after the destination check.
   For the invalid-clock case, restore the clock while the root is still absent.
   At both boundaries, also move only `Extras` and return it before releasing `ResumeFailed`.
2. At `149900`, require the original request to remain staged or ambiguous and the target absent.
   At `150000`, require `Staged` → `Committed` or `Ambiguous` → `Recovered` respectively.
   Check the original inode, expected bytes, offsets `0,3` and no uploads.
3. In `verified_first_match`, require an empty plan after restart and an unchanged cursor and inode.
   Changing the remote bytes must bring the conflict back. In `optional_sibling_hash`, require the original download
   to commit after restart while the sibling keeps its inode and bytes, whether its contents match or differ.
4. In `nested_exclusion_preserves`, require an empty plan while excluded. Removing the exclusion must expose
   one conflict that survives rescan and restart. Check both edits, local inode, unchanged cursor and zero uploads.
5. The [private staging test](../../../../crates/sync-core/src/profile/operation/stage/volume.rs) simulates different devices.
   At `BeforeInstall`, move `Extras` inside or outside the pair and substitute an empty directory.
   For first downloads and replacements, require both directories empty and the request still claimed after retry.
   Restore the original parent. Require `Recovered`, the staged inode and bytes, and the old bytes in any replacement backup.

The APFS image replay covers a missing drive at startup. It does not move a drive during installation or test matching across a swap.

## First download

After [automatic reconnect](#automatic-reconnect), require `APFS first=committed absent=blocked replacement=unchanged restart=unchanged next_plan=empty competing=blocked rollback=restored`.
Check [first_download](../../../../crates/sync-daemon/tests/apfs/download.rs) against these conditions:

1. Interrupt the refresh of ID 2 at `Installed`. Require `replaced` on disk and an ambiguous journal entry.
   Before unplugging, try a manual download of ID 4. Require the pending request ID in the error.
   Reject a new journal entry or cursor change.
2. Try rollback with the drive missing and again on the copied-marker replacement with the same folder inode.
   Both attempts must fail before any rollback transition. Require the same operation outcome and cursor.
   `RescanLocal` must refuse both drives and preserve the cursor, running state and settings revision.
   Compare the entire replacement tree.
3. Reconnect the original. Require `replaced` before rollback and the prior download's bytes and inode afterward.
   Rescan and require one new path, `Southbound.mkv`, containing `new film`. Check the original marker.
4. Restart and rescan. Require no operation, an unchanged cursor and tree, an empty plan and an unchanged replica.
   The four daemon starts must produce four validations and no uploads.

The refresh, competing request and rollback use `Profile` directly. The daemon reads ID 4 from `replica.json`.
The interrupted download and automatic reconnect each use their own loopback Range requests.
The one-volume replay substitutes directory renames and profile staging. It cannot establish cross-volume recovery.
The replay does not try a competing request on the replacement or interrupt rollback itself.
