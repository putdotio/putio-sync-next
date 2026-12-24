#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::Command;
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
    let [old, new] = ["Old", "New"].map(|name| library.folder(films, name));
    let ids: Vec<_> = (0..COUNT)
        .map(|at| library.file(old, format!("{at:04}.mkv"), 1_000))
        .collect();
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    until(ids.len(), || Ok(files(&local)?.len()))?;
    let before = files(&local)?;
    let edited = local.join(format!("Old/{EDITED:04}.mkv"));
    fs::write(&edited, b"mine")?;
    lab.cloud.library(|library| {
        for (at, id) in ids.iter().enumerate() {
            library.rename(*id, format!("Film {at:04}.mkv"))?;
            library.move_to(*id, new)?;
        }
        io::Result::Ok(())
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
    until(ids.len() / 3, || {
        timed(Command::Snapshot)?;
        arrived()
    })?;
    timed(Command::Stop)?;
    let stopped = arrived()?;
    println!(
        "{stopped} files in {:?}, slowest answer {slowest:?}",
        start.elapsed()
    );
    assert!(stopped < ids.len() - 1, "Stop came too late");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(arrived()?, stopped);

    daemon.call(Command::Start)?;
    until(ids.len() * 2 / 3, &arrived)?;
    daemon.kill()?;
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
    assert_eq!(files(&local)?.len(), ids.len());
    assert_eq!(lab.cloud.take_unexpected(), [""; 0]);
    Ok(())
}

#[test]
fn a_large_folder_moves_with_unknown_files_and_after_a_kill() -> io::Result<()> {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let show = library.folder(films, "Show");
    let seasons = [1, 2].map(|at| library.folder(show, format!("Season {at}")));
    for at in 0..COUNT {
        let season = seasons[usize::from(at % 2 == 0)];
        library.file(season, format!("{at:04}.mkv"), 1_000);
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    let count = usize::try_from(COUNT).map_err(io::Error::other)?;
    until(count, || Ok(files(&local)?.len()))?;
    fs::write(local.join("Show/notes.txt"), b"mine")?;
    let before = files(&local)?;
    lab.cloud
        .library(|library| library.rename(show, "Series"))?;
    lab.cloud.take_requests();
    look_again(&daemon)?;
    let start = Instant::now();
    until(1, || Ok(usize::from(local.join("Series").exists())))?;
    let moved = start.elapsed();
    daemon.kill()?;

    let daemon = lab.headless(&lab.cloud.token())?;
    let (start, mut slowest) = (Instant::now(), Duration::ZERO);
    lab.cloud.library(|library| {
        let id = library.tree(films)[Path::new("Series/Season 1/0001.mkv")];
        library.rewrite(id, 2_000)
    })?;
    look_again(&daemon)?;
    let changed = local.join("Series/Season 1/0001.mkv");
    until(1, || {
        let asked = Instant::now();
        daemon.call(Command::Snapshot)?;
        slowest = slowest.max(asked.elapsed());
        let size = changed.metadata().map_or(0, |meta| meta.len());
        Ok(usize::from(size == 2_000))
    })?;
    println!(
        "folder in {moved:?}, new version in {:?}, slowest {slowest:?}",
        start.elapsed()
    );
    let place = |path: &Path| match path.strip_prefix("Show") {
        Ok(rest) => Path::new("Series").join(rest),
        Err(_) => path.to_owned(),
    };
    let mut expected: BTreeMap<_, _> = before.iter().map(|(at, id)| (place(at), *id)).collect();
    let mut found = files(&local)?;
    let new = Path::new("Series/Season 1/0001.mkv");
    assert_ne!(found.remove(new), expected.remove(new));
    assert_eq!(found, expected);
    assert!(!local.join("Show").exists());
    let bytes = lab.cloud.take_requests();
    let bytes = bytes.iter().filter(|line| line.contains("s1.put.io"));
    assert_eq!(bytes.count(), 1, "only the new version downloads");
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
    let journal = lab.profile().join("runtime.sqlite");
    let journal = rusqlite::Connection::open(journal).map_err(io::Error::other)?;
    until(2, || {
        let saved = "SELECT count(*) FROM operations WHERE data->'$.outcome.Committed' IS NOT NULL";
        let count = journal.query_row(saved, [], |row| row.get(0));
        count.map_err(io::Error::other)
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

/// One survey records about 1,064 files, so this folder needs three. A new file with the name of a
/// deleted one arrives before the last of them.
#[test]
fn a_new_file_takes_the_name_of_a_deleted_one_in_a_large_folder() -> io::Result<()> {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let show = library.folder(films, "Show");
    let seasons: Vec<_> = (0..44)
        .map(|at| library.folder(show, format!("{at:02}")))
        .collect();
    let mut ids = Vec::new();
    for (at, season) in seasons.iter().enumerate() {
        for file in 0..if at == 43 { 51 } else { 50 } {
            ids.push(library.file(*season, format!("{file:02}.mkv"), 10));
        }
    }
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let start = Instant::now();
    daemon.pair("films", &local, films)?;
    until(ids.len(), || Ok(files(&local)?.len()))?;
    println!("{} files in {:?}", ids.len(), start.elapsed());
    daemon.call(Command::Stop)?;

    fs::remove_file(local.join("Show/43/50.mkv"))?;
    let left = files(&local)?;
    lab.cloud.library(|library| {
        library.rename(show, "Series")?;
        library.rename(ids[ids.len() - 1], "other.mkv")?;
        library.file(seasons[43], "50.mkv", 20);
        io::Result::Ok(())
    })?;
    let start = Instant::now();
    let there = |name: &str| {
        let path = local.join("Series/43").join(name);
        until(1, || Ok(usize::from(path.exists())))
    };
    daemon.call(Command::Start)?;
    there("50.mkv")?;
    lab.cloud
        .library(|library| library.file(seasons[43], "later.mkv", 20));
    look_again(&daemon)?;
    there("later.mkv")?;
    daemon.kill()?;

    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud
        .library(|library| library.file(seasons[43], "restarted.mkv", 20));
    look_again(&daemon)?;
    there("restarted.mkv")?;
    println!("moved in {:?}", start.elapsed());
    let now = files(&local)?;
    for (path, inode) in &left {
        let rest = path.strip_prefix("Show").map_err(io::Error::other)?;
        let path = Path::new("Series").join(rest);
        assert_eq!(now.get(&path), Some(inode), "{}", path.display());
    }
    assert_eq!(now.len(), ids.len() + 2);
    Ok(())
}

/// The record of a moved file waits for its download while a new file takes its old name. Then
/// put.io deletes the moved file.
#[test]
fn a_new_file_takes_the_name_of_one_that_still_downloads_elsewhere() -> io::Result<()> {
    let mut library = Library::new(19);
    let films = library.folder(0, "Films");
    let [show, other] = ["Show", "Other"].map(|name| library.folder(films, name));
    let season = library.folder(show, "S1");
    let first = library.file(season, "a.mkv", 1_000);
    library.file(season, "kept.mkv", 1_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((4, HOUR));
    let local = lab.local("films")?;
    let there = |name: &str| {
        let path = local.join(name);
        until(1, || Ok(usize::from(path.exists())))
    };
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    until(2, || Ok(files(&local)?.len()))?;
    daemon.call(Command::Stop)?;

    fs::remove_file(local.join("Show/S1/a.mkv"))?;
    lab.cloud.hold_file("held.mkv");
    lab.cloud.library(|library| {
        library.rename(first, "held.mkv")?;
        library.move_to(first, other)?;
        library.rewrite(first, 3_000_000)
    })?;
    daemon.call(Command::Start)?;
    until(1, || Ok(lab.cloud.open()))?;
    lab.cloud.library(|library| {
        library.rename(show, "Series")?;
        library.file(season, "a.mkv", 3_000);
        io::Result::Ok(())
    })?;
    look_again(&daemon)?;
    there("Series/S1/a.mkv")?;
    lab.cloud.library(|library| library.remove(first))?;
    look_again(&daemon)?;
    lab.cloud
        .library(|library| library.file(season, "after.mkv", 20));
    look_again(&daemon)?;
    there("Series/S1/after.mkv")?;
    daemon.kill()?;

    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud
        .library(|library| library.file(season, "later.mkv", 20));
    look_again(&daemon)?;
    there("Series/S1/later.mkv")?;
    let names: Vec<_> = files(&local)?.into_keys().collect();
    let expected = ["a.mkv", "after.mkv", "kept.mkv", "later.mkv"];
    assert_eq!(
        names,
        expected.map(|name| Path::new("Series/S1").join(name))
    );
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
    until(2, || Ok(files(&local)?.len()))?;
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
        "films: You changed Series/edited.mkv, so Sync leaves it there. On put.io it is now Series/renamed.mkv.",
    )?;
    let now = files(&local)?;
    assert_eq!(now.len(), 3);
    for name in ["edited.mkv", "kept.mkv"] {
        let [old, new] = ["Show", "Series"].map(|folder| Path::new(folder).join(name));
        assert_eq!(now.get(&new), before.get(&old), "{name}");
    }
    assert!(!local.join("Show").exists());
    Ok(())
}
