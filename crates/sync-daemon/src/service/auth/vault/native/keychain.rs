use super::driver::{Check, UNLOCK, command, finish, phase, reload_and_logout, run, test_with};
use super::{ALICE, BOB, Failure, ONE, OsVault, SignIn, TWO, Vault, absent, logout, macos, open};
use super::{sign_in, verify};
use keyring::credential::CredentialApi;
use security_framework::os::macos::keychain::SecKeychain;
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

fn restricted_item(root: &Path, path: &str) -> Check {
    let denied = root.join("denied");
    std::fs::create_dir(&denied).map_err(|_| "create restricted profile")?;
    let account = denied.to_str().ok_or("invalid restricted profile path")?;
    security(
        root,
        "add-generic-password",
        &[
            "-a",
            account,
            "-s",
            "io.put.sync",
            "-T",
            "/usr/bin/security",
            "-w",
            "9:53:dummy-vault-restricted",
            path,
        ],
    )?;
    phase(root, "denied")?;
    security(
        root,
        "delete-generic-password",
        &["-a", account, "-s", "io.put.sync", path],
    )?;
    Ok(())
}

/// Two ad hoc builds are two programs for the Keychain, as before and after an update.
fn updated_build(root: &Path) -> Check {
    for name in ["replaced", "forgotten"] {
        std::fs::create_dir(root.join(name)).map_err(|_| "create profile of two builds")?;
    }
    let earlier = std::env::current_exe().map_err(|_| "find daemon test")?;
    let later = root.join("later-build");
    std::fs::copy(&earlier, &later).map_err(|_| "copy daemon test")?;
    let sign = ["--force", "--sign", "-", "--identifier", "later-build"];
    let mut codesign = command(root, "/usr/bin/codesign");
    let (status, _) = run(root, "codesign", codesign.args(sign).arg(&later))?;
    if !status.success() {
        return Err(format!("codesign: {status}"));
    }
    for (program, name) in [
        (&earlier, "build-saves"),
        (&later, "build-cannot-read"),
        (&earlier, "build-still-reads"),
        (&later, "build-acts"),
        (&later, "build-restores"),
    ] {
        test_with(root, program, name, None)?;
    }
    std::fs::remove_file(later).map_err(|_| "remove later build".into())
}

fn roundtrip(root: &Path, path: &str) -> Check<String> {
    security(root, "create-keychain", &["-p", UNLOCK, path])?;
    for name in ["list-keychains", "default-keychain"] {
        security(root, name, &["-d", "user", "-s", path])?;
    }
    security(root, "unlock-keychain", &["-p", UNLOCK, path])?;
    preferences(root, &format!("\"{path}\""))?;
    phase(root, "save")?;
    phase(root, "quiet")?;
    restricted_item(root, path)?;
    updated_build(root)?;
    security(root, "lock-keychain", &[path])?;
    let locked = phase(root, "locked");
    let unlock = security(root, "unlock-keychain", &["-p", UNLOCK, path]).map(drop);
    finish(locked, unlock)?;
    reload_and_logout(root)?;
    Ok(
        "scratch keychain: a later ad hoc build could not read the entry (Unreadable), \
        replaced it at login and removed it at logout without a dialog; \
        unlocked item denial (Unreadable) and locked restore (Locked) \
        without UI or validation requests; restored both after unlock, removed both; \
        scratch preferences restored"
            .into(),
    )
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

/// Notes for each read whether the Keychain could open a dialog.
#[derive(Default)]
struct Probe(std::sync::Mutex<Vec<bool>>);

impl CredentialApi for Probe {
    fn set_secret(&self, _: &[u8]) -> keyring::Result<()> {
        Err(keyring::Error::NoEntry)
    }

    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        let allowed = SecKeychain::user_interaction_allowed().unwrap();
        self.0.lock().unwrap().push(allowed);
        Err(keyring::Error::NoEntry)
    }

    fn delete_credential(&self) -> keyring::Result<()> {
        Err(keyring::Error::NoEntry)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Dialogs are off in every other part of this test. The probe never reads a Keychain.
pub(super) fn expect_quiet_reads() {
    let allow = |allowed| {
        // SAFETY: The call takes a flag and changes only this process.
        assert_eq!(unsafe { SecKeychainSetUserInteractionAllowed(allowed) }, 0);
    };
    let allowed = || SecKeychain::user_interaction_allowed().unwrap();
    allow(1);
    let guard = macos::quiet().unwrap();
    assert!(!allowed());
    drop(guard);
    assert!(allowed());
    let vault = OsVault(keyring::Entry::new_with_credential(Box::new(
        Probe::default(),
    )));
    assert_eq!(vault.load_quietly().err(), Some(Failure::Missing));
    assert!(allowed());
    assert_eq!(vault.load().err(), Some(Failure::Missing));
    let probe = vault.0.get_credential().downcast_ref::<Probe>().unwrap();
    assert_eq!(*probe.0.lock().unwrap(), [false, false]);
    allow(0);
}

pub(super) struct Scratch(Keychain);

impl Scratch {
    pub(super) fn open(root: &Path, locked: bool) -> Self {
        const USER_DOMAIN: i32 = 0;
        let mut handle = std::ptr::null();
        let mut path = [0; 1024];
        let mut length = u32::try_from(path.len()).unwrap();
        // SAFETY: The outputs point to live storage and the buffer length is its capacity.
        unsafe {
            assert_eq!(SecKeychainSetUserInteractionAllowed(0), 0);
            assert!(!SecKeychain::user_interaction_allowed().unwrap());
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

    fn expect_locked(&self, locked: bool) {
        const UNLOCKED: u32 = 1;
        let mut status = 0;
        // SAFETY: The retained keychain outlives this call and status is writable.
        assert_eq!(unsafe { SecKeychainGetStatus(self.0, &mut status) }, 0);
        assert_eq!(status & UNLOCKED == 0, locked);
    }

    pub(super) fn expect_denial(&self, vault: OsVault, failure: Failure) {
        assert!(matches!(vault.0.get_password(), Err(error) if macos::denied(&error)));
        sign_in(vault, SignIn::FailedRestore(failure));
        assert!(!SecKeychain::user_interaction_allowed().unwrap());
        self.expect_locked(failure == Failure::Locked);
    }

    /// Dialogs are allowed here, so a call that opens one hangs until the deadline of the phase.
    pub(super) fn other_build(&self, root: &Path, phase: &str) {
        // SAFETY: The call takes a flag and changes only this process.
        assert_eq!(unsafe { SecKeychainSetUserInteractionAllowed(1) }, 0);
        let replaced = root.join("replaced");
        let forgotten = root.join("forgotten");
        let (a, b) = (open(&replaced), open(&forgotten));
        match phase {
            "build-saves" => {
                sign_in(a, SignIn::Save(ONE, &ALICE));
                sign_in(b, SignIn::Save(TWO, &BOB));
            }
            "build-cannot-read" => {
                assert_eq!(a.load_quietly().err(), Some(Failure::Unreadable));
                let quiet = macos::quiet().unwrap();
                assert!(a.0.set_password("other").is_err(), "a plain save works");
                assert!(a.0.delete_credential().is_err(), "a plain removal works");
                drop(quiet);
                sign_in(a, SignIn::FailedRestore(Failure::Unreadable));
                self.expect_item(&replaced, true);
            }
            "build-still-reads" => {
                verify(&a, &ALICE, ONE);
                verify(&b, &BOB, TWO);
            }
            "build-acts" => {
                sign_in(a, SignIn::Save(TWO, &BOB));
                self.expect_item(&forgotten, true);
                assert_eq!(b.load().err(), Some(Failure::Unreadable));
                b.remove().unwrap();
                self.expect_item(&forgotten, false);
                b.remove().unwrap();
            }
            "build-restores" => {
                absent(&b);
                logout(sign_in(a, SignIn::Restore(TWO, &BOB)));
                self.expect_item(&replaced, false);
            }
            _ => panic!("unknown native vault phase"),
        }
        assert!(SecKeychain::user_interaction_allowed().unwrap());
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
