use super::Failure;
use core_foundation::base::{CFTypeRef, TCFType};
use security_framework::base::Error;
use security_framework::os::macos::keychain::{
    KeychainUserInteractionLock, SecKeychain, SecPreferencesDomain,
};

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainGetStatus(keychain: CFTypeRef, status: *mut u32) -> i32;
}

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

pub(super) fn locked(error: &keyring::Error, status: impl FnOnce() -> Option<u32>) -> bool {
    const UNLOCKED: u32 = 1;
    denied(error) && status().is_some_and(|flags| flags & UNLOCKED == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use keyring::macos::decode_error;

    #[test]
    fn denial_requires_positive_lock_evidence() {
        for code in [-25293, -25308, -25315] {
            let error = decode_error(Error::from_code(code));
            assert!(locked(&error, || Some(0b110)));
            assert!(!locked(&error, || Some(0b111)));
            assert!(!locked(&error, || None));
        }
    }

    #[test]
    fn unrelated_failures_do_not_query_the_keychain() {
        for code in [-128, -25291, -25292, -25294, -25295, -25300] {
            let error = decode_error(Error::from_code(code));
            assert!(!locked(&error, || panic!("unexpected status query")));
        }
    }
}
