#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Action, Command, Snapshot};
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);
const LIMIT: Duration = Duration::from_secs(60);

type Files = BTreeMap<PathBuf, Vec<u8>>;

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

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    /// The put.io files with these IDs, by their local path.
    fn listed(&self, ids: &[u64]) -> io::Result<Files> {
        self.lab.cloud.library(|library| {
            let files = library.tree(self.remote).into_iter();
            let files = files.filter(|(_, id)| ids.contains(id));
            files
                .map(|(path, id)| Ok((path, library.bytes(id)?)))
                .collect()
        })
    }

    /// Wait as long as more files arrive.
    fn wait(&self, expected: &Files) -> io::Result<()> {
        let (mut last, mut deadline) = (0, Instant::now() + LIMIT);
        loop {
            let found = files(&self.local)?;
            if found == *expected {
                return Ok(());
            }
            if found.len() != last {
                (last, deadline) = (found.len(), Instant::now() + LIMIT);
            }
            assert!(Instant::now() < deadline, "{last} files do not match");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Take the requests for file bytes. Any request that changes put.io fails the test.
    fn sent(&self) -> Vec<String> {
        let mut requests = self.lab.cloud.take_requests();
        for line in &requests {
            let read =
                line.starts_with("GET ") || line.starts_with("POST /v2/files/list/continue?");
            assert!(read, "{line}");
        }
        requests.retain(|line| line.starts_with("GET https://s1.put.io/"));
        requests
    }
}

fn until(what: &str, mut done: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + LIMIT;
    while !done()? {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn restore(daemon: &Daemon, remote: u64) -> io::Result<Snapshot> {
    daemon.call(Command::RestoreDeleted {
        account: ACCOUNT,
        name: "films".into(),
        remote,
    })
}

/// Look at both folders again, and wait until that is done.
fn look_again(daemon: &Daemon) -> io::Result<()> {
    daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    thread::sleep(Duration::from_secs(1));
    until("still busy", || {
        let folders = daemon.call(Command::Folders)?.folders;
        Ok(folders.is_some_and(|folders| folders.pairs[0].downloads.is_none()))
    })
}

/// The IDs of the deleted files. Nothing else may be in the plan.
fn deleted(daemon: &Daemon) -> io::Result<Vec<u64>> {
    let plan = daemon.plan("films")?;
    let files = plan.iter();
    let files = files.filter(|item| item.action != Action::DeletedInside);
    let ids = files.map(|item| {
        assert_eq!(item.action, Action::Deleted, "{item:?}");
        item.remote.expect("an ID")
    });
    Ok(ids.collect())
}

fn files(root: &Path) -> io::Result<Files> {
    let (mut found, mut pending) = (Files::new(), vec![root.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let (name, path) = (entry.file_name(), entry.path());
            if name.to_string_lossy().starts_with(".putio-sync") {
                continue;
            }
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else {
                let name = path.strip_prefix(root).map_err(io::Error::other)?;
                found.insert(name.to_owned(), fs::read(&path)?);
            }
        }
    }
    Ok(found)
}

#[test]
fn restored_files_arrive_once_after_a_kill_and_stay_deleted_afterwards() -> io::Result<()> {
    let mut ids = Vec::new();
    let case = Case::new(1, |library, remote| {
        let show = library.folder(remote, "Show");
        ids.push(library.file(show, "01.mkv", 1_500_000));
        ids.push(library.file(show, "02.mkv", 1_000));
        ids.push(library.file(remote, "deleted.mkv", 1_000));
        ids.push(library.file(remote, "kept.mkv", 1_000));
    })?;
    let daemon = case.start()?;
    daemon.pair("films", &case.local, case.remote)?;
    case.wait(&case.listed(&ids)?)?;
    fs::remove_dir_all(case.local.join("Show"))?;
    fs::remove_file(case.local.join("deleted.mkv"))?;
    daemon.kill()?;

    let daemon = case.start()?;
    look_again(&daemon)?;
    assert_eq!(deleted(&daemon)?, ids[..3]);
    assert!(restore(&daemon, ids[3]).is_err());
    assert!(restore(&daemon, case.remote).is_err());
    case.wait(&case.listed(&ids[3..])?)?;
    case.sent();

    case.lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(10),
    });
    restore(&daemon, ids[0])?;
    until("no download", || Ok(!case.sent().is_empty()))?;
    thread::sleep(Duration::from_millis(100));
    restore(&daemon, ids[1])?;
    assert_eq!(files(&case.local)?.len(), 1);
    assert_eq!(case.sent(), [""; 0]);
    daemon.kill()?;
    let daemon = case.start()?;
    let expected = case.listed(&[ids[0], ids[1], ids[3]])?;
    case.wait(&expected)?;
    let requests = case.sent();
    assert_eq!(requests.len(), 2, "{requests:?}");
    let resumed = requests.iter().filter(|line| !line.ends_with("bytes=0-"));
    assert_eq!(resumed.count(), 1, "{requests:?}");
    look_again(&daemon)?;
    assert_eq!(files(&case.local)?, expected);
    assert_eq!(deleted(&daemon)?, ids[2..3]);

    fs::remove_dir_all(case.local.join("Show"))?;
    look_again(&daemon)?;
    daemon.kill()?;
    let daemon = case.start()?;
    look_again(&daemon)?;
    assert_eq!(deleted(&daemon)?, ids[..3]);
    assert_eq!(files(&case.local)?, case.listed(&ids[3..])?);
    assert_eq!(case.sent(), [""; 0]);
    assert_eq!(case.lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn a_reviewed_restore_cannot_expand_to_a_folder_or_follow_a_stale_row() -> io::Result<()> {
    let (mut show, mut episode, mut sibling) = (0, 0, 0);
    let case = Case::new(1, |library, root| {
        show = library.folder(root, "Show");
        episode = library.file(show, "one.mkv", 512);
        sibling = library.file(show, "two.mkv", 512);
    })?;
    let daemon = case.start()?;
    daemon.pair("films", &case.local, case.remote)?;
    case.wait(&case.listed(&[episode, sibling])?)?;
    until("waiting for both receipts", || {
        let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
        Ok(folders.pairs[0].state == Some(sync_client::State::UpToDate))
    })?;
    fs::remove_dir_all(case.local.join("Show"))?;
    look_again(&daemon)?;
    case.sent();
    let review = |daemon: &Daemon| -> io::Result<String> {
        let snapshot = daemon.call(Command::Plan {
            account: ACCOUNT,
            name: "films".into(),
        })?;
        let plan = snapshot.folders.unwrap().plan.unwrap();
        assert!(
            plan.items
                .iter()
                .any(|row| row.remote == Some(episode) && row.action == Action::Deleted)
        );
        Ok(plan.token)
    };
    let request = |token, remote| Command::RestoreFile {
        account: ACCOUNT,
        name: "films".into(),
        remote,
        token,
    };
    let expired = review(&daemon)?;
    daemon.kill()?;
    let daemon = case.start()?;
    assert!(daemon.call(request(expired, episode)).is_err());
    let old = review(&daemon)?;
    review(&daemon)?;
    assert!(daemon.call(request(old, episode)).is_err());
    assert!(daemon.call(request(review(&daemon)?, show)).is_err());
    let wrong_account = Command::RestoreFile {
        account: ACCOUNT + 1,
        name: "films".into(),
        remote: episode,
        token: review(&daemon)?,
    };
    assert!(daemon.call(wrong_account).is_err());
    let before_edit = review(&daemon)?;
    let revision = daemon.call(Command::Snapshot)?.revision;
    daemon.call(Command::SetLimit { revision, kib: 512 })?;
    assert!(daemon.call(request(before_edit, episode)).is_err());
    let before_rename = review(&daemon)?;
    case.lab
        .cloud
        .library(|library| library.rename(episode, "renamed.mkv"))?;
    assert!(daemon.call(request(before_rename, episode)).is_err());
    assert!(!case.local.join("Show").try_exists()?);
    assert!(case.sent().is_empty());

    let token = review(&daemon)?;
    daemon.call(request(token.clone(), episode))?;
    assert!(daemon.call(request(token, sibling)).is_err());
    case.wait(&case.listed(&[episode])?)?;
    assert_eq!(deleted(&daemon)?, [sibling]);
    assert_eq!(case.sent().len(), 1);
    Ok(())
}

// The final rename is visible before the daemon commits its receipt.
fn wait_for_receipts(daemon: &Daemon) -> io::Result<()> {
    until("waiting for the last download receipt", || {
        let folders = daemon.call(Command::Snapshot)?.folders;
        Ok(folders.is_some_and(|folders| {
            let pair = &folders.pairs[0];
            pair.downloads.is_none() && pair.state == Some(sync_client::State::UpToDate)
        }))
    })
}

#[test]
fn many_deleted_files_are_listed_in_pages_and_restored_together() -> io::Result<()> {
    const COUNT: u64 = 300;
    let long = "long name ".repeat(20);
    let mut show = 0;
    let mut other = 0;
    let case = Case::new(4, |library, remote| {
        show = library.folder(remote, "Show");
        for season in 0..COUNT / 30 {
            let season = library.folder(show, format!("Season {season:03} {long}end"));
            for index in 0..30 {
                library.file(season, format!("Episode {index:02} {long}end.mkv"), 10);
            }
        }
        other = library.file(remote, "other.mkv", 10);
    })?;
    let ids: Vec<_> = case.lab.cloud.library(|library| {
        let files = library.items(case.remote).into_iter();
        files
            .filter(|item| !item.folder)
            .map(|item| item.id)
            .collect()
    });
    let daemon = case.start()?;
    daemon.pair("films", &case.local, case.remote)?;
    let all = case.listed(&ids)?;
    let step = |name: &str, start: Instant| println!("{name}: {:?}", start.elapsed());
    let start = Instant::now();
    case.wait(&all)?;
    wait_for_receipts(&daemon)?;
    step("downloaded", start);
    for path in all.keys() {
        fs::remove_file(case.local.join(path))?;
    }
    let start = Instant::now();
    look_again(&daemon)?;
    step("removals recorded", start);

    let start = Instant::now();
    let reply = daemon.call(Command::Plan {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    step("plan", start);
    assert!(start.elapsed() < Duration::from_secs(5));
    let plan = reply.folders.and_then(|folders| folders.plan);
    let plan = plan.expect("a plan");
    assert_eq!(plan.total, 0);
    assert!(plan.next.is_some() && plan.items.len() < ids.len());

    let more = || Command::More {
        token: plan.token.clone(),
        after: plan.next.unwrap(),
    };
    let reply = daemon.call(more())?;
    let second = reply.folders.and_then(|folders| folders.plan).unwrap();
    assert_eq!(second.token, plan.token);
    let file = second
        .items
        .iter()
        .find(|item| item.action == Action::Deleted)
        .expect("a deleted file on the second page");
    let remote = file.remote.expect("a file ID");
    assert!(!plan.items.iter().any(|item| item.remote == Some(remote)));
    let expected = case.listed(&[remote])?;
    assert!(expected.contains_key(&file.path));
    case.sent();
    daemon.call(Command::RestoreFile {
        account: ACCOUNT,
        name: "films".into(),
        remote,
        token: plan.token.clone(),
    })?;
    let expired = daemon.call(more()).unwrap_err();
    assert!(expired.to_string().contains("Run the command again."));
    case.wait(&expected)?;
    wait_for_receipts(&daemon)?;
    assert_eq!(files(&case.local)?, expected);
    assert_eq!(case.sent().len(), 1);

    fs::remove_file(case.local.join(&file.path))?;
    look_again(&daemon)?;
    assert_eq!(deleted(&daemon)?.len(), ids.len());

    let start = Instant::now();
    restore(&daemon, show)?;
    step("restore", start);
    assert!(start.elapsed() < Duration::from_secs(5));
    until("nothing returns", || Ok(files(&case.local)?.len() > 5))?;
    let start = Instant::now();
    let plan = daemon.plan("films")?;
    step("plan during the downloads", start);
    assert!(start.elapsed() < Duration::from_secs(5));
    let left = plan.iter().filter(|item| item.action == Action::Deleted);
    let left: Vec<_> = left.map(|item| item.remote).collect();
    assert_eq!(left, [Some(other)]);
    let restored: Vec<_> = ids.iter().copied().filter(|id| *id != other).collect();
    case.wait(&case.listed(&restored)?)?;
    look_again(&daemon)?;
    assert_eq!(deleted(&daemon)?, [other]);
    assert_eq!(files(&case.local)?.len(), restored.len());
    Ok(())
}

/// Removals are recorded in turns, so commands and other downloads do not wait for all of them.
/// `RESTORE_COUNT` changes the number of files for a measurement.
#[test]
fn many_removals_leave_time_for_commands_and_other_downloads() -> io::Result<()> {
    let count = std::env::var("RESTORE_COUNT").ok();
    let count: usize = count
        .map_or(Ok(200), |text| text.parse())
        .map_err(io::Error::other)?;
    let case = Case::new(4, |library, remote| {
        for index in 0..count {
            library.file(remote, format!("Episode {index:04}.mkv"), 10);
        }
    })?;
    let ids = || -> Vec<u64> {
        case.lab.cloud.library(|library| {
            let files = library.items(case.remote).into_iter();
            files
                .filter(|item| !item.folder)
                .map(|item| item.id)
                .collect()
        })
    };
    let daemon = case.start()?;
    daemon.pair("films", &case.local, case.remote)?;
    let all = case.listed(&ids())?;
    case.wait(&all)?;
    look_again(&daemon)?;
    for path in all.keys() {
        fs::remove_file(case.local.join(path))?;
    }
    let new = case
        .lab
        .cloud
        .library(|library| library.file(case.remote, "new.mkv", 10));
    case.sent();
    let cursor = daemon.call(Command::Snapshot)?.cursor;
    let start = Instant::now();
    daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    let (mut longest, mut started) = (Duration::ZERO, None);
    let (mut last, mut changed) = (0, start);
    while changed.elapsed() < Duration::from_secs(1) || last < count as u64 {
        let call = Instant::now();
        let steps = daemon.call(Command::Snapshot)?.cursor - cursor;
        longest = longest.max(call.elapsed());
        if steps != last {
            (last, changed) = (steps, Instant::now());
        }
        if started.is_none() && !case.sent().is_empty() {
            started = Some((start.elapsed(), steps));
        }
        assert!(start.elapsed() < LIMIT * 5, "removals are not recorded");
    }
    let (started, before) = started.expect("a download");
    println!(
        "{count}: longest answer {longest:?}, other file after {started:?} and {before} steps, total {:?}",
        changed - start
    );
    assert!(
        before < count as u64,
        "the new file waited for every removal"
    );
    case.wait(&case.listed(&[new])?)?;
    assert_eq!(deleted(&daemon)?.len(), count);
    Ok(())
}

#[test]
fn a_deleted_folder_returns_with_the_newest_versions() -> io::Result<()> {
    let (mut show, mut changed) = (0, 0);
    let case = Case::new(2, |library, remote| {
        show = library.folder(remote, "Show");
        library.file(show, "same.mkv", 70_000);
        changed = library.file(show, "changed.mkv", 70_000);
    })?;
    let ids = |case: &Case| {
        case.lab.cloud.library(|library| -> Vec<_> {
            let files = library.items(case.remote).into_iter();
            files
                .filter(|item| !item.folder)
                .map(|item| item.id)
                .collect()
        })
    };
    let daemon = case.start()?;
    daemon.pair("films", &case.local, case.remote)?;
    case.wait(&case.listed(&ids(&case))?)?;
    look_again(&daemon)?;
    fs::remove_dir_all(case.local.join("Show"))?;
    let changed = case.lab.cloud.library(|library| {
        library.file(show, "added.mkv", 70_000);
        library.overwrite(changed, 80_000)
    })?;
    look_again(&daemon)?;
    let plan = daemon.plan("films")?;
    let kept = [Action::DeletedInside, Action::Deleted];
    assert!(
        plan.iter().all(|item| kept.contains(&item.action)),
        "{plan:?}"
    );
    assert_eq!(deleted(&daemon)?.len(), 3);
    assert!(files(&case.local)?.is_empty());
    restore(&daemon, changed)?;
    let newest = case.listed(&[changed])?;
    until("the newest version returns", || {
        let found = files(&case.local)?;
        Ok(newest
            .iter()
            .all(|(path, bytes)| found.get(path) == Some(bytes)))
    })?;
    look_again(&daemon)?;
    fs::remove_dir_all(case.local.join("Show"))?;
    look_again(&daemon)?;
    restore(&daemon, show)?;
    case.wait(&case.listed(&ids(&case))?)?;
    look_again(&daemon)?;
    assert_eq!(daemon.plan("films")?, []);
    Ok(())
}

#[test]
fn a_restored_file_that_put_io_refuses_waits_for_the_user_and_says_why() -> io::Result<()> {
    const REFUSED: &str = "films: Cannot download bad.mkv: put.io no longer has this file.";
    const WAITS: &str = "films: bad.mkv did not arrive after three attempts. put.io no longer has this file. Run \"putio-sync folders retry films\".";
    let mut ids = Vec::new();
    let mut case = Case::new(1, |library, remote| {
        ids.push(library.file(remote, "bad.mkv", 1_000));
        ids.push(library.file(remote, "kept.mkv", 1_000));
    })?;
    case.lab.downloads = Some((1, Duration::from_millis(400)));
    let status = |daemon: &Daemon| -> io::Result<String> {
        Ok(daemon.call(Command::Snapshot)?.warning.unwrap_or_default())
    };
    let shows = |daemon: &Daemon, text: &str| until(text, || Ok(status(daemon)? == text));
    let daemon = case.start()?;
    daemon.pair("films", &case.local, case.remote)?;
    let all = case.listed(&ids)?;
    case.wait(&all)?;
    look_again(&daemon)?;
    fs::remove_file(case.local.join("bad.mkv"))?;
    until("not recorded", || Ok(deleted(&daemon)? == ids[..1]))?;

    case.lab.cloud.refuse_file(ids[0], Some(404));
    restore(&daemon, ids[0])?;
    shows(&daemon, REFUSED)?;
    let asked = || {
        let requests = case.lab.cloud.take_requests();
        let route = format!("GET /v2/files/{}/download", ids[0]);
        requests.iter().any(|line| line.starts_with(&route))
    };
    asked();
    case.lab.pass(Duration::from_secs(90))?;
    until("no second attempt", || Ok(asked()))?;
    until(WAITS, || {
        case.lab.pass(Duration::from_secs(60))?;
        Ok(status(&daemon)? == WAITS)
    })?;
    daemon.kill()?;
    let daemon = case.start()?;
    shows(&daemon, WAITS)?;
    asked();
    thread::sleep(Duration::from_secs(1));
    assert!(!asked());

    restore(&daemon, ids[0])?;
    shows(&daemon, REFUSED)?;
    case.lab.cloud.refuse_file(ids[0], None);
    restore(&daemon, ids[0])?;
    case.wait(&all)?;
    until("still a warning", || Ok(status(&daemon)?.is_empty()))
}
