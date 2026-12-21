use super::*;
use keyring::mock::MockCredential;

const REQUEST: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "1123456789abcdef0123456789abcdef";
const URL: &str = "https://upload.put.io/files/dummy-vault-upload";

fn mock(profile: &Path, account: u64, request: &str, length: u64) -> Location {
    Location::with_entry(profile, account, request, length, |service, _| {
        assert_ne!(service, "io.put.sync");
        Ok(Entry::new_with_credential(Box::<MockCredential>::default()))
    })
    .unwrap()
}

#[test]
fn invalid_scope_is_rejected_before_access() {
    let dir = tempfile::tempdir().unwrap();
    for (account, request, length) in [
        (0, REQUEST, 3),
        (7, &REQUEST[..31], 3),
        (7, "0123456789abcdef0123456789abcdef0", 3),
        (7, "0123456789abcdef0123456789abcdeF", 3),
        (7, "0123456789abcdef0123456789abcdeg", 3),
        (7, REQUEST, u64::MAX),
    ] {
        let result = Location::with_entry(dir.path(), account, request, length, |_, _| {
            panic!("invalid scope reached keyring")
        });
        assert!(matches!(result, Err(Failure::Invalid)));
    }
}

#[test]
fn only_the_original_binding_can_restore_or_remove() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let path = dir.path();
    let slot = mock(path, 7, REQUEST, 3);
    let upload = Upload::restore(URL, 3).unwrap();
    slot.save(&upload).unwrap();
    let saved = slot.entry.get_password().unwrap();
    let alias = mock(&path.join("."), 7, REQUEST, 3);
    alias.entry.set_password(&saved).unwrap();
    assert!(alias.load().unwrap().location() == URL);
    for changed in [
        mock(other.path(), 7, REQUEST, 3),
        mock(path, 8, REQUEST, 3),
        mock(path, 7, OTHER, 3),
        mock(path, 7, REQUEST, 4),
    ] {
        changed.entry.set_password(&saved).unwrap();
        assert!(matches!(changed.load(), Err(Failure::Invalid)));
        assert_eq!(changed.remove(), Err(Failure::Invalid));
        assert_eq!(changed.save(&upload), Err(Failure::Invalid));
        assert!(changed.entry.get_password().unwrap() == saved);
    }
}

#[test]
fn save_never_overwrites_and_removal_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let slot = mock(dir.path(), 7, REQUEST, 0);
    let upload = Upload::restore(URL, 0).unwrap();
    let other = Upload::restore(&format!("{URL}-other"), 0).unwrap();
    assert_eq!(
        slot.save(&Upload::restore(URL, 1).unwrap()),
        Err(Failure::Invalid)
    );
    assert!(matches!(slot.load(), Err(Failure::Missing)));
    slot.save(&upload).unwrap();
    assert!(dir.path().read_dir().unwrap().next().is_none());
    assert_eq!(slot.save(&upload), Err(Failure::Invalid));
    assert_eq!(slot.save(&other), Err(Failure::Invalid));
    assert!(slot.load().unwrap().location() == URL);
    slot.remove().unwrap();
    slot.remove().unwrap();
    assert!(matches!(slot.load(), Err(Failure::Missing)));
    assert!(dir.path().read_dir().unwrap().next().is_none());
}

#[test]
fn malformed_records_and_lookup_errors_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let slot = mock(dir.path(), 7, REQUEST, 3);
    let upload = Upload::restore(URL, 3).unwrap();
    for invalid in [URL.to_owned(), format!("{}{URL}?x", slot.binding)] {
        slot.entry.set_password(&invalid).unwrap();
        assert!(matches!(slot.load(), Err(Failure::Invalid)));
        assert_eq!(slot.save(&upload), Err(Failure::Invalid));
        assert!(slot.entry.get_password().unwrap() == invalid);
    }
    slot.entry
        .get_credential()
        .downcast_ref::<MockCredential>()
        .unwrap()
        .set_error(keyring::Error::PlatformFailure("lookup failed".into()));
    assert_eq!(slot.save(&upload), Err(Failure::Unavailable));
}
