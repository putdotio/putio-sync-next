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
It treats unconfirmed replies as terminal. Check the transition from a lost reply to a file receipt separately:

```sh
everystate -json -config Metadata.cfg Original.tla
everystate -json -config Bytes.cfg Original.tla
everystate -json -config Different.cfg Original.tla
everystate -json -config Volatile.cfg Original.tla
everystate -json -config SkipRemoval.cfg Original.tla
everystate -json Original.tla
```

Require exit 12 for all five controls. Metadata alone, wrong bytes and a different ID must violate `Verified` on `Save`.
Removing the entry before `Save` must violate `Durable` on `Remove`.
Marking cleanup complete while the entry remains must violate `Retired` on `Mark`.
Require exit 0, `status: ok` and an empty queue for the [corrected model](../model/Original.tla) (14 distinct states on Linux x86-64).
`Restart` loses the read result. The model assumes atomic receipt writes and binding checks.
It does not guarantee eventual cleanup. A different entry can block removal indefinitely.
Use the [SQLite replay](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7931056846) to check the write boundary.
The models omit transfer lookup, Stop and account changes. Check those in the daemon below.

## Local HTTPS

From the checkout root run:

```sh
cargo test --frozen -p sync-daemon --bin sync-daemon transport::tests::journey::
```

Check [creation](../../../../crates/sync-daemon/src/service/auth/transport/tests/journey.rs) and [journal recovery](../../../../crates/sync-daemon/src/service/auth/transport/tests/journey/retry.rs):

- Reject the wrong account, a future API deadline, locked storage and an occupied entry before reserving a request.
- [Set the API deadline during storage lookup](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7924373593). Require `WouldBlock`, reset time 120, an unchanged cursor, no claim and an empty slot.
  At second 120, retry the same request. Require one POST and a saved location.
- Run the [receipt tests](#original-file-after-a-lost-reply).
  [Save a deadline before reservation](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7924879128). Require `WouldBlock` without a POST.
  Reopen the profile. Require the saved deadline, unchanged cursor and no claim.
- [Save Stop during storage preparation](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7932202878) through a second SQLite connection.
  Require only the Stop cursor advance and no claim after restart. After Start, create once with the same request ID.
- Reopen with an [occupied entry](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7921889365). Keep its address private. Require guidance to check the destination and avoid resubmission.
- Change the local source while opening storage. Require an unchanged cursor and no claim.
- Lose the creation reply or fail the private save. Reopen without a second POST.
- Interrupt journal binding after the private save. Two reopens must preserve the entry and the ambiguous claim without scheduling a retry.
- Check [both PATCH timeouts](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7921750213). Advance the clock on the runtime that drives PATCH.
- Require [the privacy control](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7922383740) to catch a synthetic location present only in the uncheckpointed WAL.
  While the owner is open, check `runtime.sqlite` and any `-wal`, `-shm` and `-journal` files for the literal marker.
  This samples saved bytes. It cannot detect arbitrary encodings or writes between checks.

Require all five [restart tests](../../../../crates/sync-daemon/src/service/auth/transport/tests/journey/restart.rs) to run and pass:

- The live transport refuses dispatch before vault access.
- A [failed listing](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7921424503) or missing isolation blocks creation before storage opens.
- A different location of equal length survives cleanup. A failed SQLite save after removal leaves cleanup pending.
  Reopen the profile. A missing entry completes cleanup without another HTTP request. Then check [file verification](#file-verification).
- A full offset after a lost final reply leaves `ReceiptUnknown`. A transfer ID alone also retains the location.
  Check [both recovery paths](#original-file-after-a-lost-reply) and [transfer receipts](#transfer-receipts).
- Hold PATCH at offset four. Queue Snapshot and Logout. Stop must reply before release with account 7 and the rate-limit warning.
  After release, Snapshot retains account 7. Logout clears it. Both replies retain Stop and the warning.
  Require nine bytes on the server and the saved private location in both [final PATCH cases](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7922554051).

Reopen the profile. Require Stop, API deadline 120 seconds after the Unix epoch and no wakeups.
Start syncing. Account 8 must have no wakeups. Check account 7:

| Final PATCH reply | Saved state | Next action |
|---|---|---|
| Offset 9 alone | `Bound`, bounds `4..9`, `Inspect` | No cleanup or automatic retry |
| File ID 42 | `Confirmed`, bounds `9..9`, cleanup pending | One immediate cleanup wakeup |

These tests use mock upload locations. Logout clears the session without a credential vault.
See the [binding controls](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7911003552)
and [reversed cleanup order](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7911201070).

## Stop or cancel during a request

```sh
cargo test --frozen -p sync-daemon --features fixture --test recovery upload::in_flight
```

Require the full [IPC suite](../../../../crates/sync-daemon/tests/recovery/upload/in_flight.rs) to pass.
Check the [queue and offset controls](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7913489388) when changing request ordering.
Stop and Cancel must respond during the request. Reject the wrong account.
Queue up to 16 ordinary commands in arrival order. Reject overflow and superseded Start or Retry.
Check that restart respects the saved control after a lost reply or owner exit.

- [Exhaust retries](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7924083934) with four 503 responses. Cancel during an explicit HEAD.
  Require the limit warning before and after the reply and after restart. Keep `Bound` at `0..0`, with no PATCH or wakeup.
- From `Inspect` and `Cancelled`, hold the [manual HEAD](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7932600594) after any saved deadline.
  Cancel in one run and kill the daemon in another. Restart past all deadlines.
  Require the limit warning, the same bound session and no automatic HEAD or PATCH.
- [Hold HEAD and stop syncing](https://github.com/putdotio/putio-sync-next/issues/19#issuecomment-7924258775). Queue Start, then Cancel for a partial download.
  Release HEAD. Require `Cancelled`, no destination file, only the initial range at zero and no uploaded bytes.

Edit bytes beyond the next chunk during HEAD. Require no PATCH and no automatic retry after restoring the source.
Explicit retry sends four bytes. Automatic continuation sends the last two. Reconcile only file 42 after restart.

| Outstanding request | Required recovery state |
|---|---|
| Initial HEAD | Bound at `0..0` |
| Partial PATCH | Bound at `4..4` |
| Final PATCH with receipt | File 42 at `3..3` |
| Lost PATCH reply | Bound at `0..3` |

For a [late PATCH](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7912730080), a paused HEAD at zero must preserve `0..4`.
Resume with another HEAD. Send only missing bytes. A full offset without a receipt stays `ReceiptUnknown`.

The IPC fixture uses loopback HTTP and bypasses native cleanup. The HTTPS test dispatches queued commands manually.
Vault starts at logout execution. Retire starts from a saved operation. Neither model checks queue order or delayed server writes.

## File verification

After cleanup, start the [HTTPS replay](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7925725249) with a metadata-only plan.
Require `Range: bytes=0-` on both hops. Only the origin receives the download token.

1. Change the account to 8. Require sign-out before the media request. Reconnect account 7.
2. Return 429 from the redirected host at second 200. Require a media deadline of 800 and no API deadline.
   At 799 the owner must refuse the read without a request. At 800 it may retry.
3. Reject a CRC mismatch and a rename during the read. Different bytes without a CRC must leave ID 2 unchanged.
   All refusals must preserve the cursor.
4. Return matching bytes with stable metadata. Require ID 42, an empty plan and no cursor change on replay.

This path uses isolated hosts and reads at most 8 MiB per attempt. It does not verify live media routing.

## Original file after a lost reply

Run the [ownership check](../../../../crates/sync-daemon/tests/recovery/receipts.rs) alongside the HTTPS journey:

```sh
cargo test --frozen -p sync-daemon --features fixture --test recovery -- receipts:: two_clients_share_one_upload
```

For [direct reconciliation](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7925688424), supply matching content at the original ID.
Across two restarts, require `Recovered`, `ReceiptUnknown`, the original binding, no wakeup and [retention guidance](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7927142150).
Reject a session URL, a new submission or a cursor change. A confirmed file receipt must leave inspection quiet.
In the two-client replay, keep the later local edit and its upload plan.

For [authenticated readback](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7931037091), start with an ambiguous upload of 1 byte through 8 MiB.
The loopback journey uses nine bytes and reconstructs the mock location on reopen.

1. Refuse a different ID, wrong bytes or metadata alone. Stop after readback or switch accounts. Require no receipt or cleanup.
2. Interrupt the cursor update during confirmation. Reopen with the old cursor and require removal to fail before storage access.
3. Verify matching bytes at file 2. Require one cursor advance in the receipt tests.
   In the HTTPS journey's `resolve_original`, require one immediate cleanup wakeup after reopening.
4. Stop must prevent removal. After Start, check the session binding. Interrupt the journal update after removal.
   Repeat with [Stop during removal](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7932096745). The fixture simulates deletion and saves Stop through SQLite.
   Reopen with cleanup pending. After Start, an absent entry must allow completion without a new POST.
5. Read the file again. Require `Recovered`, mapping 2 and an empty plan. Replaying must preserve the cursor.

## Transfer receipts

```sh
cargo test --frozen -p sync-core --lib late_transfer_reports
```

Replay a [late report](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7931510097) with the operation captured before Stop.
While stopped, reject both the failure and the file receipt without advancing the cursor.
Run both [journal tests](../../../../crates/sync-core/src/profile/operation/upload/tests.rs).
After Start, confirm file 2 in one case and replacement 42 in the other. Reject the earlier failure.
Reopen with the confirmed receipt, pending cleanup and unchanged cursor.
Reject a [baseline update](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7932702663) that assumes cleanup finished.
Complete cleanup, then save Stop before the baseline write. Reopen with the previous revision and the stopped cursor.
While stopped, require mapping 2 and no replacement entry. After Start, reopen and require `Recovered` and one baseline revision advance.
Check the confirmed ID in both the name and file records. Rebinding to 42 must remove both records for 2.
The test calls the journal directly with real SQLite and synthetic transfer replies.

Use the same [receipt tests](#original-file-after-a-lost-reply) and [local HTTPS journey](#local-https).
Give two uploads the same transfer ID. After restart, refuse both lookups without advancing the cursor or scheduling cleanup.
Add a [competing download](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7927478601) after readback. Refuse confirmation until cancellation.

Check [API limits](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7928351091) on both lookups with fresh clients.
At seconds 200 and 800, require 429 and deadlines 800 and 1400 respectively. At 799 and 1399 require `WouldBlock` without traffic.
At 1400 require `Inspect`. Keep the cursor unchanged, with no media deadline or cleanup.

Save [Stop at each of eight response boundaries](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7930001811).
The active response can finish. Require no next request, one cursor advance and the original claim after restart.

For a [single transfer](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7926591538), start with transfer 55 and file mapping 2.

1. Reject a reply naming transfer 56. Keep the claim for pending, seeding, failed and missing-file replies.
   A [failed report](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7928566317) on either lookup must persist a warning against resubmission.
   Require one cursor advance across duplicate reports. Interrupt the write and require rollback. Only fresh confirmation clears the warning.
2. [Reopen after failure](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7941341773) with a fresh authenticated owner.
   Repeat `ERROR`, then report completion without an ID and with ID 99.
   Change the associated file from 42 to 99 during readback. Repeat with stable metadata and wrong bytes without CRC.
   After each reply require the same operation, warning, mapping 2, unchanged cursor and no wakeup.
3. Verify matching bytes with transfer 55 completed and file 42 unchanged across the read.
   Reopen the profile. Require a file receipt and pending cleanup together, with mapping 2 intact.
4. Remove the matching mock entry. Save Stop and reopen. Require `Sync stopped`, mapping 2 and an unchanged cursor.
   After Start, verify file 42 again. Require mapping 42 and an empty plan.
5. Replay the request, then repeat with a fresh owner and server. Preserve the recovered operation and cursor.
   Require no wakeup or duplicate creation. The [script](../../../../crates/sync-daemon/src/service/auth/tests.rs) allows only validation and listing on the fresh server.

These owners share a test process. Only the hosted phases below reopen native storage in another process.

## Hosted phases

In each isolated [native run](../SKILL.md#hosted-macos-and-linux):

1. In `save`, require [owner creation](../../../../crates/sync-daemon/src/service/auth/dispatch.rs) on the [single-threaded runtime](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7921538300).
   A separate native handle must read the saved location. Reopen the profile and require `Bound` at `0..0` before sending bytes.
   In `locked`, require the store to refuse read, overwrite and removal of the [first scoped entry](../../../../crates/sync-daemon/src/service/auth/vault/native/uploads.rs).
2. Require the [driver](../../../../crates/sync-daemon/src/service/auth/vault/native/driver.rs) to catch both controls with exit 101:
   `wrong-profile` → `missing saved upload location`; `unlocked-upload` → `upload location readable while expecting a lock`.
3. Require `reload` to restore the interrupted session in a fresh process.
   The [worker](../../../../crates/sync-daemon/src/service/auth/upload.rs) must wait for the persisted deadline.
   Require bounds `2..6`, HEAD offset 4, five remaining bytes confirmed and location removed.
4. Require scoped removal to preserve the other profile, account and request. The final `empty` process must find every entry absent.

The fixture supplies synthetic authentication, a controlled clock and loopback TLS.
It calls the worker directly. IPC scheduling, live transfers and a real process death during native removal remain outside this journey.
