use super::*;
use crate::service::auth::Owner;
use crate::service::auth::state::{LONGEST, State};
use crate::service::auth::vault::ProfileVault;
use sync_client::Command;
use sync_core::profile::Profile;

const SAVED: &str = "7:42:synthetic-credential";
const NEVER: Option<Duration> = None;

fn saved() -> Memory {
    let vault = Memory::default();
    vault.saved.replace(Some(SAVED.into()));
    vault
}

/// A loopback address that refuses every connection.
fn offline(vault: &Memory) -> Auth {
    let api = Server::new([]);
    let auth = api.auth(vault);
    api.done();
    auth
}

#[test]
fn failed_tries_wait_longer_up_to_a_limit() {
    run(async {
        let vault = saved();
        vault.locked.set(true);
        let api = Server::new([ok(VALIDATE, USER)]);
        let mut auth = api.auth(&vault);
        let mut now = Instant::now();
        let mut waits = Vec::new();
        for _ in 0..9 {
            assert!(auth.state.begin(now));
            assert!(auth.sign_in(now).await.is_err());
            let wait = auth.state.wait(now).unwrap();
            assert!(!auth.state.begin(now + wait - Duration::from_millis(1)));
            now += wait;
            waits.push(wait.as_secs());
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(LONGEST.as_secs(), 60);
        assert!(
            auth.why()
                .unwrap()
                .contains(&storage(Failure::Locked).to_string())
        );
        vault.locked.set(false);
        assert!(auth.state.begin(now));
        auth.sign_in(now).await.unwrap();
        assert_eq!((auth.account(), auth.why()), (Some(7), None));
        assert_eq!(auth.state.wait(now + LONGEST * 9), NEVER);
        assert_eq!(vault.dialogs.get(), 0);
        api.done();
    });
}

#[test]
fn a_try_by_the_user_works_at_once_and_keeps_the_next_automatic_one() {
    run(async {
        let vault = saved();
        let now = Instant::now();
        let mut auth = offline(&vault);
        assert!(auth.state.begin(now));
        assert!(auth.sign_in(now).await.is_err());
        let next = auth.state.wait(now).unwrap();
        let error = auth.restore(now).await.unwrap_err().to_string();
        assert!(!error.contains("Wait before"), "{error}");
        assert!(auth.state.wait(now).unwrap() <= next);
        assert_eq!(vault.dialogs.get(), 1);
    });
}

#[test]
fn only_the_user_continues_after_sign_out_or_a_refusal() {
    run(async {
        let far = LONGEST * 99;
        for (response, reason) in [
            (reply(VALIDATE, 401, TOKEN), "Credential refused"),
            (ok(VALIDATE, OTHER), "credential changed"),
        ] {
            let api = Server::new([response]);
            let mut auth = api.auth(&saved());
            let now = Instant::now();
            assert!(auth.sign_in(now).await.is_err());
            assert_eq!(auth.state.wait(now + far), NEVER);
            let why = auth.why().unwrap();
            assert!(why.contains(reason) && why.contains("Run \"putio-sync login\"."));
            assert!(!why.contains(TOKEN));
            api.done();
        }
        let now = Instant::now();
        let vault = saved();
        let mut auth = offline(&vault);
        assert!(auth.sign_in(now).await.is_err());
        assert!(auth.state.wait(now).is_some());
        vault.locked.set(true);
        assert!(auth.logout().is_err());
        assert_eq!(auth.state.wait(now + far), NEVER);
        assert!(
            auth.why()
                .unwrap()
                .contains("Run \"putio-sync logout\" again.")
        );
        vault.locked.set(false);
        auth.logout().unwrap();
        assert_eq!(auth.state.wait(now + far), NEVER);
        assert_eq!(
            auth.why().as_deref(),
            Some("Not signed in. Run \"putio-sync login\".")
        );
    });
}

#[test]
fn an_unused_link_code_holds_automatic_tries_until_it_expires() {
    run(async {
        let api = Server::new([ok(START, CODE), ok(VALIDATE, USER)]);
        let vault = saved();
        vault.locked.set(true);
        let mut auth = api.auth(&vault);
        let now = Instant::now();
        assert!(auth.sign_in(now).await.is_err());
        auth.begin(now).await.unwrap();
        assert_eq!(auth.state.wait(now), Some(LIFETIME));
        assert!(!auth.state.begin(now + LIFETIME - Duration::from_millis(1)));
        vault.locked.set(false);
        assert!(auth.state.begin(now + LIFETIME));
        auth.sign_in(now + LIFETIME).await.unwrap();
        assert_eq!(auth.account(), Some(7));
        api.done();
    });
}

fn profile() -> (tempfile::TempDir, Profile) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "download_limit_kib = 1\n").unwrap();
    let profile = Profile::open(dir.path()).unwrap();
    (dir, profile)
}

#[test]
fn stop_holds_automatic_tries_and_status_says_so() {
    run(async {
        let (dir, mut profile) = profile();
        let now = Instant::now();
        let api = Server::new([]);
        let mut owner = Owner::new(api.auth(&saved()));
        assert_eq!(owner.next_sign_in(&profile, now), Some(Duration::ZERO));
        let stopped = owner.dispatch(&mut profile, dir.path(), Command::Stop);
        let warning = stopped.await.unwrap().warning.unwrap();
        assert!(warning.contains("Sync signs in after start."), "{warning}");
        assert_eq!(owner.next_sign_in(&profile, now), None);
        assert!(!owner.begin_sign_in(&profile, now));
        api.done();
    });
}

#[test]
fn a_start_removes_a_leftover_credential_once_without_a_dialog() {
    run(async {
        for (asks, stopped) in [(true, true), (true, false), (false, true), (false, false)] {
            let (_dir, profile) = profile();
            profile.stop(stopped).unwrap();
            let api = Server::new([]);
            let vault = saved();
            vault.asks.set(asks);
            let mut owner = Owner::new(api.auth(&vault));
            owner.auth.as_mut().unwrap().state = State::Removing;
            let now = Instant::now();
            assert!(owner.begin_sign_in(&profile, now));
            assert_eq!(owner.sign_in().await.is_err(), asks);
            assert_eq!(owner.next_sign_in(&profile, now), None);
            assert_eq!(vault.saved.borrow().is_some(), asks);
            assert_eq!(vault.dialogs.get(), 0);
            let status = owner.glance(&profile).unwrap().warning.unwrap();
            assert_eq!(status.contains("still in secure storage"), asks, "{status}");
            assert_eq!(
                status.contains("Run \"putio-sync login\"."),
                !asks,
                "{status}"
            );
            api.done();
        }
    });
}

#[test]
fn an_expired_link_code_shows_the_earlier_reason_again() {
    run(async {
        for stopped in [false, true] {
            let (dir, mut profile) = profile();
            let api = Server::new([reply(VALIDATE, 401, TOKEN), ok(START, CODE)]);
            let mut owner = Owner::new(api.auth(&saved()));
            assert!(owner.sign_in().await.is_err());
            let linked = owner.dispatch(&mut profile, dir.path(), Command::Login);
            assert!(linked.await.unwrap().warning.unwrap().contains("link code"));
            profile.stop(stopped).unwrap();
            let end = Instant::now() + LIFETIME;
            assert!(owner.next_sign_in(&profile, end - LIFETIME).is_some());
            assert!(!owner.begin_sign_in(&profile, end));
            assert_eq!(owner.next_sign_in(&profile, end), None);
            let status = owner.glance(&profile).unwrap().warning.unwrap();
            assert_eq!(
                status,
                "Not signed in. Credential refused. Run \"putio-sync login\"."
            );
            api.done();
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Trying,
    Waiting,
    Linking,
    Active,
    Refused,
    Removing,
    Out,
}
use At::{Active, Linking, Out, Refused, Removing, Trying, Waiting};

fn at(owner: &Owner) -> At {
    match owner.auth.as_ref().unwrap().state {
        State::Trying(_) => Trying,
        State::Waiting(_) => Waiting,
        State::Linking(..) => Linking,
        State::Active(_) => Active,
        State::Refused(_) => Refused,
        State::Removing => Removing,
        State::Out(_) => Out,
    }
}

const COMMANDS: [&str; 6] = ["stop", "start", "login", "restore", "logout", "folders"];

fn command(name: &str) -> Command {
    match name {
        "stop" => Command::Stop,
        "start" => Command::Start,
        "login" => Command::Login,
        "restore" => Command::Restore,
        "logout" => Command::Logout,
        _ => Command::Folders,
    }
}

/// What each command does while Sync runs and only a password dialog opens the store: whether it
/// succeeds, and the next state. `folders` stands for every command that needs an account.
#[rustfmt::skip]
const TABLE: [(At, [(bool, At); 6]); 7] = [
    //          stop             start            login            restore         logout       folders
    (Trying,  [(true, Trying),  (true, Waiting), (true, Linking), (true, Active), (true, Out), (false, Waiting)]),
    (Waiting, [(true, Waiting), (true, Waiting), (true, Linking), (true, Active), (true, Out), (false, Waiting)]),
    (Linking, [(true, Linking), (true, Linking), (true, Linking), (true, Active), (true, Out), (false, Linking)]),
    (Active,  [(true, Active),  (true, Active),  (false, Active), (true, Active), (true, Out), (true, Active)]),
    (Refused, [(true, Refused), (true, Refused), (true, Linking), (true, Active), (true, Out), (false, Refused)]),
    (Removing,[(true, Removing),(true, Out),     (true, Linking), (true, Active), (true, Out), (false, Out)]),
    (Out,     [(true, Out),     (true, Out),     (true, Linking), (false, Out),   (true, Out), (false, Out)]),
];

/// The requests of a command that succeeds.
fn requests(name: &str, from: At) -> Vec<Reply> {
    match (name, from) {
        ("login", Trying | Waiting | Linking | Refused | Removing | Out) => vec![ok(START, CODE)],
        ("restore", Trying | Waiting | Linking | Refused | Removing) => vec![ok(VALIDATE, USER)],
        ("folders", Active) => vec![ok(VALIDATE, USER), root(), ok(VALIDATE, USER)],
        _ => Vec::new(),
    }
}

/// The commands that sign in from a state, with a password dialog or a new link.
fn way_out(from: At, stopped: bool) -> Vec<&'static str> {
    let start = stopped.then_some("start");
    let sign_in = match from {
        Active => None,
        Trying | Waiting => Some("restore"),
        Linking | Refused | Removing | Out => Some("login"),
    };
    start.into_iter().chain(sign_in).collect()
}

#[test]
fn no_state_and_command_leave_the_user_without_a_way_to_sign_in() {
    run(async {
        for (from, row) in TABLE {
            for stopped in [false, true] {
                for (name, (succeeds, next)) in COMMANDS.into_iter().zip(row) {
                    let case = format!("{from:?}, stopped {stopped}, {name}");
                    let blocked = stopped && matches!(name, "login" | "restore" | "folders");
                    let (succeeds, next) = match blocked {
                        true => (false, from),
                        false => (succeeds, next),
                    };
                    let stops = name == "stop" || stopped && name != "start";
                    let way = way_out(next, stops);
                    let setup = match from {
                        Trying | Waiting | Removing | Out => Vec::new(),
                        Linking => vec![ok(START, CODE)],
                        Active => vec![ok(VALIDATE, USER)],
                        Refused => vec![reply(VALIDATE, 401, TOKEN)],
                    };
                    let asked = succeeds.then(|| requests(name, from));
                    let api = Server::new(
                        setup
                            .into_iter()
                            .chain(asked.into_iter().flatten())
                            .chain(way.iter().flat_map(|name| requests(name, next))),
                    );

                    let (dir, mut profile) = profile();
                    let vault = saved();
                    let mut owner = Owner::new(api.auth(&vault));
                    vault.asks.set(!matches!(from, Active | Refused));
                    if from == Removing {
                        owner.auth.as_mut().unwrap().state = State::Removing;
                    } else if !matches!(from, Trying | Out) {
                        assert_eq!(owner.sign_in().await.is_ok(), from == Active, "{case}");
                    }
                    let first = match from {
                        Linking => Some(Command::Login),
                        Out => Some(Command::Logout),
                        _ => None,
                    };
                    if let Some(first) = first {
                        owner
                            .dispatch(&mut profile, dir.path(), first)
                            .await
                            .unwrap();
                    }
                    vault.asks.set(true);
                    profile.stop(stopped).unwrap();
                    assert_eq!(at(&owner), from, "{case}");

                    for (index, name) in std::iter::once(name).chain(way).enumerate() {
                        owner.auth.as_mut().unwrap().next_login = None;
                        let result = owner
                            .dispatch(&mut profile, dir.path(), command(name))
                            .await;
                        let status = owner.glance(&profile).unwrap();
                        assert_eq!(status.account.is_none(), status.warning.is_some(), "{case}");
                        if index == 0 {
                            assert_eq!(result.is_ok(), succeeds, "{case}: {:?}", result.err());
                            assert_eq!((at(&owner), status.stopped), (next, stops), "{case}");
                        } else {
                            assert!(result.is_ok(), "{case}, then {name}: {:?}", result.err());
                        }
                    }
                    assert!(matches!(at(&owner), Active | Linking), "{case}");
                    assert!(!profile.runtime().unwrap().1, "{case}");
                    api.done();
                }
            }
        }
    });
}

/// The credential store of one profile.
fn store<V: Vault + Clone + 'static>(dir: &tempfile::TempDir, vault: &V) -> ProfileVault<V> {
    let vault = vault.clone();
    ProfileVault::with(dir.path(), move |_| Ok(vault.clone()))
}

/// A sign-out of the first account that leaves its credential in the store.
fn left_over(api: &Server) -> (tempfile::TempDir, Memory) {
    let (dir, vault) = (tempfile::tempdir().unwrap(), saved());
    vault.locked.set(true);
    let mut auth = Auth::of_profile(api.transport.clone(), store(&dir, &vault));
    assert!(auth.logout().is_err());
    vault.locked.set(false);
    assert_eq!(store(&dir, &vault).signed_out(), Some(false));
    (dir, vault)
}

/// The first automatic step after a restart.
async fn restarted(api: &Server, dir: &tempfile::TempDir, vault: &Memory) -> Owner {
    let (_profile, profile) = profile();
    let mut owner = Owner::new(Auth::of_profile(api.transport.clone(), store(dir, vault)));
    if owner.begin_sign_in(&profile, Instant::now()) {
        owner.sign_in().await.unwrap();
    }
    owner
}

#[test]
fn headless_logout_removes_a_different_saved_account_without_replacing_it() {
    run(async {
        let api = Server::new([ok(VALIDATE, OTHER)]);
        let (dir, vault) = (tempfile::tempdir().unwrap(), saved());
        let mut owner =
            Owner::headless(TOKEN.as_bytes(), api.transport.clone(), store(&dir, &vault)).unwrap();
        owner.sign_in().await.unwrap();
        assert_eq!(owner.account(), Some(8));
        assert!(vault.saved.borrow().as_deref() == Some(SAVED));
        let auth = owner.auth.as_mut().unwrap();
        auth.logout().unwrap();
        assert_eq!(auth.account(), None);
        assert!(vault.saved.borrow().is_none());
        assert!(auth.restore(Instant::now()).await.is_err());
        assert_eq!(vault.dialogs.get(), 0);
        assert_eq!(store(&dir, &vault).signed_out(), Some(true));
        api.done();
    });
}

#[test]
fn a_login_after_a_failed_sign_out_survives_a_restart() {
    run(async {
        let api = Server::new([
            ok(START, CODE),
            ok(CHECK, GRANT),
            ok(VALIDATE, OTHER),
            ok(VALIDATE, OTHER),
        ]);
        let (dir, vault) = left_over(&api);
        let mut auth = Auth::of_profile(api.transport.clone(), store(&dir, &vault));
        let now = Instant::now();
        let link = auth.begin(now).await.unwrap();
        auth.poll(&link.ticket, now + POLL).await.unwrap();
        assert_eq!(auth.account(), Some(8));
        let owner = restarted(&api, &dir, &vault).await;
        assert_eq!(owner.account(), Some(8));
        api.done();
    });
}

#[test]
fn a_start_records_that_it_removed_the_leftover_credential() {
    run(async {
        let api = Server::new([]);
        let (dir, vault) = left_over(&api);
        restarted(&api, &dir, &vault).await;
        assert_eq!(*vault.saved.borrow(), None);
        assert_eq!(store(&dir, &vault).signed_out(), Some(true));
        assert_eq!(at(&restarted(&api, &dir, &vault).await), Out);
        api.done();
    });
}

/// Shows what a restart would find at each step of a save.
#[derive(Clone)]
struct Steps {
    vault: Memory,
    dir: Rc<tempfile::TempDir>,
    found: Rc<RefCell<Vec<Option<bool>>>>,
    /// The mark can no longer be removed.
    sticks: bool,
}

impl Vault for Steps {
    fn load(&self) -> Result<(Session, AccessToken), Failure> {
        self.vault.load()
    }
    fn load_quietly(&self) -> Result<(Session, AccessToken), Failure> {
        self.vault.load_quietly()
    }
    fn save(&self, session: &Session, token: &AccessToken) -> Result<(), Failure> {
        let look = || {
            let found = store(&self.dir, &self.vault).signed_out();
            self.found.borrow_mut().push(found);
        };
        look();
        self.vault.save(session, token)?;
        look();
        if self.sticks {
            writable(&self.dir, false);
        }
        Ok(())
    }
    fn remove(&self) -> Result<(), Failure> {
        self.vault.remove()
    }
    fn remove_quietly(&self) -> Result<(), Failure> {
        self.vault.remove_quietly()
    }
}

fn writable(dir: &tempfile::TempDir, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o700 } else { 0o500 };
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn no_step_of_a_new_sign_in_lets_the_next_start_remove_it() {
    run(async {
        for (sticks, locked) in [(false, false), (true, false), (false, true)] {
            let replies = if sticks { 1 } else { usize::from(!locked) };
            let api = Server::new((0..replies).map(|_| ok(VALIDATE, OTHER)));
            let (dir, vault) = left_over(&api);
            vault.locked.set(locked);
            let steps = Steps {
                vault: vault.clone(),
                dir: Rc::new(dir),
                found: Rc::default(),
                sticks,
            };
            let session = Session {
                user_id: 8,
                token_id: 52,
            };
            let token = AccessToken::new(TOKEN.into()).unwrap();
            let result = store(&steps.dir, &steps).save(&session, &token);
            writable(&steps.dir, true);
            assert_eq!(result.is_err(), sticks || locked);
            vault.locked.set(false);
            assert!(
                steps
                    .found
                    .borrow()
                    .iter()
                    .all(|found| *found == Some(true))
            );
            let mut owner = restarted(&api, &steps.dir, &vault).await;
            if locked {
                assert_eq!(*vault.saved.borrow(), None);
                continue;
            }
            if sticks {
                assert_eq!(at(&owner), Out);
                let auth = owner.auth.as_mut().unwrap();
                auth.restore(Instant::now()).await.unwrap();
            }
            assert_eq!(owner.account(), Some(8));
            api.done();
        }
    });
}

#[test]
fn a_mark_that_cannot_be_read_never_removes_a_new_sign_in() {
    use std::os::unix::fs::PermissionsExt;
    run(async {
        for changes in [true, false] {
            let api = Server::new(changes.then(|| ok(VALIDATE, OTHER)));
            let (dir, vault) = left_over(&api);
            let mark = dir.path().join("signed-out");
            let access = |mode| {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(&mark, mode).unwrap();
            };
            access(0o000);
            let steps = Steps {
                vault: vault.clone(),
                dir: Rc::new(dir),
                found: Rc::default(),
                sticks: true,
            };
            let session = Session {
                user_id: 8,
                token_id: 52,
            };
            let token = AccessToken::new(TOKEN.into()).unwrap();
            writable(&steps.dir, changes);
            let saved = store(&steps.dir, &steps).save(&session, &token);
            writable(&steps.dir, true);
            assert!(saved.is_err());
            let kept = vault.saved.borrow().as_deref() == Some(SAVED);
            assert_eq!(kept, !changes);
            access(0o600);
            let mut owner = restarted(&api, &steps.dir, &vault).await;
            if changes {
                assert_eq!(at(&owner), Out);
                let auth = owner.auth.as_mut().unwrap();
                auth.restore(Instant::now()).await.unwrap();
                assert_eq!(owner.account(), Some(8));
            } else {
                assert_eq!(*vault.saved.borrow(), None);
            }
            api.done();
        }
    });
}

#[test]
fn a_mark_that_is_no_regular_file_never_changes_another_file_or_blocks() {
    use nix::sys::stat::Mode;
    use std::os::unix::fs::symlink;
    let (done, ended) = std::sync::mpsc::channel();
    let work = thread::spawn(move || {
        for pipe in [false, true] {
            for (link, gone) in [("signed-out", false), ("signed-out.new", true)] {
                let (dir, vault) = (tempfile::tempdir().unwrap(), saved());
                let (other, path) = (dir.path().join("other"), dir.path().join(link));
                std::fs::write(&other, "removed").unwrap();
                if pipe {
                    nix::unistd::mkfifo(&path, Mode::S_IRWXU).unwrap();
                } else {
                    symlink(&other, &path).unwrap();
                }
                let store = store(&dir, &vault);
                assert_eq!(store.signed_out(), None);
                if !gone {
                    assert_eq!(store.load_quietly().err(), Some(Failure::Unavailable));
                }
                vault.locked.set(!gone);
                assert_eq!(store.remove().is_ok(), gone);
                assert_eq!(store.signed_out(), Some(gone));
                let mark = std::fs::symlink_metadata(dir.path().join("signed-out")).unwrap();
                assert!(mark.is_file());
                assert_eq!(std::fs::read(&other).unwrap(), b"removed");
            }
        }
        done.send(()).unwrap();
    });
    let result = ended.recv_timeout(Duration::from_secs(10));
    if result != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
        work.join().unwrap();
    }
    result.expect("a pipe blocked the mark");
}

#[test]
fn a_sign_in_of_another_build_stays_until_the_user_acts() {
    const REASON: &str = "macOS does not let this version of Sync read your saved sign-in. Run \"putio-sync login\".";
    run(async {
        for logout in [false, true] {
            let (dir, mut profile) = profile();
            let vault = saved();
            vault.unreadable.set(true);
            let api = Server::new(
                [ok(START, CODE), ok(CHECK, GRANT), ok(VALIDATE, USER)]
                    .into_iter()
                    .filter(|_| !logout),
            );
            let mut owner = Owner::new(api.auth(&vault));
            assert_eq!(owner.sign_in().await.unwrap_err().to_string(), REASON);
            for name in ["restore", "folders"] {
                let error = owner.dispatch(&mut profile, dir.path(), command(name));
                assert_eq!(error.await.unwrap_err().to_string(), REASON, "{name}");
            }
            for stopped in [false, true] {
                profile.stop(stopped).unwrap();
                let shown = owner.glance(&profile).unwrap();
                assert_eq!(shown.warning.as_deref(), Some(REASON));
                assert_eq!(shown.account, None);
            }
            assert_eq!(vault.saved.borrow().as_deref(), Some(SAVED));

            let auth = owner.auth.as_mut().unwrap();
            if logout {
                auth.logout().unwrap();
                assert!(vault.saved.borrow().is_none());
            } else {
                let now = Instant::now() + POLL;
                let link = auth.begin(now).await.unwrap();
                auth.poll(&link.ticket, now + POLL).await.unwrap();
                assert_eq!(auth.account(), Some(7));
                assert!(vault.load_quietly().is_ok());
            }
            api.done();
        }
    });
}

#[test]
fn a_locked_database_neither_starts_nor_ends_the_automatic_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let profile = Profile::open(dir.path()).unwrap();
    let mut owner = Owner::new(offline(&saved()));
    let now = Instant::now();
    let other = rusqlite::Connection::open(dir.path().join("runtime.sqlite")).unwrap();
    other.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(owner.next_sign_in(&profile, now).unwrap() > Duration::ZERO);
    assert!(!owner.begin_sign_in(&profile, now));
    other.execute_batch("COMMIT").unwrap();
    assert!(owner.begin_sign_in(&profile, now));
}
