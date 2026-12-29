#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, Downloads, Snapshot};
use sync_lab::installed::Installed;
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);
const FULL: u32 = 1_048_576;

struct Case {
    lab: Lab,
    local: PathBuf,
    remote: u64,
}

impl Case {
    fn new(at_once: usize, fill: impl FnOnce(&mut Library, u64)) -> io::Result<Self> {
        let mut library = Library::new(19);
        let remote = library.folder(0, "Films");
        fill(&mut library, remote);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((at_once, HOUR));
        let local = lab.local("films")?;
        Ok(Self { lab, local, remote })
    }

    fn pair(&self) -> io::Result<Daemon> {
        let daemon = self.lab.headless(&self.lab.cloud.token())?;
        daemon.pair("films", &self.local, self.remote)?;
        Ok(daemon)
    }

    /// Pair with a shared speed limit. A slow transfer never pauses long enough to time out.
    fn slow(&self, kib: u32) -> io::Result<Daemon> {
        let daemon = self.lab.headless(&self.lab.cloud.token())?;
        limit(&daemon, kib)?;
        daemon.pair("films", &self.local, self.remote)?;
        Ok(daemon)
    }

    fn arrived(&self) -> io::Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(&self.local)? {
            let name = entry?.file_name();
            count += usize::from(!name.to_string_lossy().starts_with(".putio-sync"));
        }
        Ok(count)
    }
}

fn limit(daemon: &Daemon, kib: u32) -> io::Result<()> {
    let revision = daemon.call(Command::Snapshot)?.revision;
    daemon.call(Command::SetLimit { revision, kib }).map(drop)
}

fn shown(snapshot: Snapshot) -> Option<Downloads> {
    let folders = snapshot.folders?;
    folders.pairs.first()?.downloads
}

fn wait(
    daemon: &Daemon,
    what: &str,
    done: impl Fn(Option<Downloads>) -> bool,
) -> io::Result<Option<Downloads>> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found = shown(daemon.call(Command::Snapshot)?);
        if done(found) {
            return Ok(found);
        }
        assert!(Instant::now() < deadline, "{what}: {found:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn counts(found: Option<Downloads>) -> (u64, u64, u64) {
    found.map_or((0, 0, 0), |found| {
        (found.running, found.waiting, found.held)
    })
}

#[test]
fn folder_limits_are_independent_and_survive_restart() -> io::Result<()> {
    let mut library = Library::new(19);
    for name in ["Films", "Music"] {
        library.folder(0, name);
    }
    let sync = Installed::new(env!("CARGO_BIN_EXE_lab-cli"), DAEMON, library)?;
    let lab = &sync.lab;
    let profile = lab.profile().to_string_lossy().into_owned();
    let cli = |args: &[&str]| sync.cli(&[&["--profile", &profile], args].concat());
    let daemon = lab.headless(&lab.cloud.token())?;
    limit(&daemon, 512)?;
    for name in ["Films", "Music"] {
        let local = lab.local(name)?;
        let remote = format!("/{name}");
        let added = cli(&["add", &remote, &local.to_string_lossy(), "--yes"])?;
        assert_eq!(added.code, Some(0), "{added:?}");
    }
    let check = |snapshot: Snapshot, films, music| {
        assert_eq!(snapshot.download_limit_kib, 512);
        let pairs = snapshot.folders.expect("paired folders").pairs;
        assert_eq!(pairs.len(), 2);
        for (name, expected) in [("Films", films), ("Music", music)] {
            let pair = pairs.iter().find(|pair| pair.name == name).expect(name);
            assert_eq!(pair.download_limit_kib, expected, "{name}");
        }
        snapshot.revision
    };
    let original = check(daemon.call(Command::Snapshot)?, None, None);
    let shown = cli(&["snapshot"])?;
    assert!(
        shown
            .out
            .contains(&format!("Revision {original} | Download limit: 512 KiB/s")),
        "{shown:?}"
    );
    assert_eq!(shown.out.matches("Inherited: 512 KiB/s").count(), 2);
    let edit = |account: u64, revision: u64, value: &str| {
        cli(&[
            "folders",
            "limit",
            &account.to_string(),
            &revision.to_string(),
            "Films",
            value,
        ])
    };
    let wrong = edit(ACCOUNT + 1, original, "64")?;
    assert_eq!(wrong.code, Some(1), "{wrong:?}");
    let set = edit(ACCOUNT, original, "64")?;
    assert_eq!(set.code, Some(0), "{set:?}");
    assert!(set.out.contains("Effective: 64 KiB/s"), "{set:?}");
    let current = check(daemon.call(Command::Snapshot)?, Some(64), None);
    assert_ne!(current, original);

    let music = |account, revision| Command::SetFolderLimit {
        account,
        revision,
        name: "Music".into(),
        kib: Some(1024),
    };
    for command in [music(ACCOUNT, original), music(ACCOUNT + 1, current)] {
        assert!(daemon.call(command).is_err());
        let unchanged = check(daemon.call(Command::Snapshot)?, Some(64), None);
        assert_eq!(unchanged, current);
    }
    let both = daemon.call(music(ACCOUNT, current))?;
    let revision = check(both, Some(64), Some(1024));
    let shown = cli(&["snapshot"])?;
    assert!(
        shown
            .out
            .contains("Folder limit: 1024 KiB/s | Effective: 512 KiB/s"),
        "{shown:?}"
    );
    let stale = edit(ACCOUNT, current, "inherit")?;
    assert_eq!(stale.code, Some(1), "{stale:?}");
    check(daemon.call(Command::Snapshot)?, Some(64), Some(1024));
    let reset = edit(ACCOUNT, revision, "inherit")?;
    assert_eq!(reset.code, Some(0), "{reset:?}");
    assert!(reset.out.contains("Inherited: 512 KiB/s"), "{reset:?}");
    check(daemon.call(Command::Snapshot)?, None, Some(1024));
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    check(daemon.call(Command::Snapshot)?, None, Some(1024));
    Ok(())
}

#[test]
fn changing_a_folder_limit_keeps_the_active_download() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        library.file(remote, "film.mkv", 1_600_000);
    })?;
    case.lab.cloud.hold();
    let daemon = case.pair()?;
    let received = |found: Option<Downloads>| found.map_or(0, |found| found.received);
    wait(&daemon, "no bytes", |found| received(found) > 0)?;
    let set = |kib| {
        let revision = daemon.call(Command::Snapshot)?.revision;
        daemon.call(Command::SetFolderLimit {
            account: ACCOUNT,
            revision,
            name: "films".into(),
            kib,
        })
    };
    set(Some(64))?;
    let start = Instant::now();
    case.lab.cloud.release();
    wait(&daemon, "no progress under the folder limit", |found| {
        assert!(found.is_some(), "download finished without pacing");
        received(found) >= 192 * 1024
    })?;
    // Allow for the first block and reads already in flight at the edit.
    assert!(start.elapsed() >= Duration::from_secs(1));
    let reset = Instant::now();
    set(None)?;
    wait(&daemon, "still downloading", |found| {
        assert!(
            reset.elapsed() < Duration::from_secs(10),
            "folder cap still active"
        );
        found.is_none()
    })?;
    assert_eq!(case.arrived()?, 1);
    let mut requests = case.lab.cloud.take_requests();
    requests.retain(|line| line.starts_with("GET https://s1.put.io/"));
    assert_eq!(requests.len(), 1, "{requests:?}");
    Ok(())
}

#[test]
fn a_slow_download_shows_files_and_bytes_until_it_ends() -> io::Result<()> {
    const SIZE: u64 = 1_600_000;
    let case = Case::new(2, |library, remote| {
        for index in 0..6 {
            library.file(remote, format!("{index}.mkv"), SIZE);
        }
    })?;
    let daemon = case.slow(16)?;
    let found = wait(&daemon, "no bytes of two files", |found| {
        counts(found) == (2, 4, 0) && found.is_some_and(|found| found.received >= 40_000)
    })?;
    assert_eq!(found.map(|found| found.total), Some(2 * SIZE));
    let mut requests = case.lab.cloud.take_requests();
    requests.retain(|line| line.starts_with("GET https://s1.put.io/"));
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests.iter().all(|line| line.ends_with("bytes=0-")));
    limit(&daemon, FULL)?;

    let mut left = 6;
    while let Some(found) = shown(daemon.call(Command::Snapshot)?) {
        let now = found.running + found.waiting;
        assert!(now <= left && found.running <= 2, "{found:?} after {left}");
        assert!(found.received <= found.total, "{found:?}");
        assert_eq!(found.total, found.running * SIZE);
        left = now;
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(case.arrived()?, 6);
    Ok(())
}

#[test]
fn a_resumed_file_counts_the_saved_bytes() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        library.file(remote, "film.mkv", 1_600_000);
    })?;
    let daemon = case.slow(16)?;
    let received = |found: Option<Downloads>| found.map_or(0, |found| found.received);
    let before = wait(&daemon, "no bytes", |found| received(found) >= 40_000)?;
    let stopped = daemon.call(Command::Stop)?;
    assert_eq!(shown(stopped), None);
    let deadline = Instant::now() + Duration::from_secs(60);
    while case.lab.cloud.open() > 0 {
        assert!(Instant::now() < deadline, "still downloading");
        thread::sleep(Duration::from_millis(5));
    }
    daemon.call(Command::Start)?;
    let again = wait(&daemon, "no resume", |found| counts(found).0 == 1)?;
    assert!(received(again) >= received(before), "{again:?} {before:?}");
    limit(&daemon, FULL)?;
    wait(&daemon, "not idle", |found| found.is_none())?;
    assert_eq!(case.arrived()?, 1);
    Ok(())
}

/// Whether status says that nothing is left to do.
fn finished(snapshot: Snapshot) -> bool {
    snapshot.warning.is_none() && shown(snapshot).is_none()
}

#[test]
fn status_looks_finished_only_after_every_file_arrived() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        for index in 0..3 {
            library.file(remote, format!("{index}.mkv"), 100_000);
        }
    })?;
    case.lab.cloud.hold();
    let daemon = case.lab.headless(&case.lab.cloud.token())?;
    assert!(!finished(daemon.pair("films", &case.local, case.remote)?));
    let stays = |daemon: &Daemon| -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let snapshot = daemon.call(Command::Snapshot)?;
            let started = counts(shown(snapshot.clone())) == (1, 2, 0);
            assert!(!finished(snapshot), "looks finished");
            if started {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "no download");
        }
    };
    stays(&daemon)?;
    daemon.call(Command::Stop)?;
    assert!(!finished(daemon.call(Command::Start)?));
    stays(&daemon)?;
    daemon.kill()?;
    let daemon = case.lab.headless(&case.lab.cloud.token())?;
    stays(&daemon)?;
    case.lab.cloud.release();
    wait_for(&daemon, "never finished", finished)?;
    assert_eq!(case.arrived()?, 3);
    Ok(())
}

#[test]
fn a_failed_first_check_is_named_until_put_io_answers() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        library.file(remote, "film.mkv", 100_000);
    })?;
    let daemon = case.lab.headless(&case.lab.cloud.token())?;
    // The first check is still waiting for its first answer when the network goes away.
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(500),
        pace: Duration::ZERO,
    });
    daemon.pair("films", &case.local, case.remote)?;
    case.lab.cloud.set_offline(true);
    let named = |snapshot: Snapshot| {
        let warning = snapshot.warning.unwrap_or_default();
        snapshot.folders.is_some() && warning.contains("films: Cannot check put.io")
    };
    wait_for(&daemon, "no problem", named)?;
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        assert!(named(daemon.call(Command::Snapshot)?));
    }
    case.lab.cloud.set_offline(false);
    case.lab.cloud.set_link(Link::default());
    wait_for(&daemon, "not idle", finished)?;
    assert_eq!(case.arrived()?, 1);
    Ok(())
}

fn wait_for(daemon: &Daemon, what: &str, done: impl Fn(Snapshot) -> bool) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done(daemon.call(Command::Snapshot)?) {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn a_file_counts_once_after_its_folder_was_read_only() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        let extras = library.folder(remote, "Extras");
        let deep = library.folder(extras, "Deep");
        library.file(deep, "a.mkv", 160_000);
    })?;
    let extras = case.local.join("Extras");
    fs::create_dir(&extras)?;
    fs::set_permissions(&extras, Permissions::from_mode(0o555))?;
    let daemon = case.slow(16)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let snapshot = daemon.call(Command::Snapshot)?;
        let warning = snapshot.warning.clone().unwrap_or_default();
        if warning.contains("cannot write to the folder of Extras/Deep/a.mkv") {
            assert_eq!(counts(shown(snapshot)), (0, 1, 0));
            break;
        }
        assert!(Instant::now() < deadline, "no failure: {warning}");
        thread::sleep(Duration::from_millis(10));
    }
    fs::set_permissions(&extras, Permissions::from_mode(0o755))?;
    let running = wait(&daemon, "no start", |found| counts(found).0 == 1)?;
    assert_eq!(counts(running), (1, 0, 0));
    let ended = wait(&daemon, "still running", |found| counts(found).0 == 0)?;
    assert_eq!(ended, None);
    assert!(extras.join("Deep/a.mkv").try_exists()?);
    assert_eq!(daemon.call(Command::Snapshot)?.warning, None);
    Ok(())
}

#[test]
fn a_file_that_failed_three_times_is_held_until_retry() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        library.file(remote, "bad.mkv", 100_000);
        library.file(remote, "good.mkv", 100_000);
    })?;
    case.lab.cloud.damage_file(Some("bad.mkv"));
    let daemon = case.pair()?;
    wait(&daemon, "never held", |found| counts(found) == (0, 0, 1))?;
    assert_eq!(case.arrived()?, 1);
    case.lab.cloud.damage_file(None);
    let reply = daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    assert_eq!(counts(shown(reply)), (0, 1, 0));
    wait(&daemon, "not idle", |found| found.is_none())?;
    assert_eq!(case.arrived()?, 2);
    Ok(())
}

#[test]
fn files_without_space_or_without_their_drive_still_wait() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        for index in 0..30 {
            library.promise(remote, format!("{index:02}.mkv"), (1 << 50) - index);
        }
        library.file(remote, "small.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not set aside", |found| {
        counts(found) == (0, 30, 0)
    })?;
    assert_eq!(case.arrived()?, 1);
    let stays = || -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            let found = shown(daemon.call(Command::Snapshot)?);
            assert_eq!(counts(found), (0, 30, 0));
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    };
    stays()?;
    fs::rename(&case.local, case.local.with_file_name("away"))?;
    stays()?;
    Ok(())
}

#[test]
fn status_stays_fast_with_five_thousand_waiting_files() -> io::Result<()> {
    let case = Case::new(1, |library, remote| {
        for index in 0..=5_000 {
            library.file(remote, format!("{index:04}.mkv"), 1_000_000);
        }
    })?;
    let daemon = case.slow(1)?;
    let all = |found| counts(found) == (1, 5_000, 0);
    wait(&daemon, "not every file waits", all)?;
    let mut times = Vec::new();
    for _ in 0..50 {
        let start = Instant::now();
        let found = shown(daemon.call(Command::Snapshot)?);
        times.push(start.elapsed());
        assert!(all(found), "{found:?}");
    }
    times.sort();
    let median = times[times.len() / 2];
    println!("median {median:?}, slowest {:?}", times[times.len() - 1]);
    assert!(median < Duration::from_millis(50), "{median:?}");
    Ok(())
}
