use super::*;
use crate::service::auth::Owner;
use crate::service::auth::state::LONGEST;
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

#[test]
fn stop_holds_automatic_tries_and_status_says_so() {
    run(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::fs::write(path.join("config.toml"), "download_limit_kib = 1\n").unwrap();
        let mut profile = Profile::open(path).unwrap();
        let api = Server::new([]);
        let mut owner = Owner::new(api.auth(&saved()));
        assert_eq!(owner.next_sign_in(&profile), Some(Duration::ZERO));
        let stopped = owner.dispatch(&mut profile, path, Command::Stop);
        let warning = stopped.await.unwrap().warning.unwrap();
        assert!(warning.contains("Sync signs in after start."), "{warning}");
        assert_eq!(owner.next_sign_in(&profile), None);
        assert!(!owner.begin_sign_in(&profile));
        api.done();
    });
}
