//! Another program, such as a database tool, holds the database of Sync for a moment.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{io, thread};
use sync_client::Command;
use sync_lab::{Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");

struct Case {
    lab: Lab,
    daemon: Daemon,
    local: PathBuf,
    database: rusqlite::Connection,
}

/// Two files, one at a time. The first is on its way.
fn downloading(interval: Duration) -> io::Result<Case> {
    let mut library = Library::new(22);
    let films = library.folder(0, "Films");
    for name in ["a.mkv", "b.mkv"] {
        library.file(films, name, 200_000);
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, interval));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud.hold();
    daemon.pair("films", &local, films)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
        if folders.pairs[0]
            .downloads
            .is_some_and(|all| all.running == 1)
        {
            break;
        }
        assert!(Instant::now() < deadline, "{folders:?}");
        thread::sleep(Duration::from_millis(20));
    }
    let database = rusqlite::Connection::open(lab.profile().join("runtime.sqlite"));
    let database = database.map_err(io::Error::other)?;
    let patience = database.busy_timeout(Duration::from_secs(10));
    patience.map_err(io::Error::other)?;
    Ok(Case {
        lab,
        daemon,
        local,
        database,
    })
}

impl Case {
    /// The download ends while the database is locked. Nothing here sends a command to Sync.
    fn lock(&self, during: &str) -> io::Result<()> {
        let run = |text: &str| self.database.execute_batch(text).map_err(io::Error::other);
        run("BEGIN EXCLUSIVE")?;
        self.lab.cloud.release();
        thread::sleep(Duration::from_secs(2));
        run(during)?;
        self.lab.cloud.take_requests();
        run("COMMIT")
    }

    fn here(&self) -> usize {
        let names = ["a.mkv", "b.mkv"];
        let here = names.iter().filter(|name| self.local.join(name).exists());
        here.count()
    }
}

#[test]
fn downloads_continue_by_themselves_after_another_program_locked_the_database() -> io::Result<()> {
    let case = downloading(Duration::from_secs(3600))?;
    case.lock("")?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while case.here() < 2 {
        assert!(Instant::now() < deadline, "{} of 2 arrived", case.here());
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[test]
fn a_stop_that_was_saved_while_the_database_was_locked_holds() -> io::Result<()> {
    let case = downloading(Duration::from_millis(500))?;
    case.lock("UPDATE runtime SET stopped=1,cursor=cursor+1")?;
    thread::sleep(Duration::from_secs(8));
    assert_eq!(case.here(), 0);
    assert_eq!(case.lab.cloud.take_requests(), [""; 0]);
    assert!(case.daemon.call(Command::Snapshot)?.stopped);
    Ok(())
}
