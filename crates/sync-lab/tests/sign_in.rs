#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{io, thread};
use sync_client::{Command, Snapshot};
use sync_lab::host::Store;
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const LATE: Duration = Duration::from_secs(20);
/// Longer than the first waits between automatic tries.
const QUIET: Duration = Duration::from_secs(4);
const LOCKED: &str = if cfg!(target_os = "macos") {
    "Secure storage unavailable."
} else {
    "Your keyring is closed. To open it, log in to this computer with your password. On a server, this also needs pam_gnome_keyring in /etc/pam.d. If it stays closed, restart this computer."
};

struct Films {
    lab: Lab,
    remote: u64,
    local: PathBuf,
}

impl Films {
    /// One folder pair with one downloaded file, and no running daemon.
    fn new() -> io::Result<Self> {
        let mut library = Library::new(19);
        let remote = library.folder(0, "Films");
        library.file(remote, "first.mkv", 100);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, Duration::from_millis(500)));
        let local = lab.local("films")?;
        let films = Self { lab, remote, local };
        let daemon = films.lab.daemon()?;
        assert!(warning(&daemon)?.contains("Not signed in. Run \"putio-sync login\"."));
        daemon.sign_in(&films.lab.cloud)?;
        daemon.pair("films", &films.local, films.remote)?;
        films.downloads("first.mkv");
        daemon.kill()?;
        films.lab.cloud.take_requests();
        Ok(films)
    }

    fn add(&self, name: &str) {
        self.lab.cloud.library(|library| {
            library.file(self.remote, name, 100);
        });
    }

    fn downloads(&self, name: &str) {
        let end = Instant::now() + LATE;
        while !self.local.join(name).exists() {
            assert!(Instant::now() < end, "{name} did not arrive");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn warning(daemon: &Daemon) -> io::Result<String> {
    Ok(daemon.call(Command::Snapshot)?.warning.unwrap_or_default())
}

fn shows(daemon: &Daemon, text: &str) -> io::Result<Snapshot> {
    let end = Instant::now() + LATE;
    loop {
        let snapshot = daemon.call(Command::Snapshot)?;
        let shown = snapshot.warning.as_deref().unwrap_or_default();
        if snapshot.account.is_none() && shown.contains(text) {
            return Ok(snapshot);
        }
        assert!(Instant::now() < end, "status says {shown:?}, not {text:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_restart_continues_downloads_without_a_client() -> io::Result<()> {
    let films = Films::new()?;
    films.add("second.mkv");
    let _daemon = films.lab.daemon()?;
    films.downloads("second.mkv");
    Ok(())
}

#[test]
fn a_daemon_that_starts_offline_signs_in_once_put_io_answers() -> io::Result<()> {
    let films = Films::new()?;
    films.add("second.mkv");
    films.lab.cloud.set_offline(true);
    let daemon = films.lab.daemon()?;
    let shown = shows(&daemon, "The connection to put.io failed.")?;
    assert!(shown.warning.unwrap().contains("tries again by itself"));
    films.lab.cloud.set_offline(false);
    films.downloads("second.mkv");
    daemon.kill()?;

    films.add("third.mkv");
    films.lab.cloud.set_offline(true);
    let daemon = films.lab.headless(&films.lab.cloud.token())?;
    shows(&daemon, "The connection to put.io failed.")?;
    films.lab.cloud.set_offline(false);
    films.downloads("third.mkv");
    Ok(())
}

#[test]
fn a_closed_store_delays_the_sign_in_and_never_ends_the_daemon() -> io::Result<()> {
    let films = Films::new()?;
    for (store, name) in [(Store::Locked, "second.mkv"), (Store::Missing, "third.mkv")] {
        films.add(name);
        films.lab.set_store(store)?;
        let daemon = films.lab.daemon()?;
        shows(&daemon, LOCKED)?;
        assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
        films.lab.set_store(Store::Open)?;
        films.downloads(name);
        daemon.kill()?;
        films.lab.cloud.take_requests();
    }
    Ok(())
}

/// Without a place for the sign-in, nobody approves a code for nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_closed_keyring_fails_the_sign_in_before_the_code() -> io::Result<()> {
    let lab = Lab::new(DAEMON, Library::new(19))?;
    lab.set_store(Store::Locked)?;
    let daemon = lab.daemon()?;
    for _ in 0..2 {
        shows(&daemon, LOCKED)?;
        let error = daemon.call(Command::Login).unwrap_err().to_string();
        assert_eq!(error, LOCKED);
        assert_eq!(lab.cloud.take_requests(), [""; 0]);
    }
    lab.set_store(Store::Open)?;
    daemon.sign_in(&lab.cloud)?;
    Ok(())
}

#[test]
fn a_refused_sign_in_ends_the_tries_and_asks_for_a_new_one() -> io::Result<()> {
    let films = Films::new()?;
    films.lab.cloud.revoke();
    let daemon = films.lab.daemon()?;
    shows(&daemon, "Credential refused. Run \"putio-sync login\".")?;
    assert_eq!(films.lab.cloud.take_requests().len(), 1);
    thread::sleep(QUIET);
    assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
    let error = daemon.call(Command::Restore).unwrap_err().to_string();
    let advice = "Not signed in. Credential refused. Run \"putio-sync login\".";
    assert_eq!(error, advice);
    // The user can start one sign-in every two seconds.
    thread::sleep(Duration::from_millis(2_100));
    films.add("second.mkv");
    daemon.sign_in(&films.lab.cloud)?;
    films.downloads("second.mkv");
    Ok(())
}

#[test]
fn a_sign_in_revoked_while_running_stays_visible() -> io::Result<()> {
    let films = Films::new()?;
    for headless in [false, true] {
        let daemon = if headless {
            films.lab.headless(&films.lab.cloud.token())?
        } else {
            films.lab.daemon()?
        };
        assert_eq!(daemon.call(Command::Snapshot)?.account, Some(ACCOUNT));
        // A failed check shows the same reason alone, so require the whole sentence.
        let reason = if headless {
            "Token validation failed: Credential refused."
        } else {
            "Not signed in. Credential refused. Run \"putio-sync login\"."
        };
        films.lab.cloud.revoke();
        shows(&daemon, reason)?;
        if headless {
            let error = daemon.call(Command::Restore).unwrap_err().to_string();
            let advice = "Token validation failed: Credential refused. Restart the daemon to supply a credential.";
            assert_eq!(error, advice);
        }
        films.lab.cloud.take_requests();
        thread::sleep(QUIET);
        assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
        shows(&daemon, reason)?;
        assert!(!warning(&daemon)?.contains(&films.lab.cloud.token()));
        daemon.kill()?;
    }
    Ok(())
}

#[test]
fn a_sign_out_ends_the_tries() -> io::Result<()> {
    for headless in [true, false] {
        let films = Films::new()?;
        films.lab.cloud.set_offline(true);
        let daemon = if headless {
            films.lab.headless(&films.lab.cloud.token())?
        } else {
            films.lab.daemon()?
        };
        shows(&daemon, "tries again by itself")?;
        daemon.call(Command::Logout)?;
        films.lab.cloud.set_offline(false);
        films.lab.cloud.take_requests();
        thread::sleep(QUIET);
        assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
        shows(&daemon, "Not signed in.")?;
        daemon.kill()?;
        let daemon = films.lab.daemon()?;
        shows(&daemon, "Not signed in. Run \"putio-sync login\".")?;
    }
    Ok(())
}

#[test]
fn a_command_goes_before_a_running_try() -> io::Result<()> {
    let slow = Link {
        delay: Duration::from_secs(3),
        pace: Duration::ZERO,
    };
    for login in [false, true] {
        let films = Films::new()?;
        films.lab.cloud.set_offline(true);
        let daemon = films.lab.daemon()?;
        shows(&daemon, "tries again by itself")?;
        films.lab.cloud.take_requests();
        films.lab.cloud.set_link(slow);
        films.lab.cloud.set_offline(false);
        shows(&daemon, "Signing in.")?;
        films.lab.cloud.set_link(Link::default());
        let started = Instant::now();
        let reply = daemon.call(if login {
            Command::Login
        } else {
            Command::Logout
        })?;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(reply.account, None);
        assert_eq!(reply.link.is_some(), login);
        thread::sleep(QUIET);
        assert_eq!(daemon.call(Command::Snapshot)?.account, None);
    }
    Ok(())
}

#[test]
fn commands_work_at_once_during_a_wait() -> io::Result<()> {
    for restore in [true, false] {
        let command = || {
            if restore {
                Command::Restore
            } else {
                Command::Folders
            }
        };
        let films = Films::new()?;
        films.lab.cloud.set_offline(true);
        let daemon = films.lab.daemon()?;
        // After three failures, the next automatic try is four seconds away.
        thread::sleep(Duration::from_millis(3_500));
        shows(&daemon, "tries again by itself")?;
        assert!(daemon.call(command()).is_err());
        films.lab.cloud.set_offline(false);
        if restore {
            thread::sleep(Duration::from_millis(2_000));
        }
        let reply = daemon.call(command())?;
        assert_eq!(reply.account, Some(ACCOUNT));
        assert_eq!(daemon.call(Command::Restore)?.account, Some(ACCOUNT));
    }
    Ok(())
}

#[test]
fn a_stop_before_the_restart_still_holds() -> io::Result<()> {
    let films = Films::new()?;
    let daemon = films.lab.daemon()?;
    daemon.call(Command::Stop)?;
    daemon.kill()?;
    films.add("second.mkv");
    films.lab.cloud.take_requests();
    let daemon = films.lab.daemon()?;
    shows(&daemon, "Not signed in. Sync signs in after start.")?;
    thread::sleep(QUIET);
    assert!(!films.local.join("second.mkv").exists());
    assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
    daemon.call(Command::Start)?;
    films.downloads("second.mkv");
    Ok(())
}

#[test]
fn a_start_without_a_sign_in_still_ends_the_stop() -> io::Result<()> {
    let films = Films::new()?;
    for (offline, name) in [(true, "second.mkv"), (false, "third.mkv")] {
        let daemon = films.lab.daemon()?;
        daemon.call(Command::Stop)?;
        daemon.kill()?;
        films.add(name);
        films.lab.cloud.set_offline(offline);
        if !offline {
            films.lab.set_store(Store::Locked)?;
        }
        let daemon = films.lab.daemon()?;
        let started = daemon.call(Command::Start)?;
        assert!(!started.stopped);
        assert!(started.warning.unwrap().contains("tries again by itself"));
        films.lab.cloud.set_offline(false);
        films.lab.set_store(Store::Open)?;
        films.downloads(name);
        daemon.kill()?;
    }
    Ok(())
}

#[test]
fn a_start_without_put_io_ends_the_stop_and_continues_later() -> io::Result<()> {
    let films = Films::new()?;
    let daemon = films.lab.daemon()?;
    daemon.call(Command::Stop)?;
    films.add("second.mkv");
    films.lab.cloud.set_offline(true);
    let started = daemon.call(Command::Start)?;
    assert!(!started.stopped);
    assert_eq!(started.account, Some(ACCOUNT));
    let warning = started.warning.unwrap_or_default();
    assert!(
        warning.contains("The connection to put.io failed."),
        "{warning}"
    );
    films.lab.cloud.set_offline(false);
    films.downloads("second.mkv");
    Ok(())
}

#[test]
fn a_sign_out_with_a_closed_store_holds_and_ends_at_a_later_start() -> io::Result<()> {
    const LEFT: &str = "The saved credential is still in secure storage.";
    let films = Films::new()?;
    let daemon = films.lab.daemon()?;
    let sign_out = |daemon: &Daemon| -> io::Result<()> {
        films.lab.set_store(Store::Locked)?;
        let error = daemon.call(Command::Logout).unwrap_err().to_string();
        assert!(error.contains(LEFT), "{error}");
        Ok(())
    };
    sign_out(&daemon)?;
    films.lab.set_store(Store::Open)?;
    assert_eq!(daemon.call(Command::Restore)?.account, Some(ACCOUNT));
    daemon.kill()?;
    let daemon = films.lab.daemon()?;
    assert_eq!(daemon.call(Command::Snapshot)?.account, Some(ACCOUNT));

    sign_out(&daemon)?;
    films.lab.cloud.take_requests();
    daemon.kill()?;
    let daemon = films.lab.daemon()?;
    let shown = shows(&daemon, LEFT)?.warning.unwrap();
    assert!(
        shown.contains("Run \"putio-sync logout\" again."),
        "{shown}"
    );
    daemon.call(Command::Stop)?;
    daemon.kill()?;
    let daemon = films.lab.daemon()?;
    assert!(shows(&daemon, LEFT)?.stopped);
    daemon.kill()?;
    films.lab.set_store(Store::Open)?;
    for _ in 0..2 {
        let daemon = films.lab.daemon()?;
        shows(&daemon, "Not signed in. Run \"putio-sync login\".")?;
        daemon.kill()?;
    }
    assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
    let daemon = films.lab.daemon()?;
    daemon.call(Command::Start)?;
    let error = daemon.call(Command::Restore).unwrap_err().to_string();
    assert!(error.contains("No saved sign-in."), "{error}");
    // The user can start one sign-in every two seconds.
    thread::sleep(Duration::from_millis(2_100));
    daemon.sign_in(&films.lab.cloud)?;
    daemon.kill()?;
    let daemon = films.lab.daemon()?;
    assert_eq!(daemon.call(Command::Snapshot)?.account, Some(ACCOUNT));
    Ok(())
}

#[test]
fn a_refusal_from_a_server_in_between_does_not_end_the_tries() -> io::Result<()> {
    let films = Films::new()?;
    for (headless, name) in [(false, "second.mkv"), (true, "third.mkv")] {
        films.add(name);
        films.lab.cloud.fail(0, Fault::Blocked);
        let daemon = if headless {
            films.lab.headless(&films.lab.cloud.token())?
        } else {
            films.lab.daemon()?
        };
        shows(&daemon, "put.io refused the request (HTTP 403).")?;
        films.downloads(name);
        daemon.kill()?;
    }
    Ok(())
}

#[test]
fn a_sign_in_by_the_user_learns_the_name_and_works_without_it() -> io::Result<()> {
    let lab = Lab::new(DAEMON, Library::new(19))?;
    let asked = || {
        let requests = lab.cloud.take_requests().into_iter();
        requests
            .filter(|line| line.contains("account/info"))
            .count()
    };
    let daemon = lab.daemon()?;
    lab.cloud.fail_name(Fault::Unavailable);
    let signed_in = daemon.sign_in(&lab.cloud)?;
    assert_eq!((signed_in.account, signed_in.user), (Some(ACCOUNT), None));
    daemon.call(Command::Logout)?;
    asked();
    let signed_in = daemon.sign_in(&lab.cloud)?;
    assert_eq!(signed_in.user.as_deref(), Some("altay"));
    assert_eq!(asked(), 1);
    assert_eq!(daemon.call(Command::Logout)?.user, None);
    Ok(())
}

/// Only a sign-in by the user asks for the name. Later it comes with a check of a folder pair.
#[test]
fn an_automatic_sign_in_gets_the_name_from_the_first_folder_check() -> io::Result<()> {
    let mut library = Library::new(19);
    let remote = library.folder(0, "Films");
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let daemon = lab.headless(&lab.cloud.token())?;
    let snapshot = daemon.call(Command::Snapshot)?;
    assert_eq!((snapshot.account, snapshot.user), (Some(ACCOUNT), None));
    let requests = lab.cloud.take_requests();
    assert!(!requests.iter().any(|line| line.contains("account/info")));
    daemon.pair("films", &lab.local("films")?, remote)?;
    let end = Instant::now() + LATE;
    while daemon.call(Command::Snapshot)?.user.as_deref() != Some("altay") {
        assert!(Instant::now() < end, "no name");
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The wait that put.io asks for starts after the folders were checked, and the reply to the
/// sign-in does not mention it.
#[test]
fn a_limited_name_request_never_holds_up_the_folders_of_a_sign_in() -> io::Result<()> {
    for (fault, name) in [(Fault::Limited(30), None), (Fault::Last(30), Some("altay"))] {
        let films = Films::new()?;
        let daemon = films.lab.daemon()?;
        daemon.call(Command::Logout)?;
        films.lab.cloud.fail_name(fault);
        let signed_in = daemon.sign_in(&films.lab.cloud)?;
        assert_eq!(signed_in.user.as_deref(), name, "{fault:?}");
        let warning = signed_in.warning.unwrap_or_default();
        assert!(
            !warning.contains("asked for a pause"),
            "{fault:?}: {warning}"
        );
        let folders = signed_in.folders.expect("the folders");
        assert_eq!(folders.pairs[0].remote_path, Some("/Films".into()));
    }
    Ok(())
}

#[test]
fn a_very_long_name_is_no_name() -> io::Result<()> {
    let lab = Lab::new(DAEMON, Library::new(19))?;
    lab.cloud.set_name("n".repeat(3 << 20));
    let daemon = lab.daemon()?;
    let signed_in = daemon.sign_in(&lab.cloud)?;
    assert_eq!((signed_in.account, signed_in.user), (Some(ACCOUNT), None));
    assert_eq!(daemon.call(Command::Snapshot)?.user, None);
    Ok(())
}

#[test]
fn a_sign_in_waits_only_shortly_for_the_name() -> io::Result<()> {
    for trickled in [false, true] {
        let lab = Lab::new(DAEMON, Library::new(19))?;
        if trickled {
            // Twelve blocks, one each second.
            lab.cloud.set_name("n".repeat(200_000));
            lab.cloud.set_link(Link {
                delay: Duration::ZERO,
                pace: Duration::from_secs(1),
            });
        } else {
            lab.cloud.fail_name(Fault::Stall);
        }
        let daemon = lab.daemon()?;
        let start = Instant::now();
        let signed_in = daemon.sign_in(&lab.cloud)?;
        assert_eq!((signed_in.account, signed_in.user), (Some(ACCOUNT), None));
        assert!(start.elapsed() < Duration::from_secs(8), "{trickled}");
    }
    Ok(())
}

#[test]
fn an_old_name_never_shows_after_a_sign_out() -> io::Result<()> {
    let lab = Lab::new(DAEMON, Library::new(19))?;
    let daemon = lab.daemon()?;
    assert!(daemon.sign_in(&lab.cloud)?.user.is_some());
    daemon.call(Command::Logout)?;
    lab.cloud.fail_name(Fault::Unavailable);
    let signed_in = daemon.sign_in(&lab.cloud)?;
    assert_eq!((signed_in.account, signed_in.user), (Some(ACCOUNT), None));
    Ok(())
}
