---
name: verify-sync-live
description: Verify with a real put.io test account that the daemon downloads, survives a kill and a Stop, resumes, and updates a file that put.io replaced. Use before a release, and after changes to media requests, redirects, resume, staging or new file IDs that already pass in the offline lab.
---

# Verify downloads with a real account

This changes files on a real account. Get the account owner's approval for each run.
Pass `verify-sync-lab` first. Commands and exit codes are in
[CONTRIBUTING](../../../CONTRIBUTING.md#check-downloads-with-a-real-account).

synced-at: `2fe57d8a9dd9fcfe1716a5d115dea882fa5f750a`

Last green run, 24 December 2026, 99 seconds. It ran on the branch of #277, right before a change of texts only:

| Step | Result |
| --- | --- |
| Killed | resumed at 6.05 of 16 MiB within 0.5 s |
| Stopped | resumed at 4.52 of 12 MiB within 0.7 s |
| Overwritten on put.io | new ID, and the local copy was updated within 2.0 s |
| Renamed, then moved on put.io | same ID, the same local file followed within 2.7 s and 3.1 s, no bytes received |
| Files | 3 of 3 match by SHA-256, no second copy |
| put.io folder | unchanged by Sync, then deleted |

## Run

1. Use a test account, never a personal one.
2. Run the offline controls first: `cargo test --frozen -p sync-lab --test live`. Every test must pass.
3. Pipe one API token from a secret manager into `cargo xtask lab live --change-files-on-this-account`. Never put it in an argument, a file or a chat.
4. Keep the printed run directory name until the run ends.
5. Require exit 0 and `The folder is gone from put.io.`

## Shared accounts

- Run one check at a time.
- The run changes only the folder that it created. Never widen that.
- Never empty the Trash, change account settings or delete by name.
- Never send a create, upload, overwrite, rename, move or delete again after an unclear answer. Look for the unique name.

## Proves

- Real redirects, media hosts and Range replies work with the shipped rules.
- A killed daemon and a stopped one continue from the saved bytes.
- A new version of a synced file replaces the local one, without a second copy or a new download of the other files.
- Every SHA-256 matches, and the put.io folder is unchanged after each download.
- A file that is renamed or moved on put.io keeps its ID, and Sync moves the same local file without a download.

## Does not prove

| Boundary | Here |
| --- | --- |
| Shipped credential store | secrets go to the run directory |
| A new version of a file that was edited here or is still downloading | use `verify-sync-lab` |
| A folder that was created again with a new ID | use `verify-sync-lab` |
| Sign-in and the system credential store | use `verify-native-vault` |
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
| `can be a second copy` | The new version can be a second copy, as before Sync followed new IDs |
| `another file again` | The new version caused a download that is not needed |
| `No clear answer` | A reply was lost. The run looks for the result and does not repeat the change |

A failed run keeps its directory. `daemon.log` can contain local paths, so do not publish it.
Reproduce the failure in the lab before you change the daemon.

## Clean up

After a skipped cleanup or `Cleanup failed`, run the command again with `--clean RUN-DIRECTORY` and a token of the same account.
It deletes only the recorded ID, and only if the name still matches.
If it reports an unknown ID or a stray item, check that exact name by hand.

## Upkeep

Advance `synced-at` only after a green live run at that revision and green stand-in controls.
Record the revision, sizes, offsets and times. Leave out the account, token and paths.
