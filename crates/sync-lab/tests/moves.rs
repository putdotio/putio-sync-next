#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, State};
use sync_lab::{ACCOUNT, Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);
const LIMIT: Duration = Duration::from_secs(60);
const COUNT: u64 = 200;
const EDITED: usize = 7;

/// The inode of each file, by its path.
fn files(root: &Path) -> io::Result<BTreeMap<PathBuf, u64>> {
    let (mut found, mut pending) = (BTreeMap::new(), vec![root.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let (path, meta) = {
                let entry = entry?;
                (entry.path(), entry.metadata()?)
            };
            let name = path.strip_prefix(root).map_err(io::Error::other)?;
            if name.to_string_lossy().contains(".putio-sync") {
                continue;
            }
            if meta.is_dir() {
                pending.push(path);
            } else {
                found.insert(name.to_owned(), meta.ino());
            }
        }
    }
    Ok(found)
}

/// Wait as long as `count` changes.
fn until(goal: usize, mut count: impl FnMut() -> io::Result<usize>) -> io::Result<()> {
    let (mut last, mut deadline) = (0, Instant::now() + LIMIT);
    loop {
        let now = count()?;
        if now >= goal {
            return Ok(());
        }
        if now != last {
            (last, deadline) = (now, Instant::now() + LIMIT);
        }
        assert!(Instant::now() < deadline, "{last} of {goal}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Whether Sync has recorded every file. A file is here a moment before that.
fn recorded(daemon: &Daemon) -> io::Result<bool> {
    let folders = daemon.call(Command::Snapshot)?.folders;
    let mut pairs = folders.into_iter().flat_map(|folders| folders.pairs);
    Ok(pairs.any(|pair| pair.state == Some(State::UpToDate)))
}

fn look_again(daemon: &Daemon) -> io::Result<()> {
    let name = "films".into();
    let account = ACCOUNT;
    daemon.call(Command::Retry { account, name })?;
    Ok(())
}

#[test]
fn many_files_follow_putio_while_commands_answer_and_after_a_kill() -> io::Result<()> {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let old = library.folder(films, "Old");
    let ids: Vec<_> = (0..COUNT)
        .map(|at| library.file(old, format!("{at:04}.mkv"), 1_000))
        .collect();
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    // Kill during verification, after the reply is durable. The lost-reply case in
    // move_wait exercises the opposite order, which cannot guarantee completion.
    let gate = lab.profile().with_file_name("secrets.move");
    let stop_at = ids.len() / 3;
    let kill_at = ids.len() * 2 / 3;
    fs::write(&gate, format!("batch {stop_at}"))?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    until(ids.len(), || Ok(files(&local)?.len()))?;
    let before = files(&local)?;
    let edited = local.join(format!("Old/{EDITED:04}.mkv"));
    fs::write(&edited, b"mine")?;
    lab.cloud.library(|library| {
        for (at, id) in ids.iter().enumerate() {
            library.rename(*id, format!("Film {at:04}.mkv"))?;
        }
        library.rename(old, "New")
    })?;
    lab.cloud.take_requests();

    let arrived = || -> io::Result<usize> {
        match fs::read_dir(local.join("New")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            entries => Ok(entries?.count()),
        }
    };
    let mut slowest = Duration::ZERO;
    let mut timed = |command| {
        let start = Instant::now();
        let answer = daemon.call(command);
        slowest = slowest.max(start.elapsed());
        answer
    };
    look_again(&daemon)?;
    let start = Instant::now();
    until(stop_at, || {
        timed(Command::Snapshot)?;
        arrived()
    })?;
    let checking = |n| gate.with_extension(format!("checking-{n}")).try_exists();
    until(1, || Ok(usize::from(checking(stop_at)?)))?;
    timed(Command::Stop)?;
    let stopped = arrived()?;
    assert_eq!(stopped, stop_at);
    fs::write(&gate, format!("batch {kill_at}"))?;
    fs::write(gate.with_extension(format!("resume-{stop_at}")), [])?;
    println!(
        "{stopped} files in {:?}, slowest answer {slowest:?}",
        start.elapsed()
    );
    assert!(stopped < ids.len() - 1, "Stop came too late");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(arrived()?, stopped);

    daemon.call(Command::Start)?;
    until(kill_at, &arrived)?;
    until(1, || Ok(usize::from(checking(kill_at)?)))?;
    assert_eq!(arrived()?, kill_at);
    daemon.kill()?;
    fs::remove_file(gate)?;
    let db = rusqlite::Connection::open(lab.profile().join("runtime.sqlite"))
        .map_err(io::Error::other)?;
    let replies: (usize, usize) = db
        .query_row(
            "SELECT count(*), sum(returned) FROM scheduled_moves",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(io::Error::other)?;
    assert_eq!(replies, (1, 1), "the killed move must have a saved reply");
    drop(db);
    let start = Instant::now();
    let daemon = lab.headless(&lab.cloud.token())?;
    until(ids.len() - 1, &arrived)?;
    println!("the rest in {:?}", start.elapsed());

    let expected: BTreeMap<_, _> = before
        .iter()
        .enumerate()
        .map(|(at, (path, inode))| match at {
            EDITED => (path.clone(), *inode),
            _ => (format!("New/Film {at:04}.mkv").into(), *inode),
        })
        .collect();
    assert_eq!(files(&local)?, expected);
    assert_eq!(fs::read(&edited)?, b"mine");
    let text = format!(
        "films: You changed Old/{EDITED:04}.mkv, so Sync leaves it there. On put.io it is now New/Film {EDITED:04}.mkv."
    );
    until(1, || {
        let warning = daemon.call(Command::Snapshot)?.warning;
        Ok(usize::from(warning.is_some_and(|found| found == text)))
    })?;
    let bytes = lab.cloud.take_requests();
    let bytes = bytes.iter().filter(|line| line.contains("s1.put.io"));
    assert_eq!(bytes.count(), 0, "nothing downloads again");

    lab.cloud
        .library(|library| library.rewrite(ids[0], 2_000))?;
    look_again(&daemon)?;
    let first = local.join("New/Film 0000.mkv");
    until(1, || {
        let size = first.metadata().map_or(0, |meta| meta.len());
        Ok(usize::from(size == 2_000))
    })?;
    lab.cloud.library(|library| {
        let next = library.folder(films, "Old");
        library.file(next, "next.mkv", 20)
    });
    look_again(&daemon)?;
    let next = local.join("Old/next.mkv");
    until(1, || Ok(usize::from(next.exists())))?;
    assert_eq!(files(&local)?.len(), ids.len() + 1);
    assert_eq!(lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn files_that_traded_names_everywhere_update_without_another_check() -> io::Result<()> {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let ids = ["a", "b"].map(|name| library.file(films, name, 1_000));
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    until(1, || {
        Ok(usize::from(recorded(&daemon)? && files(&local)?.len() == 2))
    })?;
    for (from, to) in [("a", "spare"), ("b", "a"), ("spare", "b")] {
        fs::rename(local.join(from), local.join(to))?;
    }
    lab.cloud.library(|library| {
        for (id, name, size) in [
            (ids[0], "spare", 1_000),
            (ids[1], "a", 3_000),
            (ids[0], "b", 2_000),
        ] {
            library.rename(id, name)?;
            library.rewrite(id, size)?;
        }
        io::Result::Ok(())
    })?;
    look_again(&daemon)?;
    until(2, || {
        let size = |name| local.join(name).metadata().map_or(0, |meta| meta.len());
        Ok(usize::from(size("a") == 3_000) + usize::from(size("b") == 2_000))
    })?;
    assert_eq!(files(&local)?.len(), 2);
    assert_eq!(lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

/// A download ends around the sign-out, and put.io moves its folder before the next sign-in.
#[test]
fn a_folder_that_moved_during_a_sign_out_follows_after_the_next_sign_in() -> io::Result<()> {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let show = library.folder(films, "Show");
    let edited = library.file(show, "edited.mkv", 1_000);
    library.file(show, "kept.mkv", 1_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    let daemon = lab.daemon()?;
    daemon.sign_in(&lab.cloud)?;
    daemon.pair("films", &local, films)?;
    until(1, || {
        Ok(usize::from(recorded(&daemon)? && files(&local)?.len() == 2))
    })?;
    let before = files(&local)?;
    fs::write(local.join("Show/edited.mkv"), b"mine")?;
    lab.cloud
        .library(|library| library.rename(edited, "renamed.mkv"))?;
    look_again(&daemon)?;
    let explains = |text: &str| {
        until(1, || {
            let warning = daemon.call(Command::Snapshot)?.warning;
            Ok(usize::from(warning.is_some_and(|found| found == text)))
        })
    };
    explains(
        "films: You changed Show/edited.mkv, so Sync leaves it there. On put.io it is now Show/renamed.mkv.",
    )?;

    lab.cloud.hold();
    lab.cloud
        .library(|library| library.file(show, "late.mkv", 200_000));
    look_again(&daemon)?;
    until(1, || {
        let folders = daemon.call(Command::Snapshot)?.folders;
        let pairs = folders.into_iter().flat_map(|folders| folders.pairs);
        let running = pairs.filter_map(|pair| pair.downloads);
        Ok(running.map(|downloads| downloads.running as usize).sum())
    })?;
    thread::scope(|scope| {
        let ended = scope.spawn(|| lab.cloud.release());
        let left = daemon.call(Command::Logout);
        ended.join().expect("a release");
        left
    })?;
    let signed_out = daemon.call(Command::Snapshot)?;
    assert_eq!(signed_out.account, None);
    assert!(
        !signed_out
            .warning
            .is_some_and(|text| text.contains("edited.mkv"))
    );
    let then = files(&local)?;
    lab.cloud
        .library(|library| library.rename(show, "Series"))?;
    thread::sleep(Duration::from_secs(1));
    assert_eq!(files(&local)?, then, "nothing changes after a sign-out");

    // The user can start one sign-in every two seconds.
    thread::sleep(Duration::from_secs(2));
    daemon.sign_in(&lab.cloud)?;
    until(1, || {
        Ok(usize::from(local.join("Series/late.mkv").exists()))
    })?;
    explains(
        "films: You changed Show/edited.mkv, so Sync leaves it there. On put.io it is now Series/renamed.mkv.",
    )?;
    let now = files(&local)?;
    assert_eq!(now.len(), 3);
    let place = |path: &str| Path::new(path).to_owned();
    assert_eq!(
        now[&place("Show/edited.mkv")],
        before[&place("Show/edited.mkv")]
    );
    assert_eq!(
        now[&place("Series/kept.mkv")],
        before[&place("Show/kept.mkv")]
    );
    Ok(())
}
