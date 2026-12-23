use super::*;
use crate::service::auth::Owner;
use crate::service::auth::state::{LONGEST, State};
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
        assert!(auth.why().unwrap().contains("Unlock secure storage"));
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
            assert!(why.contains(reason) && why.contains("Sign in again."));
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
        assert!(auth.why().unwrap().contains("Retry logout."));
        vault.locked.set(false);
        auth.logout().unwrap();
        assert_eq!(auth.state.wait(now + far), NEVER);
        assert_eq!(auth.why().as_deref(), Some("Not signed in. Run login."));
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
            assert_eq!(status.contains("Run login."), !asks, "{status}");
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
            assert_eq!(status, "Not signed in. Credential refused. Sign in again.");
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
