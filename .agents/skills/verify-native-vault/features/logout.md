# Restore two profiles and sign out one

The [CLI](../../../../crates/putio-sync/src/terminal.rs) sends `Command::Restore` and `Command::Logout`.
The [hosted fixture](../../../../crates/sync-daemon/src/service/auth/vault/native.rs) calls daemon `Auth` methods directly in fresh test processes.
It uses real [OsVault](../../../../crates/sync-daemon/src/service/auth/vault.rs) entries and synthetic identities.
The [loopback TLS server](../../../../crates/sync-daemon/src/service/auth/tests.rs) checks the validation route and each profile's token.
Use [dispatch tests](../../../../crates/sync-daemon/src/service/auth/tests/terminal.rs) separately for startup, stop and rate limits.

1. Confirm the checked-out revision, pinned [Rust toolchain](../../../../rust-toolchain.toml) and fresh scratch home.
   Require an isolated default and search list on macOS. On Linux check the Secret Service owner's PID on the private bus.
   Refuse existing profiles and shared stores. Use separate hosted jobs for concurrent runs.
2. Start with two empty profiles at distinct canonical paths. Validate and save each identity through `Auth::authenticate`.
3. Require failed restore to leave the account signed out. Denied and missing entries must send zero validation requests.
   - [macOS](../../../../crates/sync-daemon/src/service/auth/vault/native/keychain.rs): disable interaction. Require `Unavailable` for an access-restricted item while unlocked, then `Locked` for the locked Keychain. Unlock it.
   - [Linux](../../../../crates/sync-daemon/src/service/auth/vault/native/secret_service.rs): exclude display access and bus activation. Confirm the login collection stays locked across restore and require `Locked`. Restart and unlock with a new owner on the same private storage.
4. Check the [driver controls](../../../../crates/sync-daemon/src/service/auth/vault/native/driver.rs). Require exit 101 and the exact reason for each.
   - `changed-token`: `restore rejected changed identity`. Then require `reload` to restore both original sessions.
   - `check-first` before logout: `credential survived logout`. A backend failure or zero matching tests fails the check.
5. Sign out the first active session. Require account reset, `Failure::Missing` on restore and successful restore of the second profile.
   Repeat the first logout. Verify the second entry again. Sign out the second and require both missing.
6. Check restored scratch keychain preferences and deletion of the temporary keychain on macOS.
   On Linux check shutdown of the owned keyring and bus. Require scratch cleanup and redacted logs on both platforms.

Keep the run URL and sanitized results after cleanup. Missing phases or a skipped platform block acceptance.

## Terminal account switch

On Linux or macOS, run the [CLI journey](../../../../crates/sync-daemon/src/service/auth/tests/terminal.rs) with its in-memory vault:

```sh
cargo test --frozen -p sync-daemon --bin sync-daemon terminal_link_confirm_switch_and_logout
```

Require the link prompt and correct account confirmation across short reads. Reject any synthetic credential in the transcript.
Apply the folder choice for account 7, preview again and sign out. Account 8 must neither see the folder nor apply the stale confirmation.
After logout, check that settings survived and `sync.db` contains neither the credential nor the link code.
