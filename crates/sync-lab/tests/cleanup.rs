#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::Command;
use sync_lab::{Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const SIZE: u64 = 6_000_000;

fn staged(profile: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(profile)? {
        let path = entry?.path();
        if path.extension().is_some_and(|kind| kind == "stage") {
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
