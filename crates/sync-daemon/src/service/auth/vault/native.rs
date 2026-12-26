use super::super::{Auth, changed, storage, tests::validation};
use super::*;
use crate::service::auth::transport::restart;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;
use std::{env, fs};

mod driver;
#[cfg(target_os = "macos")]
mod keychain;
#[cfg(target_os = "linux")]
mod secret_service;
mod uploads;

fn hosted_only() {
    assert_eq!(option_env!("SYNC_BUILD_NATIVE_VAULT"), Some("isolated"));
    assert_eq!(env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    assert_eq!(
        env::var("GITHUB_REPOSITORY").as_deref(),
        Ok("putdotio/putio-sync-next")
    );
    assert_eq!(env::var("SYNC_NATIVE_VAULT").as_deref(), Ok("isolated"));
    let os = if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    };
    assert_eq!(env::var("RUNNER_OS").as_deref(), Ok(os));
    // SAFETY: geteuid takes no arguments and has no preconditions.
    assert_ne!(unsafe { nix::libc::geteuid() }, 0);
}

#[test]
#[ignore = "requires the isolated native vault workflow"]
fn hosted() -> Result<(), String> {
    hosted_only();
    let temp = fs::canonicalize(env::var_os("RUNNER_TEMP").unwrap()).unwrap();
    let scratch = tempfile::Builder::new()
        .prefix("vault-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(temp)
        .unwrap();
    let root = scratch.path();
    for name in ["first", "second"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    #[cfg(target_os = "macos")]
    let result = keychain::exercise(root);
    #[cfg(target_os = "linux")]
    let result = secret_service::exercise(root);
    let path = root.to_owned();
    let cleanup = scratch
        .close()
        .map_err(|_| "remove private home".to_owned());
    let proof = driver::finish(result, cleanup)?;
    assert!(!path.try_exists().unwrap());
    println!("native-vault: {proof}");
    println!(
        "native-vault: fresh daemon test processes restored both profiles via Auth::restore and loopback TLS; changed token identity rejected"
    );
    println!(
        "native-vault: skipped logout rejected; first logout and repeat preserved second; both absent after final logout"
    );
    println!(
        "native-vault: locked upload locations refused read, overwrite and removal; fresh processes restored upload locations; scoped removal preserved other profiles, accounts and requests; all locations removed"
    );
    println!(
        "native-vault: fresh process restored upload from native storage; bounds 2..6; HEAD offset 4; five remaining bytes confirmed; location removed"
    );
    println!("native-vault: cleanup complete; diagnostics clean");
    Ok(())
}

#[cfg(target_os = "macos")]
fn check_store(root: &Path) {
    let keychain = root.join("isolated.keychain-db");
    assert!(keychain.symlink_metadata().unwrap().is_file());
    keychain::preferences(root, &format!("\"{}\"", keychain.display())).unwrap();
}

#[cfg(target_os = "linux")]
fn check_store(root: &Path) {
    use std::os::unix::fs::FileTypeExt;
    let bus = root.join("bus");
    assert!(bus.symlink_metadata().unwrap().file_type().is_socket());
    assert!(
        env::var("DBUS_SESSION_BUS_ADDRESS").unwrap() == format!("unix:path={}", bus.display())
    );
    assert!(Path::new(&env::var_os("XDG_RUNTIME_DIR").unwrap()) == root);
    for name in ["DISPLAY", "WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP"] {
        assert!(env::var_os(name).is_none());
    }
}

fn open(profile: &Path) -> OsVault {
    assert!(profile.symlink_metadata().unwrap().is_dir());
    let vault = OsVault::open(profile).unwrap();
    #[cfg(target_os = "macos")]
    assert!(
        vault
            .0
            .get_credential()
            .is::<keyring::macos::MacCredential>()
    );
    #[cfg(target_os = "linux")]
    assert!(
        vault
            .0
            .get_credential()
            .is::<keyring::secret_service::SsCredential>()
    );
    vault
}

fn absent(vault: &OsVault) {
    match vault.load() {
        Err(Failure::Missing) => (),
        Err(error) => panic!("vault lookup failed: {error:?}"),
        Ok(_) => panic!("credential survived logout"),
    }
}

fn verify(vault: &OsVault, expected: &Session, value: &str) {
    let (session, token) = vault.load().unwrap();
    assert!(
        session == *expected && token.expose() == value,
        "wrong profile credential"
    );
}

enum SignIn {
    Save(&'static str, &'static Session),
    Restore(&'static str, &'static Session),
    FailedRestore(Failure),
}

fn sign_in(vault: OsVault, attempt: SignIn) -> Auth {
    let expected = match attempt {
        SignIn::Save(token, session) | SignIn::Restore(token, session) => Some((token, session)),
        SignIn::FailedRestore(_) => None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (auth, result) = validation(expected, |transport| {
        let mut auth = Auth::new(transport, Some(Box::new(vault)));
        assert_eq!(auth.account(), None);
        let result = runtime.block_on(async {
            match attempt {
                SignIn::Save(token, _) => {
                    auth.authenticate(AccessToken::new(token.into()).unwrap(), None)
                        .await
                }
                SignIn::Restore(..) | SignIn::FailedRestore(_) => {
                    auth.restore(Instant::now()).await
                }
            }
        });
        (auth, result)
    });
    match attempt {
        SignIn::Save(_, session) | SignIn::Restore(_, session) => {
            if let Err(error) = result {
                assert_eq!(auth.account(), None);
                assert!(error.to_string() == changed().to_string());
                panic!("restore rejected changed identity");
            }
            assert_eq!(auth.account(), Some(session.user_id));
        }
        SignIn::FailedRestore(failure) => {
            assert!(result.unwrap_err().to_string() == storage(failure).to_string());
            assert_eq!(auth.account(), None);
        }
    }
    auth
}

fn logout(mut auth: Auth) {
    auth.logout().unwrap();
    assert_eq!(auth.account(), None);
    assert!(matches!(
        auth.vault().unwrap().load(),
        Err(Failure::Missing)
    ));
}

fn mock_vault() -> OsVault {
    OsVault(keyring::Entry::new_with_credential(Box::new(
        keyring::mock::MockCredential::default(),
    )))
}

const ALICE: Session = Session {
    user_id: 7,
    token_id: 42,
};
const ONE: &str = "dummy-vault-first:one";
const BOB: Session = Session {
    user_id: 8,
    token_id: 52,
};
const TWO: &str = "dummy-vault-second:two";
const CHANGED: Session = Session {
    token_id: ALICE.token_id + 1,
    ..ALICE
};

#[test]
fn loopback_restore_and_logout_with_mock_entry() {
    let auth = sign_in(mock_vault(), SignIn::Save(ONE, &ALICE));
    let (session, token) = auth.vault().unwrap().load().unwrap();
    let vault = mock_vault();
    vault.save(&session, &token).unwrap();
    logout(sign_in(vault, SignIn::Restore(ONE, &ALICE)));
    sign_in(mock_vault(), SignIn::FailedRestore(Failure::Missing));
}

#[test]
fn no_storage_access_restore_with_mock_entry() {
    let vault = mock_vault();
    vault
        .0
        .get_credential()
        .downcast_ref::<keyring::mock::MockCredential>()
        .unwrap()
        .set_error(keyring::Error::NoStorageAccess("read only".into()));
    #[cfg(target_os = "macos")]
    let failure = Failure::Unavailable;
    #[cfg(target_os = "linux")]
    let failure = Failure::Locked;
    sign_in(vault, SignIn::FailedRestore(failure));
}

#[test]
#[should_panic(expected = "restore rejected changed identity")]
fn loopback_rejects_changed_token_with_mock_entry() {
    let vault = mock_vault();
    vault
        .save(&ALICE, &AccessToken::new(ONE.into()).unwrap())
        .unwrap();
    sign_in(vault, SignIn::Restore(ONE, &CHANGED));
}

#[test]
#[ignore = "requires the isolated native vault workflow"]
fn profiles() {
    hosted_only();
    let phase = env::var("SYNC_NATIVE_VAULT_PHASE").unwrap();
    let root = env::current_dir().unwrap();
    assert_eq!(
        root.parent(),
        Some(Path::new(&env::var_os("RUNNER_TEMP").unwrap()))
    );
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("vault-")
    );
    assert_eq!(root.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert!(Path::new(&env::var_os("HOME").unwrap()) == root);
    check_store(&root);

    #[cfg(target_os = "macos")]
    let store = keychain::Scratch::open(&root, phase == "locked");
    let first = root.join("first");
    let second = root.join("second");
    let upload_slot = || restart::slot(&root.join("profile"));
    let a = open(&first);
    let b = open(&second);
    match phase.as_str() {
        "save" => {
            absent(&a);
            absent(&b);
            sign_in(a, SignIn::Save(ONE, &ALICE));
            absent(&b);
            sign_in(b, SignIn::Save(TWO, &BOB));
            uploads::save(&first, &second);
            restart::interrupt(&root, None).unwrap();
            #[cfg(target_os = "macos")]
            {
                store.expect_item(&first, true);
                store.expect_item(&second, true);
            }
        }
        #[cfg(target_os = "macos")]
        "denied" => {
            let profile = root.join("denied");
            store.expect_item(&profile, true);
            store.expect_denial(open(&profile), Failure::Unreadable);
        }
        "quiet" => {
            #[cfg(target_os = "macos")]
            keychain::expect_quiet_reads();
            #[cfg(target_os = "linux")]
            assert_eq!(a.load_quietly().err(), Some(Failure::Locked));
        }
        "locked" => {
            uploads::locked(&first, &second);
            assert!(matches!(upload_slot().load(), Err(Failure::Locked)));
            assert!(matches!(a.load_quietly(), Err(Failure::Locked)));
            #[cfg(target_os = "macos")]
            {
                let token = AccessToken::new(TWO.into()).unwrap();
                assert_eq!(a.save(&BOB, &token), Err(Failure::Locked));
                assert_eq!(a.remove(), Err(Failure::Locked));
                store.expect_item(&first, true);
                store.expect_denial(a, Failure::Locked);
            }
            #[cfg(target_os = "linux")]
            sign_in(a, SignIn::FailedRestore(Failure::Locked));
        }
        "unlocked-upload" => uploads::locked(&first, &second),
        "wrong-profile" => {
            if matches!(restart::slot(&second).load(), Err(Failure::Missing)) {
                panic!("missing saved upload location");
            }
        }
        "reload" => {
            verify(&a, &ALICE, ONE);
            verify(&b, &BOB, TWO);
            assert!(a.load_quietly().is_ok());
            sign_in(a, SignIn::Restore(ONE, &ALICE));
            sign_in(b, SignIn::Restore(TWO, &BOB));
            uploads::reload_and_remove_first(&first, &second);
            restart::resume(&root, None).unwrap();
            assert!(matches!(upload_slot().load(), Err(Failure::Missing)));
        }
        "changed-token" => {
            sign_in(a, SignIn::Restore(ONE, &CHANGED));
        }
        "logout-first" => {
            logout(sign_in(a, SignIn::Restore(ONE, &ALICE)));
        }
        "check-first" => {
            absent(&a);
            sign_in(a, SignIn::FailedRestore(Failure::Missing));
            verify(&b, &BOB, TWO);
            sign_in(b, SignIn::Restore(TWO, &BOB));
            uploads::cleanup(&first, &second);
        }
        "logout-second" => {
            Auth::desktop(&first, reqwest::Client::builder())
                .unwrap()
                .logout()
                .unwrap();
            verify(&b, &BOB, TWO);
            logout(sign_in(b, SignIn::Restore(TWO, &BOB)));
        }
        "empty" => {
            absent(&a);
            absent(&b);
            uploads::empty(&first, &second);
            assert!(matches!(upload_slot().load(), Err(Failure::Missing)));
            sign_in(a, SignIn::FailedRestore(Failure::Missing));
            sign_in(b, SignIn::FailedRestore(Failure::Missing));
            #[cfg(target_os = "macos")]
            {
                store.expect_item(&first, false);
                store.expect_item(&second, false);
            }
        }
        #[cfg(target_os = "macos")]
        name if name.starts_with("build-") => store.other_build(&root, name),
        _ => panic!("unknown native vault phase"),
    }
    println!("\nvault phase complete: {phase}");
}
