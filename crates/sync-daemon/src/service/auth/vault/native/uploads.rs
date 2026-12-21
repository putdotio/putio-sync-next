use super::{ALICE, BOB, Failure, upload::Location};
use putio_sdk::Upload;
use std::path::Path;

fn slots(first: &Path, second: &Path) -> [(Location, Upload); 4] {
    let request = "0123456789abcdef0123456789abcdef";
    let other = "1123456789abcdef0123456789abcdef";
    [
        (first, ALICE.user_id, request, "first"),
        (second, ALICE.user_id, request, "profile"),
        (first, BOB.user_id, request, "account"),
        (first, ALICE.user_id, other, "request"),
    ]
    .map(|(profile, account, id, name)| {
        let url = format!("https://upload.put.io/files/dummy-vault-{name}");
        (
            Location::open(profile, account, id, 3).unwrap(),
            Upload::restore(&url, 3).unwrap(),
        )
    })
}

pub(super) fn save(first: &Path, second: &Path) {
    for (slot, upload) in slots(first, second) {
        assert!(matches!(slot.load(), Err(Failure::Missing)));
        slot.save(&upload).unwrap();
    }
}

pub(super) fn locked(first: &Path, second: &Path) {
    let [(slot, _), ..] = slots(first, second);
    let replacement =
        Upload::restore("https://upload.put.io/files/dummy-vault-replacement", 3).unwrap();
    match slot.load() {
        Ok(_) => panic!("upload location readable while expecting a lock"),
        Err(error) => assert_eq!(error, Failure::Locked),
    }
    assert_eq!(slot.save(&replacement), Err(Failure::Locked));
    assert_eq!(slot.remove(), Err(Failure::Locked));
}

pub(super) fn reload_and_remove_first(first: &Path, second: &Path) {
    let entries = slots(first, second);
    for (slot, upload) in &entries {
        assert!(slot.load().unwrap().location() == upload.location());
    }
    let [(target, _), ..] = entries;
    target.remove().unwrap();
}

pub(super) fn cleanup(first: &Path, second: &Path) {
    let [(target, _), others @ ..] = slots(first, second);
    assert!(matches!(target.load(), Err(Failure::Missing)));
    target.remove().unwrap();
    for (slot, upload) in others {
        assert!(slot.load().unwrap().location() == upload.location());
        slot.remove().unwrap();
    }
}

pub(super) fn empty(first: &Path, second: &Path) {
    for (slot, _) in slots(first, second) {
        assert!(matches!(slot.load(), Err(Failure::Missing)));
    }
}
