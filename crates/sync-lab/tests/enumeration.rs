#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::MetadataExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::Command;
use sync_lab::{ACCOUNT, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");

fn wait(reason: &str, ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < until, "{reason}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_walk_after_open_leaves_commands_and_the_other_pair_free() -> io::Result<()> {
    let mut cloud = Library::new(227);
    let films = cloud.folder(0, "Films");
    let other = cloud.folder(0, "Other");
    let mut lab = Lab::new(DAEMON, cloud)?;
    let slow = lab.local("films")?;
    let free = lab.local("other")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let config = format!(
        "download_limit_kib = 1048576\n\
        [folders.{ACCOUNT}.pairs.films]\nlocal={slow:?}\nremote={films}\nmode='download'\n\
        [folders.{ACCOUNT}.pairs.other]\nlocal={free:?}\nremote={other}\nmode='download'\n"
    );
    let revision = daemon.call(Command::Snapshot)?.revision;
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision,
        config,
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    daemon.call(Command::Apply { token })?;
    daemon.kill()?;

    let inside = slow.join("inside");
    fs::create_dir(&inside)?;
    let meta = inside.metadata()?;
    let gate = lab.profile().parent().unwrap().join("secrets.read");
    fs::write(&gate, format!("{}:{}", meta.dev(), meta.ino()))?;
    let expected = lab.cloud.library(|library| {
        library.file(films, "waiting", 1024);
        let id = library.file(other, "ready", 1024);
        library.bytes(id)
    })?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    wait("no directory walk", || {
        gate.with_extension("reading").exists()
    });
    thread::scope(|scope| -> io::Result<()> {
        let (send, receive) = mpsc::channel();
        let daemon = &daemon;
        scope.spawn(move || {
            let _ = send.send(daemon.call(Command::Snapshot));
        });
        let status = receive.recv_timeout(Duration::from_secs(1));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !free.join("ready").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let arrived = fs::read(free.join("ready"));
        let (send, receive) = mpsc::channel();
        scope.spawn(move || {
            let _ = send.send(daemon.call(Command::Stop));
        });
        let stopped = receive.recv_timeout(Duration::from_secs(1));
        fs::remove_file(gate)?;
        assert!(
            !status
                .expect("status waited for directory enumeration")?
                .stopped
        );
        assert!(
            stopped
                .expect("Stop waited for directory enumeration")?
                .stopped
        );
        assert!(arrived.expect("the healthy pair waited") == expected);
        Ok(())
    })?;
    daemon.kill()?;
    let daemon = lab.headless(&lab.cloud.token())?;
    assert!(daemon.call(Command::Snapshot)?.stopped);
    assert!(!slow.join("waiting").exists());
    daemon.call(Command::Start)?;
    wait("the released pair stayed blocked", || {
        slow.join("waiting").exists()
    });
    Ok(())
}

#[test]
fn both_slow_walks_finish_once_in_the_same_survey() -> io::Result<()> {
    let mut cloud = Library::new(229);
    let films = cloud.folder(0, "Films");
    let mut lab = Lab::new(DAEMON, cloud)?;
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    daemon.kill()?;
    let meta = local.metadata()?;
    let gate = lab.profile().parent().unwrap().join("secrets.read");
    fs::write(&gate, format!("walks:{}:{}", meta.dev(), meta.ino()))?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    for pass in 1..=2 {
        wait("missing walk", || {
            gate.with_extension("passes")
                .metadata()
                .is_ok_and(|m| m.len() == pass)
        });
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| -> io::Result<()> {
            let daemon = &daemon;
            scope.spawn(move || {
                let _ = send.send(daemon.call(Command::Snapshot));
            });
            let status = receive.recv_timeout(Duration::from_secs(1));
            fs::write(gate.with_extension(format!("release-{pass}")), "")?;
            assert!(!status.expect("a directory walk blocked status")?.stopped);
            Ok(())
        })?;
    }
    wait("the checked plan never arrived", || {
        let snapshot = daemon.call(Command::Snapshot).unwrap();
        snapshot.folders.unwrap().pairs[0].state == Some(sync_client::State::UpToDate)
    });
    assert_eq!(fs::read(gate.with_extension("passes"))?, b"xx");
    Ok(())
}

#[test]
fn a_listing_replaced_during_a_walk_cannot_start_its_old_download() -> io::Result<()> {
    let mut cloud = Library::new(228);
    let films = cloud.folder(0, "Films");
    let mut lab = Lab::new(DAEMON, cloud)?;
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, films)?;
    daemon.kill()?;
    let meta = local.metadata()?;
    let gate = lab.profile().parent().unwrap().join("secrets.read");
    fs::write(&gate, format!("{}:{}", meta.dev(), meta.ino()))?;
    let id = lab
        .cloud
        .library(|library| library.file(films, "old", 1024));
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    wait("no directory walk", || {
        gate.with_extension("reading").exists()
    });
    lab.cloud.library(|library| library.rename(id, "new"))?;
    let retry = || {
        daemon.call(Command::Retry {
            account: ACCOUNT,
            name: "films".into(),
        })
    };
    lab.cloud.refuse_folder(films, Some((403, "AccessDenied")));
    retry()?;
    wait("listing failure was not reported", || {
        daemon
            .call(Command::Snapshot)
            .unwrap()
            .warning
            .is_some_and(|s| s.contains("HTTP 403"))
    });
    fs::remove_file(gate)?;
    lab.cloud.refuse_folder(films, None);
    let (reached, release) = lab.cloud.hold_listing(films);
    retry()?;
    reached
        .recv_timeout(Duration::from_secs(5))
        .expect("no replacement listing");
    assert!(!local.join("old").exists());
    assert!(!local.join("new").exists());
    drop(release);
    wait("no download from the new listing", || {
        local.join("new").exists()
    });
    assert!(!local.join("old").exists());
    assert!(fs::read(local.join("new"))? == lab.cloud.library(|library| library.bytes(id))?);
    Ok(())
}
