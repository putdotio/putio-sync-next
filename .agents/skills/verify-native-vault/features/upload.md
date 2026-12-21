# Resume one upload and remove its private location

## Model

From `model/`, run each command separately:

```sh
everystate -json -config RetireEarly.cfg Retire.tla
everystate -json -config RetireWrong.cfg Retire.tla
everystate -json -config RetireSkip.cfg Retire.tla
everystate -json -config Retire.cfg Retire.tla
```

Require exit 12 for each control. `Early` and `Wrong` violate `Authorized` on removal.
`Skip` violates `Removed` when completion leaves the entry present.
Require exit 0, `status: ok` and an empty queue for the last run (11 distinct states).

[Retire](../model/Retire.tla) starts with one waiting operation and one saved location.
`Reply` represents the [worker's durable outcome](../../../../crates/sync-core/src/profile/operation/upload/retry.rs).
`Replace` can substitute the original entry once while no check is active, including after a crash.
`Check` and `Remove` split [Location::remove_if](../../../../crates/sync-daemon/src/service/auth/vault/upload.rs).
`Mark` clears the [cleanup obligation](../../../../crates/sync-core/src/profile/operation/upload.rs) after deletion or observed absence.
`Crash` drops the volatile check. Assume exclusive access between validation and deletion.
The model excludes writes after deletion and makes no guarantee of eventual unlock.

## Local HTTPS

From the checkout root run:

```sh
cargo test --frozen -p sync-daemon --bin sync-daemon journey::restart
```

Require all three [restart tests](../../../../crates/sync-daemon/src/service/auth/transport/tests/journey/restart.rs) to run and pass:

- The live transport refuses dispatch before vault access.
- A different location of equal length survives cleanup. A failed SQLite save after removal leaves cleanup pending.
  Reopen the profile. Missing storage entries complete cleanup without another HTTP request. Reconciliation then binds file 42.
- A lost final reply followed by a full offset and a transfer-only receipt each retain the location.

These tests use mock vault entries. See the [binding controls](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7911003552)
and [reversed cleanup order](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7911201070).

## Hosted phases

In each isolated [native run](../SKILL.md#hosted-macos-and-linux):

1. Check that the locked store refuses read, overwrite and removal of the [scoped entries](../../../../crates/sync-daemon/src/service/auth/vault/native/uploads.rs).
2. Require the [driver](../../../../crates/sync-daemon/src/service/auth/vault/native/driver.rs) to catch both controls with exit 101:
   `wrong-profile` → `missing saved upload location`; `unlocked-upload` → `upload location readable while expecting a lock`.
3. Require `reload` to restore the interrupted session in a fresh process.
   The [worker](../../../../crates/sync-daemon/src/service/auth/upload.rs) must wait for the persisted deadline.
   Require bounds `2..6`, HEAD offset 4, five remaining bytes confirmed and location removed.
4. Require scoped removal to preserve the other profile, account and request. The final `empty` process must find every entry absent.

The fixture supplies synthetic authentication, a controlled clock and loopback TLS.
It calls the worker directly. IPC scheduling, live transfers and a real process death during native removal remain outside this journey.
