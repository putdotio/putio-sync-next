---
name: verify-sync-live
description: Verify with a real put.io test account that the daemon downloads, survives a kill and a Stop, resumes, updates a file that put.io replaced, and notices a new file without a command. Use before a release, and after changes to media requests, redirects, resume, staging, new file IDs or the connection for changes that already pass in the offline lab.
---

# Verify downloads with a real account

This changes files on a real account. Get the account owner's approval for each run.
Pass `verify-sync-lab` first. Commands and exit codes are in
[CONTRIBUTING](../../../CONTRIBUTING.md#check-downloads-with-a-real-account).

synced-at: `2fe57d8a9dd9fcfe1716a5d115dea882fa5f750a`

[Last green run](https://github.com/putdotio/putio-sync-next/issues/331#issuecomment-8087616533), 26 December 2026, `9b8991ee`, 289 seconds.
File sizes come from the [live check](../../../crates/sync-lab/src/live.rs).

| Step | Result |
| --- | --- |
| Killed the daemon (16 MiB) and stopped Sync (12 MiB) | Both downloads resumed from the saved bytes |
| Overwrite (64 to 96 KiB), rename and move | Sync followed each change without a second copy or an unnecessary download |
| No changes for three minutes | The run reported no disconnect during that interval |
| New file (64 KiB), no command | Arrived in 5.2 s. That revision checked every 15 minutes |
| Lookups by the overwritten and deleted files' old IDs | Both returned HTTP 404, `FileNotFound` |

That revision stopped checking the log before the last upload. The report cannot tell what triggered the download.
It omits resume offsets, resume times and stand-in results, so `synced-at` still points to the earlier revision.

## Run

1. Use a test account, never a personal one.
2. Run the offline controls first: `cargo test --frozen -p sync-lab --test live`. Every test must pass.
3. Pipe one API token from a secret manager into `cargo xtask lab live --change-files-on-this-account`. Never put it in an argument, a file or a chat.
4. Keep the printed run directory name until the run ends.
5. Require exit 0 and `The folder is gone from put.io.`

## Shared accounts

- Run one check at a time.
- The run changes only the folder that it created. Never widen that.
- Change nothing else on the account during the run. Other messages hide whether put.io answers pings.
- Never empty the Trash, change account settings or delete by name.
- Never send a create, upload, overwrite, rename, move or delete again after an unclear answer. Look for the unique name.

## Proves

- Real redirects, media hosts and Range replies work with the shipped rules.
- A killed daemon and a stopped one continue from the saved bytes.
- A new version of a synced file replaces the local one, without a second copy or a new download of the other files.
- Every SHA-256 matches. The run checks the remote listing after both resumes and the overwrite.
- A file that is renamed or moved on put.io keeps its ID, and Sync moves the same local file without a download.
- The fourth file arrives within two minutes of upload without a command. The run kills the daemon before deleting that file by ID.

It only reports, and does not judge:

- Disconnects in the daemon log before and during three quiet minutes, then through the fourth file's arrival.
- What put.io returns for the deleted file's ID and, if the overwrite changed the ID, for the old one.

## Does not prove

| Boundary | Here |
| --- | --- |
| Shipped credential store | secrets go to the run directory |
| A new version of a file that was edited here or is still downloading | use `verify-sync-lab` |
| A folder that was created again with a new ID | use `verify-sync-lab` |
| Sign-in and the system credential store | use `verify-native-vault` |
| That the connection stayed open or put.io answered pings | the check sees only logged disconnects |
| Which folders Sync listed or whether a message triggered the download | a reconnect can also start a check |
| What a deletion on put.io does here | Sync has ended before it |
| Uploads by Sync, two-way folders, a second drive | not run |
| Other files on the account | not compared |
| Outages, damaged bytes, full drives | use `verify-sync-lab` |

## On red

| Output | Meaning |
| --- | --- |
| `Not run.` | Nothing changed. Check the flag, the token and the network |
| `threw away the saved bytes` | It did not resume, or the bytes were damaged. Read `daemon.log` |
| `nothing proves that the daemon resumed` | It started over, or put.io was slow. Read `daemon.log`, then run once more |
| `Only a modification time changed` | put.io can cause this. Compare with a folder that Sync does not use |
| `Something changed in the put.io folder` | Treat it as a remote write by Sync until you know the cause |
| `put.io kept ID` | Not a failure. The run did not show that Sync follows a new ID. Report it |
| `was not replaced` | The check before the overwrite found something unexpected. Nothing was overwritten. Look at the folder by hand |
| `did not finish the new version` | The old bytes stayed, or the download was slow. Read `daemon.log` |
| `did not notice the new file` | No message came, Sync did not understand it, or the check after it failed. Read `daemon.log` |
| `Daemon exited` | The daemon ended during the check. Read `daemon.log` |
| `disconnect after the quiet period` | Report the reason. A reconnect can explain an automatic download |
| `The connection for changes ended` | Not a failure. Sync connects again, but later each time. A reconnection can also explain the new file. Report the reason |
| `The connection for changes had ended` | A disconnect before the quiet period makes the ping check inconclusive. Report the reason |
| `was not deleted` | The check before the delete found something unexpected. Nothing was deleted. Look at the folder by hand |
| `can be a second copy` | The new version can be a second copy, as before Sync followed new IDs |
| `another file again` | The new version caused a download that is not needed |
| `No clear answer` | A reply was lost. The run looks for the result and does not repeat the change |

A failed run keeps its directory. `daemon.log` can contain local paths, so do not publish it.
Reproduce the failure in the lab before you change the daemon.

## Clean up

After a skipped cleanup or `Cleanup failed`, run the command again with `--clean RUN-DIRECTORY` and a token of the same account.
It deletes only the recorded folder ID, and only if the name and parent still match.
After a skipped cleanup, check the root folder for a stray upload too.
If it reports an unknown ID or a stray item, check that exact name by hand.

## Upkeep

Advance `synced-at` only after a green live run at that revision and green stand-in controls.
Record the revision, sizes, offsets and times. Leave out the account, token and paths.
