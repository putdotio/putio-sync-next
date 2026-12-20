use super::driver::{Check, UNLOCK, command, finish, phase, reload_and_logout, run};
use std::ffi::c_void;
use std::path::Path;
use std::ptr::null_mut;

fn security(root: &Path, name: &str, args: &[&str]) -> Check<String> {
    let (status, text) = run(
        root,
        name,
        command(root, "/usr/bin/security").arg(name).args(args),
    )?;
    if status.success() {
        return Ok(text.trim().to_owned());
    }
    if name == "default-keychain"
        && args == ["-d", "user"]
        && status.code() == Some(1)
        && text
            .trim()
            .ends_with("A default keychain could not be found.")
    {
        return Ok(String::new());
    }
    Err(format!("security {name}: {status}"))
}

pub(super) fn preferences(root: &Path, expected: &str) -> Check {
    for name in ["default-keychain", "list-keychains"] {
        if security(root, name, &["-d", "user"])? != expected {
            return Err(format!("unexpected scratch {name}"));
        }
    }
    Ok(())
}

fn roundtrip(root: &Path, path: &str) -> Check<String> {
    security(root, "create-keychain", &["-p", UNLOCK, path])?;
    for name in ["list-keychains", "default-keychain"] {
        security(root, name, &["-d", "user", "-s", path])?;
    }
    security(root, "unlock-keychain", &["-p", UNLOCK, path])?;
    preferences(root, &format!("\"{path}\""))?;
    phase(root, "save")?;
    security(root, "lock-keychain", &[path])?;
    let locked = phase(root, "locked");
    let unlock = security(root, "unlock-keychain", &["-p", UNLOCK, path]).map(drop);
    let text = finish(locked, unlock)?;
    let reason = ["Locked", "Unavailable"]
        .into_iter()
        .find(|reason| text.contains(&format!("locked read denied: {reason}")))
        .ok_or("missing locked read result")?;
    reload_and_logout(root)?;
    Ok(format!(
        "scratch keychain: two items verified, locked read denied without UI ({reason}), unlocked, both items removed; scratch preferences restored"
    ))
}

pub(super) fn exercise(root: &Path) -> Check<String> {
    for name in ["Keychains", "Preferences"] {
        std::fs::create_dir_all(root.join("Library").join(name))
            .map_err(|_| "create scratch Library")?;
    }
    preferences(root, "")?;
    let keychain = root.join("isolated.keychain-db");
    let path = keychain.to_str().ok_or("invalid keychain path")?;
    let mut result = roundtrip(root, path);
    for name in ["list-keychains", "default-keychain"] {
        result = finish(
            result,
            security(root, name, &["-d", "user", "-s"]).map(drop),
        );
    }
    if keychain.is_file() {
        result = finish(result, security(root, "delete-keychain", &[path]).map(drop));
    }
    result = finish(result, preferences(root, ""));
    if !matches!(keychain.try_exists(), Ok(false)) {
        return finish(result, Err("keychain file remains".into()));
    }
    result
}

type Keychain = *const c_void;

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecKeychainSetUserInteractionAllowed(allowed: u8) -> i32;
    fn SecKeychainGetUserInteractionAllowed(allowed: *mut u8) -> i32;
    fn SecKeychainCopyDomainDefault(domain: i32, keychain: *mut Keychain) -> i32;
    fn SecKeychainGetPath(keychain: Keychain, length: *mut u32, path: *mut u8) -> i32;
    fn SecKeychainGetStatus(keychain: Keychain, status: *mut u32) -> i32;
    fn SecKeychainFindGenericPassword(
        keychain: Keychain,
        service_length: u32,
        service: *const u8,
        account_length: u32,
        account: *const u8,
        password_length: *mut u32,
        password: *mut *mut c_void,
        item: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const c_void);
}

pub(super) struct Scratch(Keychain);

impl Scratch {
    pub(super) fn open(root: &Path, locked: bool) -> Self {
        const USER_DOMAIN: i32 = 0;
        let mut allowed = 1;
        let mut handle = std::ptr::null();
        let mut path = [0; 1024];
        let mut length = u32::try_from(path.len()).unwrap();
        // SAFETY: The outputs point to live storage and the buffer length is its capacity.
        unsafe {
            assert_eq!(SecKeychainSetUserInteractionAllowed(0), 0);
            assert_eq!(SecKeychainGetUserInteractionAllowed(&mut allowed), 0);
            assert_eq!(allowed, 0);
            assert_eq!(SecKeychainCopyDomainDefault(USER_DOMAIN, &mut handle), 0);
            assert!(!handle.is_null());
            let store = Self(handle);
            assert_eq!(
                SecKeychainGetPath(handle, &mut length, path.as_mut_ptr()),
                0
            );
            assert!(
                &path[..length as usize]
                    == root
                        .join("isolated.keychain-db")
                        .as_os_str()
                        .as_encoded_bytes()
            );
            store.expect_locked(locked);
            store
        }
    }

    pub(super) fn expect_locked(&self, locked: bool) {
        const UNLOCKED: u32 = 1;
        let mut status = 0;
        // SAFETY: The retained keychain outlives this call and status is writable.
        assert_eq!(unsafe { SecKeychainGetStatus(self.0, &mut status) }, 0);
        assert_eq!(status & UNLOCKED == 0, locked);
    }

    pub(super) fn expect_item(&self, profile: &Path, present: bool) {
        const NOT_FOUND: i32 = -25300;
        let service = b"io.put.sync";
        let account = profile.as_os_str().as_encoded_bytes();
        // SAFETY: Both slices live through the call. Null optional outputs request metadata only.
        let result = unsafe {
            SecKeychainFindGenericPassword(
                self.0,
                service.len().try_into().unwrap(),
                service.as_ptr(),
                account.len().try_into().unwrap(),
                account.as_ptr(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        assert_eq!(result, if present { 0 } else { NOT_FOUND });
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // SAFETY: CopyDomainDefault returned one retained reference owned by this value.
        unsafe { CFRelease(self.0) }
    }
}
