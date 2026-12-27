# Replay a lost commit reply

Run the [offline setup](../../CONTRIBUTING.md#verify-a-clean-checkout) first.
Use a verified copy of [everystate 0.4.13](https://github.com/mattzcarey/everystate/releases/tag/v0.4.13).
The default workspace gate runs the
[process tests](../../crates/sync-daemon/tests/recovery.rs) without an external model checker.

From the checkout root on macOS, set `EVERYSTATE` to the executable.
Use private scratch storage outside `/Users` for the checker and trace.

```sh
scratch=$(mktemp -d /private/tmp/recovery.XXXXXX)
cp "$EVERYSTATE" "$scratch/everystate"
cp testing/recovery/*.tla testing/recovery/*.cfg "$scratch/"
cargo test --frozen -p sync-daemon --features fixture --test recovery trace::replay_volatile_receipt -- --exact --nocapture > "$scratch/replay.log"
grep '^{' "$scratch/replay.log" > "$scratch/trace.jsonl"
cargo test --frozen -p sync-daemon --features fixture --test recovery trace::replay_stranded_backup -- --exact --nocapture > "$scratch/rollback.log"
grep '^{' "$scratch/rollback.log" > "$scratch/rollback.jsonl"
cargo test --frozen -p sync-daemon --features fixture --test recovery reconcile::rollback_never_reports_success_with_an_editor_save_hidden_in_staging -- --exact --nocapture > "$scratch/retract.log"
grep '^{' "$scratch/retract.log" > "$scratch/retract.jsonl"
cargo test --frozen -p sync-daemon --features fixture --test recovery removal_trace::replay_removal -- --exact --nocapture > "$scratch/removal.log"
grep '^{' "$scratch/removal.log" > "$scratch/removal.jsonl"
cd "$scratch"
check() {
  env -i HOME="$PWD" TMPDIR="$PWD" PATH=/usr/bin:/bin /usr/bin/sandbox-exec \
    -p "(version 1)(allow default)(deny process-fork)(deny file-write*)(deny file-read* (subpath \"/private/tmp\"))(allow file-read* (subpath \"$PWD\"))(allow file-write* (subpath \"$PWD\") (literal \"/dev/null\"))(deny network*)(deny file-read* file-write* (subpath \"/Users\"))" \
    ./everystate "$@"
}
check --version
```

### Interrupted uploads

From the scratch directory above, check the [upload model](Tus.tla) with
`check -workers 1 -config Tus.cfg Tus.tla`. Require an empty queue.
Each other `Tus*.cfg` must exit `12` on its named invariant.
The model assumes one four-byte source, two-byte chunks and an authoritative
offset inside the last attempted interval. A full offset cannot prove receipt.

From the checkout root, capture the Rust state transitions:

```sh
cargo test --frozen -p sync-core --lib profile::operation::upload::tests::lost_partial_reply -- --exact --nocapture > "$scratch/upload.log"
grep '^{' "$scratch/upload.log" > "$scratch/upload.jsonl"
cargo test --frozen -p sync-daemon --features fixture --test recovery upload_resume_after_a_lost_patch_uses_the_persisted_interval -- --exact
cd "$scratch"
check conform -hidden 4 -json -config Tus.cfg -trace upload.jsonl Tus.tla
check conform -hidden 4 -json -config TusLateIntent.cfg -trace upload.jsonl Tus.tla
```

The trace starts at `Bind` while stopped. Allow four unobserved steps for
`Reserve`, `Post`, `Save` and `Stop`. Only `Start` permits the next `Head`.
Require all eight observations to match, then exit `20` at the first `Head` for the late intent.
The trace uses serialized progress in memory. The separate recovery test reopens
SQLite between requests and uses an isolated HTTP fixture with a synthetic
session location. Neither check accesses the native credential store.

### Commit and rollback controls

Run the broken configurations first. Expect `OneOwner`, `CancellationWins`,
`Checkpoint`, `AtMostOnce` and `HonorsReset`, in that order. Each must exit `12`.
A parser error, deadlock or incomplete search invalidates the check.

```sh
check -workers 1 -Xmx256m -config NoLock.cfg Recovery.tla
check -workers 1 -Xmx256m -config LateCancel.cfg Recovery.tla
check -workers 1 -Xmx256m -config VolatileReceipt.cfg Recovery.tla
check -workers 1 -Xmx256m -config BlindRetry.cfg Remote.tla
check -workers 1 -Xmx256m -config VolatileDeadline.cfg Remote.tla
```

Require exit `12` for each additional control. In order, expect `PreservesStop`,
`CanInspect`, `RollbackProgress`, `ScopedRecovery`, `IndependentCommit`,
`NoClobber`, `FreshPublication` and `RollbackProgress` after an atomic save.

```sh
check -workers 1 -Xmx256m -config EarlyStart.cfg Remote.tla
check -workers 1 -Xmx256m -config NoInspection.cfg Remote.tla
check -workers 1 -Xmx256m -config Stranded.cfg Reconcile.tla
check -workers 1 -Xmx256m -config WholeGeneration.cfg Reconcile.tla
check -workers 1 -Xmx256m -config WideLock.cfg Reconcile.tla
check -workers 1 -Xmx256m -config Clobber.cfg Reconcile.tla
check -workers 1 -Xmx256m -config IgnoreRevision.cfg Reconcile.tla
check -workers 1 -Xmx256m -config RequireOldInode.cfg Reconcile.tla
check -workers 1 -Xmx256m -config RequireLocal.cfg Remote.tla
check -workers 1 -Xmx256m -config UncheckedRetract.cfg Retract.tla
```

`RequireLocal` must violate `ReleasesClaim` when local edits follow submission.
`UncheckedRetract` must violate `Visible` after `Inspect → Save → Move → Resume`.
All four searches must exit `0` with empty queues. The broken trace checks
must exit `20` at `Die`, `Rollback` and the first `Resume`, respectively.
Require exit `0` and no ignored observations on each real config.

```sh
check -workers 1 -Xmx256m -json -config Recovery.cfg Recovery.tla
check -workers 1 -Xmx256m -json -config Remote.cfg Remote.tla
check -workers 1 -Xmx256m -json -config Reconcile.cfg Reconcile.tla
check -workers 1 -Xmx256m -json -config Retract.cfg Retract.tla
check conform -json -config VolatileReceipt.cfg -trace trace.jsonl Recovery.tla
check conform -json -config Recovery.cfg -trace trace.jsonl Recovery.tla
check conform -json -config Stranded.cfg -trace rollback.jsonl Reconcile.tla
check conform -json -config Reconcile.cfg -trace rollback.jsonl Reconcile.tla
check conform -json -config UncheckedRetract.cfg -trace retract.jsonl Retract.tla
check conform -json -config Retract.cfg -trace retract.jsonl Retract.tla
```

[Recovery](Recovery.tla) starts with two verified replacements for one generation.
The [trace](../../crates/sync-daemon/tests/recovery/trace.rs) reads files and SQLite
at each barrier. It numbers the two requests `1` and `2` and counts generations
from the original file. The daemon dies after recording the replacement and before replying.

[Remote](Remote.tla) checks one uncertain submission and a server deadline at
0, 599 and 600 seconds. The [loopback test](../../crates/sync-daemon/src/service/auth/tests/terminal.rs)
uses a controlled clock. Upload inspection exercises the core library with synthetic evidence.

[Reconcile](Reconcile.tla) starts with a claimed replacement. `Edit` distinguishes
an in-place edit, an atomic save and a deletion before the backup move. The second trace
kills the owner after backup, changes a limit and rolls back. It observes the
journal phase, configuration revision and both copies. `RollbackProgress`
checks that each attempted rollback advances when the original pair is available
and the path is clear. It assumes intact private files. No model guarantees
eventual execution, power-loss durability or live server behavior.

[Retract](Retract.tla) follows an editor save from the destination into staging.
The [test](../../crates/sync-daemon/tests/recovery/reconcile.rs) checks the claim across restart.
The trace observes the target, stage, backup and recovered copy. `Resume` combines
verification and restoration. An open descriptor can still change retained bytes
after the last check, including after rollback returns. Never discard unverified staging files.

The fixture runs explicit operations at the pair root or in an existing `Extras/` directory.
It stages files on the same volume in the private profile. A replacement leaves
the old file at `REQUEST.previous`. After an interrupted commit, inspect the
request and repeat `commit` with the same ID. If the plan is stale, run
`putio-sync --profile DIR operation rollback ACCOUNT REQUEST` to undo an
interrupted local commit. Keep both copies if verification fails.
An unclaimed `REQUEST.stage` stays in place after cancellation. Use a fresh ID.

## Check the design of one saved record per file

[Records](Records.tla) is the design in [#293](https://github.com/putdotio/putio-sync-next/issues/293):
one saved record per file and folder. Update both together. No trace connects it to code yet.

```sh
EVERYSTATE=ABSOLUTE_PATH testing/recovery/records.sh
EVERYSTATE=ABSOLUTE_PATH testing/recovery/records.sh long
```

The first command also runs in [CI](../../.github/workflows/models.yml). An outside event is a step of
the user, of put.io or of the drive. `long` checks each fault against its intended rule:
`FolderEdited` and `NewOnly` against `MarkRight`, `OldRecord` against `Explained`, and `AnyFile`
against `Arrived`. An unrelated failure cannot count as detection of those faults.

| Scope | What the short command checks to completion |
| --- | --- |
| `All` | Every order of up to two outside events from the six standard starts |
| `Moves` | Up to three moves on put.io from the same starts |
| `Nested` | Up to three moves on put.io or local removals, starting with `b` inside `a` |
| `Identity`, `Blind` | A local folder move or reuse of both folder and child inodes before a scan, with and without reliable generations |
| `Pending`, `Volatile` | A request to move `a` into `b`, including replacement at either end, removal, a move elsewhere and an empty folder, with persistent identity or only a live handle |
| `Independent` | Crash after renaming `a` to `c` without persistent identity, move `b` to `d`, then return `c` to `a` |
| `Return` | A deleted folder returns at its old name with another folder's reused inode |
| `Occupied`, `OccupiedBlind` | Sync renames `a` to `c`. Before the record, the user makes another `a`. Then put.io renames `b` to `d`. The blind run crashes before the user creates `a` |
| `Trade`, `TradeBlind` | Delete local `a`, then trade `a` and `b` on put.io before Sync runs |
| `Local`, `LocalBlind` | Delete local `a`, then rename local `b` to `a` before Sync runs |
| `Orders`, `OrdersBlind` | Up to three root events in any order, interleaved with Sync and crashes: rename either folder on put.io, rename or remove local inode 1 or 2, or create a local folder. Names: `a`, `b`, `c` |

**Three outside events of any kind remain unproven.** Neither command runs that full search.
The first three rows use reliable generations and allow crashes wherever the process has memory
to lose. All other rows start with two folders, each with one file. In each of the last four
rows the first run has reliable generations and the second has none. The two-event `Local`
sequence uses the same upper bound of three as the other focused checks.

`gen` represents a stable generation for one inode. It changes on reuse independently of `own`,
which tracks the original owner for checks. A missing or ambiguous birth time gives no evidence.
The scan checks for the recorded inode elsewhere before accepting a replacement at the old name.
A user move needs the inode, a reliable matching generation and a known direct child file.
If the inode is elsewhere but the evidence is insufficient, the folder and its children wait.
An inode that might belong to another live folder also blocks adoption, even at the old name.
With no competing evidence, a folder recreated at the old name counts as the original.

A different live folder with its recorded inode and either its old path or a matching generation
cannot stand in for a missing folder. It also cannot block the missing folder's deletion mark.
`Traded` checks that the mark frees the old name and the surviving folder moves there.
An unverified occupant at the current put.io target can still block a mark. The model recomputes
conflicts from the records, drive and last listing. It saves no conflict or former target after
dropping a move request. It does not check the text of a conflict or which paths the UI displays.

For Sync's own move, the request captures the source identity. An open handle can verify it
at the observed path even for an empty folder. A crash loses the handle. Retrying at the source
or recording the destination then requires persistent evidence. A verified destination wins even
when the old name is occupied. When neither path can be verified, Sync ends the request without
changing the disk or record and scans again. A possible match at the destination leaves a local
conflict. Other folders can move. Returning the original to its old path lets Sync recognize it there.

`Recorded` checks the transaction before another scan can change the record.
`Originals` checks the surviving folders and their children throughout both `Orders` searches,
independently of the history used by `OnlyUserMoves`.
`BackHome` checks that Sync finishes the rename after the user returns the folder with its child.
`Stay` forbids recreating a deleted folder merely because put.io renamed it
and added a file. `Returned` checks the separate case where the user recreated it locally.

The following counts apply only to [9c1ec0f6](https://github.com/putdotio/putio-sync-next/commit/9c1ec0f6).
Its unrestricted three-event search was clean through 12 steps. It stopped at step 13 after
5,302,237 distinct states. All seven places on the model's drive were in use. A full drive is outside the model.

In the nested start, a record waits if its proposed parent is itself or one of its descendants.
`ParentReady` checks that after the user removes `a` and put.io reverses the nesting,
both deletion records follow their IDs and no request remains when Sync runs out of work.
This checks the final state, not fairness.

`Records` has no action for Sync to delete anything on put.io.
[TwoWay](TwoWay.tla) checks separately when a deletion here may reach put.io.

Limits of the search:

- The model checks one pair. It reuses free record numbers. A short list can miss a moved folder
  and its contents, or a file that changes folders in `All`.
- `Crash` clears the current operation's memory in one step. It can recur when there is new work
  in memory. The model allows only one database loss and one `Wipe`. It skips partial private files.
  `Wipe` can lose a private update. It excludes first downloads because Sync flushes the private
  file and its containing folder before saving the publishing step.
- After database loss, unknown private files get `kept` rows immediately. The daily scan,
  restoring an old database and the proposal to treat matching files as Sync downloads are outside the model.
- The model skips user-requested restores and restores from the put.io Trash.

It also leaves out names that differ only in capitals, two-way states and uploads,
retry waits, the 30-day end of a kept version, how a filesystem establishes reliable identity,
equal checksums of different bytes,
deeper folder trees, a change between the last check and a rename, and old profile versions.

## Replay a download-only removal

[Removal](Removal.tla) follows one file ID through a move and a same-size content change.
The [replay](../../crates/sync-daemon/tests/recovery/removal_trace.rs) reads the owner lock,
journal, replica and local files across restarts. `requests` counts distinct download IDs
for the moved file's new version. `writes` counts distinct file identities observed at the moved destination.
The model combines eligibility checks in `gate`; the trace leaves `gate` and `error` unobserved.

Use `check` and `removal.jsonl` from the setup above. Expect exit `12` for `Confirmed`,
`Durable`, `Suppressed`, `Changed` and `Once`, in order. Require an empty queue for
`Removal.cfg`. The duplicate request must fail at the `Scan` that resumes the interrupted
download (line 13, exit `20`). Require all 20 observations to match with none ignored.

```sh
check -workers 1 -Xmx256m -config UnconfirmedRemoval.cfg Removal.tla
check -workers 1 -Xmx256m -config VolatileRemoval.cfg Removal.tla
check -workers 1 -Xmx256m -config PathOnlyRemoval.cfg Removal.tla
check -workers 1 -Xmx256m -config SizeOnlyRemoval.cfg Removal.tla
check -workers 1 -Xmx256m -config DuplicateRemovalFetch.cfg Removal.tla
check -workers 1 -Xmx256m -json -config Removal.cfg Removal.tla
check conform -json -config DuplicateRemovalFetch.cfg -trace removal.jsonl Removal.tla
check conform -json -config Removal.cfg -trace removal.jsonl Removal.tla
```
