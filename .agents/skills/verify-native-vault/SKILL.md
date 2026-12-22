---
name: verify-native-vault
description: Verify restore, lock handling, logout and private upload cleanup after changes to Auth, vault keys, upload creation, controls, wakeups, receipts, Keychain or Secret Service.
---

# Verify native sessions and upload cleanup

Restore only the saved identity. A locked store must keep the profile signed out.
After successful logout, only the selected profile loses its saved credential.

Remove a managed upload location only after saving a file receipt and checking the session binding.

synced-at: `83fdf4ea18b00850c76b185dda3ef344563988f0`

[Hosted replay, attempt 1](https://github.com/putdotio/putio-sync-next/actions/runs/51005232644):
both platforms refused locked restore, restored both profiles after unlock and caught changed token identity and skipped logout.
Linux restarted GNOME Keyring. macOS distinguished an unlocked item denial from a locked Keychain.
Both owners created a session through native storage. Fresh workers resumed at byte four and removed the confirmed session.
The [local controls](https://github.com/putdotio/putio-sync-next/issues/20#issuecomment-7933836246) caught stale upload writes, missed Stop checks and premature cleanup after a lost reply.

## Run

Use [everystate 0.4.13](https://github.com/mattzcarey/everystate/releases/tag/v0.4.13) on `PATH`.
Check `everystate -version` and the release asset digest. From this skill's `model/` directory, run each control separately:

```sh
everystate -json -config Broken.cfg Vault.tla
everystate -json -config WrongProfile.cfg Vault.tla
everystate -json -config SkipReset.cfg Vault.tla
```

Require exit 12 for each control. Match the observed failure:

| Config | Invariant | First failure |
| --- | --- | --- |
| `Broken.cfg` | `LogoutRemoved` | `Reply` acknowledged logout with both entries still saved. |
| `WrongProfile.cfg` | `Isolation` | `Remove` deleted the other profile's entry. |
| `SkipReset.cfg` | `Stopped` | `Reset` left the session active. |

Then check [Vault.cfg](model/Vault.cfg):

```sh
everystate -json Vault.tla
```

Require exit 0, `status: ok` and an empty queue. Linux x86-64: 36 distinct states.
Exit 13 indicates a liveness violation. Any unexpected exit or property fails verification.

Run the [upload cleanup model and HTTPS journey](features/upload.md) before the hosted checks.
For sign-in and logout changes, also run the [terminal account switch](features/logout.md#terminal-account-switch).

## Hosted macOS and Linux

Follow the [restore and logout journey](features/logout.md) and the [upload phases](features/upload.md#hosted-phases) in the same run on a clean, reviewed main revision.
Confirm `git merge-base --is-ancestor HEAD origin/main`. Record `git rev-parse HEAD`.
Launch the [workflow](../../../.github/workflows/native-vault.yml) from the checkout root:

```sh
gh workflow run native-vault.yml -R putdotio/putio-sync-next --ref main -f revision="$(git rev-parse HEAD)"
```

Set `RUN` to the returned run ID. Check `gh run view "$RUN" --json headSha,event,jobs,url`.
`headSha` identifies the dispatch branch. Require `Native vault revision:` and `Native vault passed:` for the requested SHA in both job logs.
Use `gh run watch "$RUN" --exit-status`. Require both jobs. Save the run URL and attempt number.
Set `PROOF` to a private directory outside the checkout. Capture `gh run view "$RUN" --log | grep -E 'Z (native-vault:|Native vault (revision|passed):)' > "$PROOF/vault-$RUN.log"`.
Never set hosted flags locally or use an existing credential store.

## Covers and limits

[Vault.tla](model/Vault.tla) starts with two saved credentials and one logout target.
`Reset` and `Remove` follow [Auth::logout](../../../crates/sync-daemon/src/service/auth/mod.rs).
`Reply` represents success returned to the caller. `Restart` drops volatile state and permits a retry for the same target.
[OsVault::remove](../../../crates/sync-daemon/src/service/auth/vault.rs) treats a missing entry as success.
The logout model assumes distinct canonical paths, atomic removal and no concurrent credential writes.
It checks entry presence and session reset. It provides no guarantee of eventual success.
`ChangeLock` models denied removal. A failed logout can leave the credential saved.
The [native fixture](../../../crates/sync-daemon/src/service/auth/vault/native.rs) checks saved identities and restore through loopback TLS.
Locked removal and process death mid-logout are model-only cases.
The native fixture bypasses daemon dispatch and IPC. The terminal journey exercises both with an in-memory vault.
Neither covers live revocation, installed apps or the Windows store.
Deployed authentication needs an approved disposable identity, profile and deployed build.

## On red

Use the base branch's check. Report the failing phase, revision, platform and harm.
Stop on any isolation or redaction failure. Never include credential values or raw child output.

## Upkeep

Run `sync-verify-skill` in Update mode when covered code changes.
Advance `synced-at` only after fresh red and green evidence. Ship check changes separately.
