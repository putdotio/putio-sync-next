use super::Failure;
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use keyring::macos::{MacCredential, decode_error};
use security_framework::base::Error;
use security_framework::os::macos::keychain::{
    KeychainUserInteractionLock, SecKeychain, SecPreferencesDomain,
};
use std::ffi::c_void;
use std::ptr::null_mut;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainGetStatus(keychain: CFTypeRef, status: *mut u32) -> i32;
    fn SecKeychainFindGenericPassword(
        keychain: CFTypeRef,
        service_length: u32,
        service: *const u8,
        account_length: u32,
        account: *const u8,
        password_length: *mut u32,
        password: *mut *mut c_void,
        item: *mut *mut c_void,
    ) -> i32;
    fn SecKeychainItemDelete(item: *mut c_void) -> i32;
}

const UNLOCKED: u32 = 1;

/// The Keychain opens no dialog while the result lives. `None` when dialogs are already off.
pub(super) fn quiet() -> Result<Option<KeychainUserInteractionLock>, Failure> {
    SecKeychain::user_interaction_allowed()
        .and_then(|allowed| {
            allowed
                .then(SecKeychain::disable_user_interaction)
                .transpose()
        })
        .map_err(|_| Failure::Unavailable)
}

pub(super) fn user_status() -> Option<u32> {
    let keychain = SecKeychain::default_for_domain(SecPreferencesDomain::User).ok()?;
    let mut status = 0;
    // SAFETY: The retained user keychain outlives the call and status is writable.
    let result = unsafe { SecKeychainGetStatus(keychain.as_CFTypeRef(), &mut status) };
    (result == 0).then_some(status)
}

pub(super) fn denied(error: &keyring::Error) -> bool {
    const AUTH_FAILED: i32 = -25293;
    const INTERACTION_NOT_ALLOWED: i32 = -25308;
    const INTERACTION_REQUIRED: i32 = -25315;
    let keyring::Error::PlatformFailure(cause) = error else {
        return false;
    };
    matches!(
        cause.downcast_ref::<Error>().map(|error| error.code()),
        Some(AUTH_FAILED | INTERACTION_NOT_ALLOWED | INTERACTION_REQUIRED)
    )
}

/// macOS gives the same error for a locked Keychain and for an entry of another build.
pub(super) fn failure(error: &keyring::Error, status: impl FnOnce() -> Option<u32>) -> Failure {
    if !denied(error) {
        return Failure::Unavailable;
    }
    match status() {
        Some(flags) if flags & UNLOCKED == 0 => Failure::Locked,
        Some(_) => Failure::Unreadable,
        None => Failure::Unavailable,
    }
}

/// `None` for the entries of tests.
fn item(entry: &keyring::Entry) -> Option<&MacCredential> {
    entry.get_credential().downcast_ref()
}

/// Save without a dialog. An entry of another build cannot be changed, so a new one replaces it.
pub(super) fn save(entry: &keyring::Entry, text: &str) -> Result<(), Failure> {
    let _quiet = quiet()?;
    let Err(error) = entry.set_password(text) else {
        return Ok(());
    };
    // The error of a save can hide why the present entry stays as it is.
    match (entry.get_password().map_err(Failure::from), item(entry)) {
        (Err(Failure::Unreadable), Some(item)) => delete(item)?,
        (Err(Failure::Locked), _) => return Err(Failure::Locked),
        _ => return Err(error.into()),
    }
    Ok(entry.set_password(text)?)
}

/// Remove without a dialog.
pub(super) fn remove(entry: &keyring::Entry) -> Result<(), Failure> {
    let _quiet = quiet()?;
    match item(entry) {
        Some(item) => delete(item),
        None => Ok(entry.delete_credential()?),
    }
}

/// Delete this entry without reading it. That also works when another build saved it.
fn delete(item: &MacCredential) -> Result<(), Failure> {
    let length = |text: &str| u32::try_from(text.len()).map_err(|_| Failure::Invalid);
    let (service, account) = (&item.service, &item.account);
    let keychain = SecKeychain::default_for_domain(SecPreferencesDomain::User)
        .map_err(|error| Failure::from(decode_error(error)))?;
    let mut found = null_mut();
    // SAFETY: The keychain and both texts outlive the call. Without outputs for the password, it
    // reads only the attributes. `found` is writable.
    let result = unsafe {
        SecKeychainFindGenericPassword(
            keychain.as_CFTypeRef(),
            length(service)?,
            service.as_ptr(),
            length(account)?,
            account.as_ptr(),
            null_mut(),
            null_mut(),
            &mut found,
        )
    };
    if result != 0 {
        return Err(decode_error(Error::from_code(result)).into());
    }
    // SAFETY: A successful search returns one retained item.
    let found = unsafe { CFType::wrap_under_create_rule(found) };
    if user_status().is_some_and(|flags| flags & UNLOCKED == 0) {
        return Err(Failure::Locked);
    }
    // SAFETY: The retained item outlives the call.
    match unsafe { SecKeychainItemDelete(found.as_CFTypeRef().cast_mut()) } {
        0 => Ok(()),
        _ => Err(Failure::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{OsVault, Vault};
    use super::*;
    use keyring::credential::CredentialApi;
    use putio_sdk::{AccessToken, Session};
    use std::sync::Mutex;

    /// Notes for each call whether the Keychain could open a dialog. It never uses a Keychain.
    #[derive(Default)]
    struct Probe(Mutex<Vec<(&'static str, bool)>>);

    impl Probe {
        fn note(&self, call: &'static str) -> keyring::Error {
            let allowed = SecKeychain::user_interaction_allowed().unwrap();
            self.0.lock().unwrap().push((call, allowed));
            keyring::Error::NoEntry
        }
    }

    impl CredentialApi for Probe {
        fn set_secret(&self, _: &[u8]) -> keyring::Result<()> {
            Err(self.note("set"))
        }

        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            Err(self.note("get"))
        }

        fn delete_credential(&self) -> keyring::Result<()> {
            Err(self.note("delete"))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Whether dialogs are allowed is a setting of the whole process, so this test runs alone in one.
    #[test]
    fn no_vault_call_can_open_a_dialog() {
        const ALONE: &str = "SYNC_DIALOG_PROBE";
        if std::env::var_os(ALONE).is_none() {
            let name = "service::auth::vault::macos::tests::no_vault_call_can_open_a_dialog";
            let mut probe = std::process::Command::new(std::env::current_exe().unwrap());
            let probe = probe.args(["--exact", name]).env(ALONE, "1").output();
            let text = String::from_utf8(probe.unwrap().stdout).unwrap();
            assert!(text.contains("test result: ok. 1 passed"), "{text}");
            return;
        }
        let allowed = || SecKeychain::user_interaction_allowed().unwrap();
        assert!(allowed());
        let guard = quiet().unwrap();
        assert!(!allowed());
        assert!(quiet().unwrap().is_none());
        drop(guard);

        let entry = keyring::Entry::new_with_credential(Box::new(Probe::default()));
        let vault = OsVault(entry);
        let session = Session {
            user_id: 7,
            token_id: 8,
        };
        let token = AccessToken::new("synthetic".into()).unwrap();
        assert_eq!(vault.load_quietly().err(), Some(Failure::Missing));
        assert_eq!(vault.load().err(), Some(Failure::Missing));
        assert_eq!(vault.save(&session, &token), Err(Failure::Missing));
        assert_eq!(vault.remove(), Ok(()));
        assert!(allowed());
        let probe = vault.0.get_credential().downcast_ref::<Probe>().unwrap();
        let calls = ["get", "get", "set", "get", "delete"];
        assert_eq!(*probe.0.lock().unwrap(), calls.map(|call| (call, false)));
    }

    #[test]
    fn a_denial_is_a_lock_or_an_entry_of_another_build() {
        for code in [-25293, -25308, -25315] {
            let error = decode_error(Error::from_code(code));
            assert_eq!(failure(&error, || Some(0b110)), Failure::Locked);
            assert_eq!(failure(&error, || Some(0b111)), Failure::Unreadable);
            assert_eq!(failure(&error, || None), Failure::Unavailable);
        }
    }

    #[test]
    fn unrelated_failures_do_not_query_the_keychain() {
        for code in [-128, -25291, -25292, -25294, -25295, -25300] {
            let error = decode_error(Error::from_code(code));
            let failure = failure(&error, || panic!("unexpected status query"));
            assert_eq!(failure, Failure::Unavailable);
        }
    }
}
