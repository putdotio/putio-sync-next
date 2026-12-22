#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, SOCKET, Snapshot, wire};
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const LANES: usize = 8;
const PROMPT: Duration = Duration::from_secs(1);

struct Shows {
    lab: Lab,
    daemon: Daemon,
    remote: u64,
    local: PathBuf,
}

impl Shows {
    fn new(folders: u64, files: u64) -> io::Result<Self> {
        let mut library = Library::new(224);
        let remote = library.folder(0, "Shows");
        library.grow(remote, folders, files);
        let lab = Lab::new(DAEMON, library)?;
        let local = lab.local("shows")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        daemon.pair("shows", &local, remote)?;
        lab.cloud.take_requests();
        lab.cloud.take_peak();
        Ok(Self {
            lab,
            daemon,
            remote,
            local,
        })
    }

    fn assert_plans(&self) -> io::Result<()> {
        let expected = self.lab.cloud.library(|library| library.tree(self.remote));
        let plan = self.daemon.plan("shows")?;
        assert_eq!(plan.len(), expected.len());
        for item in plan {
            assert_eq!(expected.get(&item.path).copied(), item.remote);
        }
        Ok(())
    }

    fn wait_for_requests(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = 0;
        while seen < count {
            assert!(Instant::now() < deadline, "saw {seen} of {count} requests");
            thread::sleep(Duration::from_millis(5));
            seen += self.lab.cloud.take_requests().len();
        }
    }

    fn prompt(&self, command: Command) -> io::Result<Snapshot> {
        let start = Instant::now();
        let snapshot = self.daemon.call(command)?;
        assert!(start.elapsed() < PROMPT, "took {:?}", start.elapsed());
        Ok(snapshot)
    }
}

#[test]
fn a_distant_server_does_not_time_out_a_wide_library() -> io::Result<()> {
    let shows = Shows::new(400, 400)?;
    shows.lab.cloud.set_link(Link {
        delay: Duration::from_millis(100),
        pace: Duration::ZERO,
    });
    let start = Instant::now();
    shows.assert_plans()?;
    println!("400 folders at 100 ms: {:?}", start.elapsed());
    assert_eq!(shows.lab.cloud.take_peak(), LANES);
    Ok(())
}

#[test]
fn a_page_may_take_longer_than_one_stall() -> io::Result<()> {
    let shows = Shows::new(0, 1_000)?;
    shows.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(1_300),
    });
    let start = Instant::now();
    shows.assert_plans()?;
    assert!(start.elapsed() > Duration::from_secs(10));
    Ok(())
}

#[test]
fn status_and_stop_answer_while_a_request_hangs() -> io::Result<()> {
    for control in [Command::Stop, Command::Logout] {
        let shows = Shows::new(20, 100)?;
        shows.lab.cloud.fail(3, Fault::Stall);
        thread::scope(|scope| -> io::Result<()> {
            let plan = scope.spawn(|| shows.daemon.plan("shows"));
            shows.wait_for_requests(4);
            let queued = scope.spawn(|| shows.daemon.call(Command::Folders));
            let status = shows.prompt(Command::Snapshot)?;
            assert_eq!(status.account, Some(ACCOUNT));
            assert_eq!(status.folders.unwrap().pairs.len(), 1);

            let stopping = matches!(control, Command::Stop);
            let after = shows.prompt(control)?;
            assert_eq!(after.stopped, stopping);
            assert_eq!(after.account, stopping.then_some(ACCOUNT));
            let error = plan.join().unwrap().unwrap_err().to_string();
            assert!(error.contains("Cancelled by"), "{error}");
            assert!(queued.join().unwrap().is_err());
            Ok(())
        })?;
        shows.lab.cloud.take_requests();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(shows.lab.cloud.take_requests(), [""; 0]);
        assert_eq!(std::fs::read_dir(&shows.local)?.count(), 1);
        if shows.prompt(Command::Snapshot)?.stopped {
            shows.daemon.call(Command::Start)?;
            shows.assert_plans()?;
        }
    }
    Ok(())
}

#[test]
fn a_command_sent_during_a_scan_runs_after_it() -> io::Result<()> {
    let shows = Shows::new(20, 100)?;
    shows.lab.cloud.set_link(Link {
        delay: Duration::from_millis(100),
        pace: Duration::ZERO,
    });
    thread::scope(|scope| {
        let plan = scope.spawn(|| shows.assert_plans());
        shows.wait_for_requests(2);
        let folders = shows.daemon.call(Command::Folders)?;
        assert!(folders.folders.unwrap().choices.len() > 1);
        plan.join().unwrap()
    })
}

#[test]
fn a_rate_limit_pauses_every_parallel_request() -> io::Result<()> {
    let shows = Shows::new(100, 100)?;
    shows.lab.cloud.set_link(Link {
        delay: Duration::from_millis(20),
        pace: Duration::ZERO,
    });
    shows.lab.cloud.fail(30, Fault::Limited(3_600));
    let error = shows.daemon.plan("shows").unwrap_err().to_string();
    assert!(error.contains("Rate limited"), "{error}");
    thread::sleep(Duration::from_millis(200));
    let sent = shows.lab.cloud.take_requests().len();
    assert!((31..=30 + LANES).contains(&sent), "{sent}");
    assert!(shows.daemon.plan("shows").is_err());
    assert_eq!(shows.lab.cloud.take_requests(), [""; 0]);
    Ok(())
}

#[test]
fn a_waiting_client_hears_that_its_command_still_runs() -> io::Result<()> {
    let shows = Shows::new(3, 10)?;
    shows.lab.cloud.fail(3, Fault::Stall);
    let mut client = UnixStream::connect(shows.lab.profile().join(SOCKET))?;
    client.set_read_timeout(Some(Duration::from_secs(8)))?;
    wire::send(
        &client,
        Command::Plan {
            account: ACCOUNT,
            name: "shows".into(),
        },
    )?;
    let mut first = [0];
    client.read_exact(&mut first)?;
    assert_eq!(&first, b" ");
    let mut rest = String::new();
    client.set_read_timeout(Some(Duration::from_secs(15)))?;
    client.read_to_string(&mut rest)?;
    assert!(rest.contains("The connection to put.io failed."), "{rest}");
    Ok(())
}

#[test]
fn stopping_a_token_check_keeps_the_token() -> io::Result<()> {
    let lab = Lab::new(DAEMON, Library::new(1))?;
    lab.cloud.fail(0, Fault::LostReply);
    lab.cloud.fail(1, Fault::Stall);
    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud.take_requests();
    thread::scope(|scope| -> io::Result<()> {
        let check = scope.spawn(|| daemon.call(Command::Folders));
        let deadline = Instant::now() + Duration::from_secs(5);
        while lab.cloud.take_requests().is_empty() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(daemon.call(Command::Stop)?.stopped);
        assert!(check.join().unwrap().is_err());
        Ok(())
    })?;
    assert_eq!(daemon.call(Command::Start)?.account, Some(ACCOUNT));
    Ok(())
}

#[test]
fn the_folder_limit_plans_and_one_more_is_refused() -> io::Result<()> {
    let shows = Shows::new(4_094, 20_000)?;
    let start = Instant::now();
    shows.assert_plans()?;
    println!("4096 folders: {:?}", start.elapsed());
    shows
        .lab
        .cloud
        .library(|library| library.folder(shows.remote, "One more"));
    let error = shows.daemon.plan("shows").unwrap_err().to_string();
    assert!(error.contains("Select a smaller folder"), "{error}");
    Ok(())
}
