use super::Failure;
use dbus_secret_service::{EncryptionType, SecretService};
use keyring::secret_service::SsCredential;
use std::collections::HashMap;
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(2);
/// A client waits 60 seconds for its answer.
const DIALOG: u64 = 50;

fn connect() -> Result<SecretService, Failure> {
    SecretService::connect_with_connection_timeout(EncryptionType::Plain, CONNECT)
        .map_err(|_| Failure::Absent)
}

/// Open the keyring that gets a new item. A closed one shows a password dialog if the system can.
pub(super) fn open(entry: &keyring::Entry) -> Result<(), Failure> {
    if !entry.get_credential().is::<SsCredential>() {
        // The store of the lab.
        return match entry.get_password() {
            Err(error @ keyring::Error::NoStorageAccess(_)) => Err(error.into()),
            _ => Ok(()),
        };
    }
    // Only this one gives up on a silent bus.
    connect()?;
    let service = SecretService::connect_with_max_prompt_timeout(EncryptionType::Plain, DIALOG)
        .map_err(|_| Failure::Absent)?;
    let open = || {
        let keyring = service.get_default_collection()?;
        if keyring.is_locked()? {
            keyring.unlock()?;
        }
        Ok::<_, dbus_secret_service::Error>(())
    };
    open().map_err(|_| Failure::Locked)
}

/// To read a locked item opens a password dialog, so look for one first.
pub(super) fn require_unlocked(entry: &keyring::Entry) -> Result<(), Failure> {
    match search(entry)? {
        Some(Matches { locked: true, .. }) => Err(Failure::Locked),
        _ => Ok(()),
    }
}

/// What a failed removal leaves. A closed keyring does not have to show its items.
pub(super) fn left(entry: &keyring::Entry, failure: Failure) -> Failure {
    after_delete(search(entry), failure)
}

struct Matches {
    locked: bool,
    unlocked: bool,
}

fn after_delete(found: Result<Option<Matches>, Failure>, failure: Failure) -> Failure {
    match found {
        Ok(Some(Matches { unlocked: true, .. })) => Failure::StillSaved,
        Ok(Some(Matches { locked: true, .. })) => Failure::Locked,
        Ok(Some(_)) => Failure::Unseen,
        Ok(None) => failure,
        Err(error) => error,
    }
}

/// `None` in the lab, which has another store.
fn search(entry: &keyring::Entry) -> Result<Option<Matches>, Failure> {
    let Some(credential) = entry.get_credential().downcast_ref::<SsCredential>() else {
        return Ok(None);
    };
    let attributes: HashMap<&str, &str> = ["target", "service", "username"]
        .into_iter()
        .filter_map(|key| Some((key, credential.attributes.get(key)?.as_str())))
        .collect();
    let service = connect()?;
    let found = service
        .search_items(attributes)
        .map_err(|_| Failure::SearchFailed)?;
    Ok(Some(Matches {
        locked: !found.locked.is_empty(),
        unlocked: !found.unlocked.is_empty(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::process::Command;
    use std::time::Instant;

    const CHILD: &str = "SYNC_TEST_SILENT_BUS";

    #[test]
    fn failed_delete_reports_an_unlocked_sign_in_that_remains() {
        for failure in [Failure::Locked, Failure::Unavailable] {
            let found = Matches {
                locked: false,
                unlocked: true,
            };
            let left = after_delete(Ok(Some(found)), failure);
            assert_eq!(
                crate::service::auth::logout_failure(left),
                "The saved credential is still in secure storage. Run \"putio-sync logout\" again."
            );
        }
    }

    #[test]
    fn failed_search_cannot_confirm_a_saved_sign_in() {
        let left = after_delete(Err(Failure::SearchFailed), Failure::Locked);
        assert_eq!(
            crate::service::auth::logout_failure(left),
            "Sync could not check whether your sign-in is still saved. Run \"putio-sync logout\" again."
        );
    }

    /// The bus address is process-wide, so the read runs in a child process.
    #[test]
    fn a_silent_bus_ends_a_quiet_read() {
        if std::env::var_os(CHILD).is_some() {
            let credential = SsCredential::new_with_target(None, "io.put.sync", "/p").unwrap();
            let entry = keyring::Entry::new_with_credential(Box::new(credential));
            let read = require_unlocked(&entry).unwrap_err();
            assert_eq!(read, Failure::Absent);
            assert_eq!(open(&entry), Err(read));
            let advice = crate::service::auth::storage(read).to_string();
            assert!(advice.contains("Check that your session bus is running."));
            assert!(advice.contains("If you have no keyring, install gnome-keyring."));
            let left = after_delete(Err(read), Failure::Locked);
            assert_eq!(
                crate::service::auth::logout_failure(left),
                "Sync cannot reach your keyring. Check that your session bus is running. When the keyring is available, run \"putio-sync logout\" again."
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let bus = dir.path().join("bus");
        let _silent = UnixListener::bind(&bus).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "service::auth::vault::linux::tests::a_silent_bus_ends_a_quiet_read",
            ])
            .env_clear()
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus.display()),
            )
            .env(CHILD, "1")
            .spawn()
            .unwrap();
        let end = Instant::now() + CONNECT * 5;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= end {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.expect("the read never ended").success());
    }
}
