# Sign out one profile

[`putio-sync --profile PROFILE logout`](../../../../crates/putio-sync/src/terminal.rs) sends `Command::Logout`.
The hosted fixture invokes `Auth::desktop(...).logout()` directly.
It uses real [OsVault](../../../../crates/sync-daemon/src/service/auth/vault.rs) entries and synthetic sessions.
No network port, live login, IPC or account token is required.

1. Confirm the checked-out revision, pinned [Rust toolchain](../../../../rust-toolchain.toml) and fresh scratch home.
   Require an isolated default and search list on macOS. On Linux check the Secret Service owner's PID on the private bus.
   Refuse existing profiles and shared stores. Use separate hosted jobs for concurrent runs.
2. Require two empty profiles at distinct canonical paths. Save distinct synthetic entries.
   Verify both in a new process. Distinguish a new client process from a restarted backing store.
3. Run `check-first` before `logout-first` in the control. Require exit 101 with `credential survived logout`.
   An unavailable backend or zero matching tests cannot satisfy this control.
4. Sign out the first profile. In a fresh process require `Failure::Missing` for it and the original second entry.
   Repeat the first logout. Verify the second entry again. Sign out the second and require both missing.
5. Require both entries after GNOME Keyring restarts with a new owner on the same private storage.
   On macOS require a denied read without UI, then both entries after unlock. Record `Unavailable` or `Locked` exactly.
6. Check restored scratch keychain preferences and deletion of the temporary keychain on macOS.
   On Linux check shutdown of the owned keyring and bus. Require scratch cleanup and redacted logs on both platforms.

Keep the run URL and sanitized results after cleanup. Missing phases or a skipped platform block acceptance.
