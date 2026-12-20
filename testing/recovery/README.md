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
cd "$scratch"
check() {
  env -i HOME="$PWD" TMPDIR="$PWD" PATH=/usr/bin:/bin /usr/bin/sandbox-exec \
    -p "(version 1)(allow default)(deny process-fork)(deny file-write*)(deny file-read* (subpath \"/private/tmp\"))(allow file-read* (subpath \"$PWD\"))(allow file-write* (subpath \"$PWD\") (literal \"/dev/null\"))(deny network*)(deny file-read* file-write* (subpath \"/Users\"))" \
    ./everystate "$@"
}
check --version
```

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

Both searches below must exit `0` with empty queues. The first trace check must
exit `20` at `Die`: the reopened database still has the receipt. The second
must exit `0` with every observation matched and none ignored.

```sh
check -workers 1 -Xmx256m -json -config Recovery.cfg Recovery.tla
check -workers 1 -Xmx256m -json -config Remote.cfg Remote.tla
check conform -json -config VolatileReceipt.cfg -trace trace.jsonl Recovery.tla
check conform -json -config Recovery.cfg -trace trace.jsonl Recovery.tla
```

[Recovery](Recovery.tla) starts with two verified replacements for one generation.
The [trace](../../crates/sync-daemon/tests/recovery/trace.rs) reads files and SQLite
at each barrier. It numbers the two requests `1` and `2` and counts generations
from the original file. The daemon dies after recording the replacement and before replying.

[Remote](Remote.tla) checks one uncertain submission and a server deadline at
0, 599 and 600 seconds. The [loopback test](../../crates/sync-daemon/src/service/auth/tests/terminal.rs)
uses a controlled clock. Neither model establishes progress, power-loss durability or live server behavior.

The fixture runs explicit operations on files at the root of a folder pair.
It stages files on the same volume in the private profile. A replacement leaves
the old file at `REQUEST.previous`. After an interrupted commit, inspect the
request and repeat `commit` with the same ID. Keep both copies if verification fails.
An unclaimed `REQUEST.stage` stays in place after cancellation. Use a fresh ID.
