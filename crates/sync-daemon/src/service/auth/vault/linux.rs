use super::Failure;
use dbus_secret_service::{EncryptionType, SecretService};
use keyring::secret_service::SsCredential;
use std::collections::HashMap;
use std::time::Duration;

const CONNECT: Duration = Duration::from_secs(2);

/// To read a locked item opens a password dialog, so look for one first.
pub(super) fn require_unlocked(entry: &keyring::Entry) -> Result<(), Failure> {
    let Some(credential) = entry.get_credential().downcast_ref::<SsCredential>() else {
        return Ok(());
    };
    let attributes: HashMap<&str, &str> = ["target", "service", "username"]
        .into_iter()
        .filter_map(|key| Some((key, credential.attributes.get(key)?.as_str())))
        .collect();
    let service = SecretService::connect_with_connection_timeout(EncryptionType::Plain, CONNECT)
        .map_err(|_| Failure::Unavailable)?;
    let found = service
        .search_items(attributes)
        .map_err(|_| Failure::Unavailable)?;
    if found.locked.is_empty() {
        Ok(())
    } else {
        Err(Failure::Locked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::process::Command;
    use std::time::Instant;

    const CHILD: &str = "SYNC_TEST_SILENT_BUS";

    /// The bus address is process-wide, so the read runs in a child process.
    #[test]
    fn a_silent_bus_ends_a_quiet_read() {
        if std::env::var_os(CHILD).is_some() {
            let credential = SsCredential::new_with_target(None, "io.put.sync", "/p").unwrap();
            let entry = keyring::Entry::new_with_credential(Box::new(credential));
            assert_eq!(require_unlocked(&entry), Err(Failure::Unavailable));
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
