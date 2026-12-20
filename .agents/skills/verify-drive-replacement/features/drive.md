# Preview a reconnected folder

The CLI route is `putio-sync --profile PROFILE plan ACCOUNT NAME`.
The [APFS test](../../../../crates/sync-daemon/tests/apfs.rs) enters through `sync-client` IPC.
It substitutes a loopback catalog for the live account and bypasses argument parsing.

1. Check the workflow revision and pinned [Rust toolchain](../../../../rust-toolchain.toml).
   Require a fresh scratch profile, two distinct image UUIDs, account 7, `films` and `music`.
   Each run owns its images, local socket and loopback fixture. Never share a profile or mount.
2. `start` waits for `Command::Snapshot`. Check that the original `films` plan repeats.
   Compare the tree, marker, `config.toml` and `sync.db` around each plan.
3. In `drive_replacement_boundary` → [driver::run](../../../../crates/sync-daemon/tests/apfs/driver.rs) → `scenario`, disconnect the original. Mount the replacement at the same path.
   Require rejection despite matching device number, inode and copied marker.
   Restart the daemon and repeat. Reject resume and planning; preserve the replacement tree.
4. Return the original under a different device number. Resume and require the same plan.
5. `check_nested_volume` mounts an image under `Music`. Require `Select nested volumes separately.`
   No partial plan may escape. After detach, require the original plan and unchanged trees.
   Removing only the device guard must fail with `Music plan crossed a nested volume`.
6. Require both controls to exit 101 with `oracle=passed`. The overwrite control must report `no-clobber: replacement bytes changed`.
   Require `APFS recovery=complete loopback_validations=6` and exit 0 for the candidate.
   Require `APFS holder-control open=detected closed=released` for the harness's own file.
   Require `cleanup=passed images=detached profile=released scratch=removed` for `overwrite`, `nested` and `candidate`.

Retain the hosted logs. A missing control, busy volume, unmatched revision or absent cleanup evidence blocks the claim.
The nested control tests traversal. The [original collision](https://github.com/putdotio/putio-sync-next/actions/runs/50655650503) separately demonstrates the harm of losing volume identity.
