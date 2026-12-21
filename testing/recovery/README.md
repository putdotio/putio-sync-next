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
check conform -hidden 3 -json -config Tus.cfg -trace upload.jsonl Tus.tla
check conform -hidden 3 -json -config TusLateIntent.cfg -trace upload.jsonl Tus.tla
```

The trace starts at `Bind`. Allow up to three unobserved steps between
observations to account for `Reserve`, `Post` and `Save` before binding.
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

The fixture runs explicit operations on files at the root of a folder pair.
It stages files on the same volume in the private profile. A replacement leaves
the old file at `REQUEST.previous`. After an interrupted commit, inspect the
request and repeat `commit` with the same ID. If the plan is stale, run
`putio-sync --profile DIR operation rollback ACCOUNT REQUEST` to undo an
interrupted local commit. Keep both copies if verification fails.
An unclaimed `REQUEST.stage` stays in place after cancellation. Use a fresh ID.
