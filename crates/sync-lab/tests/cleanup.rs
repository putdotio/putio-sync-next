#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::Command;
use sync_lab::{ACCOUNT, Daemon, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const SIZE: u64 = 6_000_000;

fn staged(profile: &Path) -> io::Result<Vec<PathBuf>> {
    files(profile, "stage")
}

fn files(profile: &Path, kind: &str) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(profile)? {
        let path = entry?.path();
        if path.extension().is_some_and(|found| found == kind) {
            found.push(path);
        }
    }
    Ok(found)
}

fn wait(what: &str, mut done: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(40);
    while !done()? {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Whether the daemon still has a deleted file open. Only Linux can tell.
fn holds_deleted(daemon: u32) -> io::Result<bool> {
    let open = Path::new("/proc").join(daemon.to_string()).join("fd");
    if !open.try_exists()? {
        return Ok(false);
    }
    let files = fs::read_dir(open)?.filter_map(|file| fs::read_link(file.ok()?.path()).ok());
    let mut names = files.map(|file| file.to_string_lossy().into_owned());
    Ok(names.any(|name| name.ends_with(".stage (deleted)")))
}

#[test]
fn a_dropped_download_frees_its_space() -> io::Result<()> {
    let mut library = Library::new(19);
    let remote = library.folder(0, "Films");
    let film = library.file(remote, "film.mkv", SIZE);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("films")?;
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(5),
    });
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;
    wait("no download started", || {
        let staged = staged(&lab.profile())?;
        let sizes = staged.iter().map(|path| Ok(path.metadata()?.len()));
        Ok(sizes.sum::<io::Result<u64>>()? > 0)
    })?;
    daemon.call(Command::Stop)?;
    wait("still downloading", || Ok(lab.cloud.open() == 0))?;
    let stopped = staged(&lab.profile())?;
    assert_eq!(stopped.len(), 1);
    let old = File::open(&stopped[0])?;
    assert!((1..SIZE).contains(&old.metadata()?.len()));

    lab.cloud
        .library(|library| library.rewrite(film, SIZE + 1))?;
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::ZERO,
    });
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.call(Command::Start)?;
    let target = local.join("film.mkv");
    wait("the new version is missing", || target.try_exists())?;
    let listed = lab.cloud.library(|library| library.bytes(film))?;
    assert!(fs::read(target)? == listed);
    assert!(staged(&lab.profile())?.is_empty());
    assert_eq!(old.metadata()?.nlink(), 0);
    assert!(!holds_deleted(daemon.id())?);
    Ok(())
}

#[test]
fn many_dropped_downloads_start_over_at_once() -> io::Result<()> {
    const COUNT: usize = 6;
    let mut library = Library::new(19);
    let remote = library.folder(0, "Films");
    let names: Vec<_> = (0..COUNT).map(|n| format!("film {n}.mkv")).collect();
    let films: Vec<_> = names
        .iter()
        .map(|name| library.file(remote, name, SIZE))
        .collect();
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((COUNT, Duration::from_secs(3600)));
    let local = lab.local("films")?;
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(20),
    });
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;
    wait("not every download started", || {
        Ok(staged(&lab.profile())?.len() == COUNT)
    })?;
    daemon.call(Command::Stop)?;
    wait("still downloading", || Ok(lab.cloud.open() == 0))?;
    assert_eq!(staged(&lab.profile())?.len(), COUNT);
    for film in &films {
        lab.cloud
            .library(|library| library.rewrite(*film, SIZE + 1))?;
    }
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::ZERO,
    });
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.call(Command::Start)?;
    for (name, film) in names.iter().zip(films) {
        let target = local.join(name);
        wait("a new version is missing", || target.try_exists())?;
        let listed = lab.cloud.library(|library| library.bytes(film))?;
        assert!(fs::read(target)? == listed);
    }
    assert!(staged(&lab.profile())?.is_empty());
    Ok(())
}

#[test]
fn a_download_whose_file_keeps_disappearing_waits_for_retry() -> io::Result<()> {
    let mut library = Library::new(19);
    let remote = library.folder(0, "Films");
    let film = library.file(remote, "film.mkv", SIZE);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, Duration::from_secs(3600)));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    lab.cloud.take_requests();
    lab.cloud.set_link(Link {
        delay: Duration::ZERO,
        pace: Duration::from_millis(5),
    });
    daemon.pair("films", &local, remote)?;
    let held = |daemon: &Daemon| -> io::Result<bool> {
        for stage in staged(&lab.profile())? {
            if stage.metadata().is_ok_and(|file| file.len() > 0) {
                let _ = fs::remove_file(stage);
            }
        }
        let warning = daemon.call(Command::Snapshot)?.warning;
        Ok(warning.is_some_and(|text| {
            text.contains("film.mkv did not arrive after three attempts")
                && text.contains("disappeared")
                && text.contains("folders retry")
        }))
    };
    wait("never held", || held(&daemon))?;
    let downloads = || {
        let requests = lab.cloud.take_requests().into_iter();
        let sent = requests.filter(|line| line.starts_with("GET https://s1.put.io/"));
        sent.count()
    };
    let sent = downloads();
    assert_eq!(sent, 3, "{sent} downloads before Sync waits");
    thread::sleep(Duration::from_secs(3));
    assert!(held(&daemon)?);
    assert_eq!(downloads(), 0);
    daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    let target = local.join("film.mkv");
    wait("the file is missing", || target.try_exists())?;
    let listed = lab.cloud.library(|library| library.bytes(film))?;
    assert!(fs::read(target)? == listed);
    assert_eq!(daemon.call(Command::Snapshot)?.warning, None);
    Ok(())
}

#[test]
fn the_status_names_an_edited_old_version_after_more_urgent_warnings() -> io::Result<()> {
    let mut library = Library::new(19);
    let remote = library.folder(0, "Films");
    let film = library.file(remote, "film.mkv", 1_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((1, Duration::from_millis(200)));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;
    let size = |name: &str| local.join(name).metadata().map_or(0, |file| file.len());
    wait("the film is missing", || Ok(size("film.mkv") == 1_000))?;
    lab.cloud.library(|library| library.rewrite(film, 2_000))?;
    wait("no update", || Ok(size("film.mkv") == 2_000))?;
    daemon.call(Command::Stop)?;
    daemon.kill()?;
    let old = files(&lab.profile(), "previous")?;
    assert_eq!(old.len(), 1);
    fs::write(&old[0], b"my own notes")?;

    lab.cloud.damage_file(Some("bad.mkv"));
    lab.cloud
        .library(|library| library.file(remote, "bad.mkv", 1_000));
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.call(Command::Start)?;
    let warning = || Ok::<_, io::Error>(daemon.call(Command::Snapshot)?.warning);
    let names = |text: &str| Ok(warning()?.is_some_and(|warning| warning.contains(text)));
    wait("never held", || names("bad.mkv did not arrive after three"))?;
    thread::sleep(Duration::from_secs(1));
    assert!(names("bad.mkv did not arrive after three")?);
    lab.cloud.damage_file(None);
    daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })?;
    let place = old[0].display();
    let expected = format!(
        "films: A program edited the old version of film.mkv after an update, so Sync keeps it as {place} until you move or delete it."
    );
    wait("never named", || Ok(warning()? == Some(expected.clone())))?;
    assert_eq!(fs::read(&old[0])?, b"my own notes");
    fs::remove_file(&old[0])?;
    wait("still named", || Ok(warning()?.is_none()))?;
    Ok(())
}
