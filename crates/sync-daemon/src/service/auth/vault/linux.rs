use super::Failure;
use dbus_secret_service::{EncryptionType, SecretService};
use keyring::secret_service::SsCredential;
use std::collections::HashMap;

/// To read a locked item opens a password dialog, so look for one first.
pub(super) fn require_unlocked(entry: &keyring::Entry) -> Result<(), Failure> {
    let Some(credential) = entry.get_credential().downcast_ref::<SsCredential>() else {
        return Ok(());
    };
    let attributes: HashMap<&str, &str> = ["target", "service", "username"]
        .into_iter()
        .filter_map(|key| Some((key, credential.attributes.get(key)?.as_str())))
        .collect();
    let service =
        SecretService::connect(EncryptionType::Plain).map_err(|_| Failure::Unavailable)?;
    let found = service
        .search_items(attributes)
        .map_err(|_| Failure::Unavailable)?;
    if found.locked.is_empty() {
        Ok(())
    } else {
        Err(Failure::Locked)
    }
}
