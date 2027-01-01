#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io, thread};
use sync_client::Command;
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const DROPPED: &str = "The connection to put.io failed.";
const REFUSED: &str = "put.io is unavailable (HTTP 503).";
const INCOMPLETE: &str = "put.io sent an incomplete or unexpected reply.";
const LIMITED: &str = "asked for a pause";
const EXPIRED: &str = "This list expired. Run the command again.";
const MARKER: &str = ".putio-sync-root";
const LANES: usize = 8;
const FIRST_PAGE: usize = 3;
const BROKEN: [(Fault, &str); 3] = [
    (Fault::LostReply, DROPPED),
    (Fault::CutReply, DROPPED),
    (Fault::Unavailable, REFUSED),
];

struct Films {
    lab: Lab,
    daemon: Daemon,
    remote: u64,
    local: PathBuf,
}

impl Films {
    fn new() -> io::Result<Self> {
        let mut library = Library::new(218);
        let remote = library.folder(0, "Films");
        library.grow(remote, 3, 40);
        for index in 0..1_001 {
            library.file(remote, format!("{index:04}.mkv"), index % 9);
        }
        let lab = Lab::new(DAEMON, library)?;
        let local = lab.local("films")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        lab.cloud.take_requests();
        Ok(Self {
            lab,
            daemon,
            remote,
            local,
        })
    }

    fn paired() -> io::Result<Self> {
        let films = Self::new()?;
        films.pair()?;
        films.lab.cloud.take_requests();
        Ok(films)
    }

    fn pair(&self) -> io::Result<()> {
        self.daemon
            .pair("films", &self.local, self.remote)
            .map(drop)
    }

    fn assert_plans(&self) -> io::Result<Vec<String>> {
        let expected = self.lab.cloud.library(|library| library.tree(self.remote));
        let plan = self.daemon.plan("films")?;
        let found: Vec<_> = plan.iter().map(|item| (&item.path, item.remote)).collect();
        let expected: Vec<_> = expected
            .iter()
            .map(|(path, id)| (path, Some(*id)))
            .collect();
        assert_eq!(found.len(), expected.len());
        assert!(expected.iter().all(|item| found.contains(item)));
        assert_eq!(self.lab.cloud.take_unexpected(), [""; 0]);
        let mut requests = self.lab.cloud.take_requests();
        requests.sort();
        Ok(requests)
    }

    fn assert_refused(&self, at: usize, fault: Fault, message: &str) -> io::Result<()> {
        let list = self.daemon.call(Command::Plan {
            account: ACCOUNT,
            name: "films".into(),
        })?;
        let list = list.folders.and_then(|folders| folders.plan).unwrap();
        self.lab.cloud.take_requests();
        self.lab.cloud.fail(at, fault);
        let error = self.daemon.plan("films").unwrap_err().to_string();
        assert!(error.contains(message), "{fault:?} at {at}: {error}");
        let sent = self.lab.cloud.take_requests().len();
        assert!((at + 1..=at + LANES).contains(&sent), "{fault:?}: {sent}");
        let snapshot = self.daemon.call(Command::Snapshot)?;
        assert_eq!(snapshot.account, Some(ACCOUNT));
        let folders = snapshot.folders.expect("the last good list");
        assert_eq!(folders.pairs[0].unavailable, None);
        let more = Command::More {
            token: list.token,
            after: 0,
        };
        assert_eq!(self.daemon.call(more).unwrap_err().to_string(), EXPIRED);
        Ok(())
    }
}

fn is_empty(path: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(path)?.next().is_none())
}

#[test]
fn a_failed_request_never_becomes_a_plan() -> io::Result<()> {
    let films = Films::paired()?;
    let clean = films.assert_plans()?;
    assert!(clean.len() > 6);
    for (fault, message) in BROKEN {
        for at in 0..clean.len() {
            films.assert_refused(at, fault, message)?;
            films.assert_plans()?;
        }
    }
    films.assert_refused(FIRST_PAGE, Fault::ShortListing, INCOMPLETE)?;
    films.assert_plans()?;
    assert_eq!(films.assert_plans()?, clean);
    Ok(())
}

#[test]
fn a_failed_request_never_saves_half_a_folder_pair() -> io::Result<()> {
    let clean = {
        let films = Films::new()?;
        films.pair()?;
        films.lab.cloud.take_requests().len()
    };
    let films = Films::new()?;
    let config = films.lab.profile().join("config.toml");
    let saved = fs::read_to_string(&config)?;
    for (fault, message) in BROKEN {
        for at in 0..clean {
            films.lab.cloud.fail(at, fault);
            let error = films.pair().unwrap_err().to_string();
            assert!(error.contains(message), "{fault:?} at {at}: {error}");
            let sent = films.lab.cloud.take_requests().len();
            assert!((at + 1..=at + LANES).contains(&sent), "{fault:?}: {sent}");
            films.daemon.call(Command::Folders)?;
            films.lab.cloud.take_requests();
            assert_eq!(fs::read_to_string(&config)?, saved);
            assert!(is_empty(&films.local)?);
        }
    }
    films.pair()?;
    films.assert_plans().map(drop)
}

#[test]
fn a_rate_limit_holds_every_request_across_a_restart() -> io::Result<()> {
    let mut films = Films::paired()?;
    films.assert_refused(0, Fault::Limited(1), LIMITED)?;
    thread::sleep(Duration::from_millis(1_100));
    films.lab.cloud.fail(FIRST_PAGE, Fault::Limited(1));
    films.assert_plans()?;
    films.assert_refused(1, Fault::Limited(3_600), LIMITED)?;
    for restart in [false, true] {
        if restart {
            films.daemon.kill()?;
            films.daemon = films.lab.headless(&films.lab.cloud.token())?;
        }
        let error = films.daemon.call(Command::Folders).unwrap_err();
        assert!(error.to_string().contains(LIMITED), "{error}");
        assert_eq!(films.lab.cloud.take_requests(), [""; 0]);
    }
    Ok(())
}

#[test]
fn a_slow_link_and_a_stalled_reply_both_end() -> io::Result<()> {
    let films = Films::paired()?;
    films.lab.cloud.set_link(Link {
        delay: Duration::from_millis(20),
        pace: Duration::from_millis(20),
    });
    films.assert_plans()?;
    films.lab.cloud.set_link(Link::default());
    films.assert_refused(FIRST_PAGE, Fault::Stall, DROPPED)?;
    films.assert_plans().map(drop)
}

#[test]
fn a_headless_daemon_keeps_its_token_until_put_io_answers() -> io::Result<()> {
    let limited = (Fault::Limited(1), LIMITED);
    for (fault, message) in BROKEN.into_iter().chain([limited]) {
        let lab = Lab::new(DAEMON, Library::new(1))?;
        lab.cloud.fail(0, fault);
        let daemon = lab.headless(&lab.cloud.token())?;
        let started = daemon.call(Command::Snapshot)?;
        assert_eq!(started.account, None);
        assert!(started.warning.is_some_and(|text| text.contains(message)));
        if fault == limited.0 {
            thread::sleep(Duration::from_millis(1_100));
        }
        assert_eq!(daemon.call(Command::Folders)?.account, Some(ACCOUNT));
    }

    let lab = Lab::new(DAEMON, Library::new(1))?;
    lab.cloud.fail(0, Fault::Unavailable);
    let daemon = lab.headless("wrong-token")?;
    let error = daemon.call(Command::Folders).unwrap_err().to_string();
    assert!(error.contains("Token validation failed"), "{error}");
    lab.cloud.take_requests();
    assert!(daemon.call(Command::Folders).is_err());
    assert_eq!(lab.cloud.take_requests(), [""; 0]);
    Ok(())
}

#[test]
fn signing_in_again_works_after_any_lost_reply() -> io::Result<()> {
    thread::scope(|scope| {
        let runs: Vec<_> = (0..3)
            .map(|at| {
                scope.spawn(move || -> io::Result<()> {
                    let lab = Lab::new(DAEMON, Library::new(1))?;
                    let daemon = lab.daemon()?;
                    lab.cloud.fail(at, Fault::LostReply);
                    let error = daemon.sign_in(&lab.cloud).unwrap_err().to_string();
                    assert!(error.contains(DROPPED), "request {at}: {error}");
                    assert_eq!(lab.cloud.take_requests().len(), at + 1);
                    assert_eq!(daemon.call(Command::Snapshot)?.account, None);
                    thread::sleep(Duration::from_millis(2_100));
                    assert_eq!(daemon.sign_in(&lab.cloud)?.account, Some(ACCOUNT));
                    daemon.kill()?;
                    let restored = lab.daemon()?.call(Command::Restore)?;
                    assert_eq!(restored.account, Some(ACCOUNT));
                    Ok(())
                })
            })
            .collect();
        runs.into_iter().try_for_each(|run| run.join().unwrap())
    })
}

#[test]
fn stop_and_start_hold_across_a_restart() -> io::Result<()> {
    let mut films = Films::paired()?;
    for (command, stopped) in [(Command::Stop, true), (Command::Start, false)] {
        assert_eq!(films.daemon.call(command)?.stopped, stopped);
        films.daemon.kill()?;
        films.daemon = films.lab.headless(&films.lab.cloud.token())?;
        if stopped {
            let error = films.daemon.plan("films").unwrap_err().to_string();
            assert!(error.contains("Sync is stopped."), "{error}");
        } else {
            films.assert_plans()?;
        }
        assert_eq!(films.daemon.call(Command::Snapshot)?.stopped, stopped);
    }
    Ok(())
}

#[test]
fn another_folder_with_a_copied_marker_is_refused() -> io::Result<()> {
    let films = Films::paired()?;
    let original = films.local.with_extension("original");
    fs::rename(&films.local, &original)?;
    fs::create_dir(&films.local)?;
    fs::copy(original.join(MARKER), films.local.join(MARKER))?;
    let error = films.daemon.plan("films").unwrap_err().to_string();
    assert!(error.contains("Restore the original"), "{error}");
    fs::remove_dir_all(&films.local)?;
    fs::rename(original, &films.local)?;
    films.assert_plans().map(drop)
}

#[test]
fn planted_failure_for_verify() {
    panic!("planted failure in lab-faults");
}
