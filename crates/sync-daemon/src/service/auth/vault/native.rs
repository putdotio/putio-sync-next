use super::super::Auth;
use super::*;
use std::os::unix::fs::PermissionsExt;
use std::{env, fs};

mod driver;
#[cfg(target_os = "macos")]
mod keychain;
#[cfg(target_os = "linux")]
mod secret_service;

fn hosted_only() {
    assert_eq!(
        option_env!("SYNC_BUILD_NATIVE_VAULT"),
        Some("github-hosted")
    );
    assert_eq!(env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    assert_eq!(
        env::var("GITHUB_REPOSITORY").as_deref(),
        Ok("putdotio/putio-sync-next")
    );
    assert_eq!(
        env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted")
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
        "native-vault: fresh test processes reloaded both profiles via OsVault; Auth::restore untested"
    );
    println!(
        "native-vault: skipped logout rejected; first logout and repeat preserved second; both absent after final logout"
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
    let a = open(&first);
    let b = open(&second);
    let alice = Session {
        user_id: 7,
        token_id: 42,
    };
    let bob = Session {
        user_id: 8,
        token_id: 52,
    };
    let one = "dummy-vault-first:one";
    let two = "dummy-vault-second:two";
    match phase.as_str() {
        "save" => {
            absent(&a);
            absent(&b);
            a.save(&alice, &AccessToken::new(one.into()).unwrap())
                .unwrap();
            absent(&b);
            b.save(&bob, &AccessToken::new(two.into()).unwrap())
                .unwrap();
            #[cfg(target_os = "macos")]
            {
                store.expect_item(&first, true);
                store.expect_item(&second, true);
            }
        }
        #[cfg(target_os = "macos")]
        "locked" => {
            let error = match a.load() {
                Err(error @ (Failure::Locked | Failure::Unavailable)) => error,
                Err(error) => panic!("unexpected lock result: {error:?}"),
                Ok(_) => panic!("read succeeded while locked"),
            };
            store.expect_locked(true);
            println!("locked read denied: {error:?}");
        }
        "reload" => {
            verify(&a, &alice, one);
            verify(&b, &bob, two);
        }
        "logout-first" => {
            Auth::desktop(&first).unwrap().logout().unwrap();
        }
        "check-first" => {
            absent(&a);
            verify(&b, &bob, two);
        }
        "logout-second" => {
            Auth::desktop(&first).unwrap().logout().unwrap();
            verify(&b, &bob, two);
            Auth::desktop(&second).unwrap().logout().unwrap();
        }
        "empty" => {
            absent(&a);
            absent(&b);
            #[cfg(target_os = "macos")]
            {
                store.expect_item(&first, false);
                store.expect_item(&second, false);
            }
        }
        _ => panic!("unknown native vault phase"),
    }
    println!("\nvault phase complete: {phase}");
}
