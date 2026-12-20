---
name: verify-native-vault
description: Verify native credential isolation and logout with a hosted journey and model when profile keys, OsVault, Auth logout, or Keychain and Secret Service fixtures change.
---

# Verify native vault logout

After a successful logout, the selected profile's saved credential must be gone.
Leaving it behind can sign the user back in. Deleting the wrong entry signs out another profile.

synced-at: `6bc394959fd6dc7766eb22cc8436618e0211c316`

[Hosted replay, attempt 1](https://github.com/putdotio/putio-sync-next/actions/runs/50664205975):
both platforms caught skipped logout, preserved the second profile and confirmed cleanup.
Linux reloaded both entries after restarting GNOME Keyring.
macOS denied a locked read without UI and returned [Unavailable](https://github.com/putdotio/putio-sync-next/issues/14#issuecomment-7892277915).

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

Require exit 0, `status: ok` and an empty queue. Local macOS ARM64: 36 distinct states.
Exit 13 indicates a liveness violation. Any unexpected exit or property fails verification.

## Hosted macOS and Linux

Use the [logout journey](features/logout.md) on a clean, reviewed main revision.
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
`Reply` represents success returned to the caller. `Restart` starts a fresh client and can interrupt delivery.
[OsVault::remove](../../../crates/sync-daemon/src/service/auth/vault.rs) treats a missing entry as success.
The model assumes distinct canonical paths, atomic removal and no simultaneous login.
`ChangeLock` models denied removal. A failed logout can leave the credential saved.
The [native fixture](../../../crates/sync-daemon/src/service/auth/vault/native.rs) checks persistence and repeated removal.
The locked read exercises access denial. Locked removal and process death mid-logout are model-only cases.
No daemon session restoration, remote revocation, installed app or Windows store is covered.
Deployed authentication needs an approved disposable identity, profile and deployed build.

## On red

Use the base branch's check. Report the failing phase, revision, platform and harm.
Stop on any isolation or redaction failure. Never include credential values or raw child output.

## Upkeep

Run `sync-verify-skill` in Update mode when covered code changes.
Advance `synced-at` only after fresh red and green evidence. Ship check changes separately.
