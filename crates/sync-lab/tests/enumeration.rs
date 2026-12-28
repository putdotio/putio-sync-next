#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::Command;
use sync_lab::{ACCOUNT, Daemon, Lab, Library};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");

struct Pairs {
    lab: Lab,
    pairs: Vec<(u64, PathBuf)>,
    gate: PathBuf,
}

fn setup(count: usize) -> io::Result<Pairs> {
    let mut library = Library::new(230);
    let roots: Vec<_> = (0..count)
        .map(|n| library.folder(0, format!("p{n}")))
        .collect();
    let lab = Lab::new(DAEMON, library)?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let mut config = String::from("download_limit_kib = 1048576\n");
    let mut pairs = Vec::new();
    for (n, remote) in roots.into_iter().enumerate() {
        let local = lab.local(&format!("p{n}"))?;
        config.push_str(&format!(
            "[folders.{ACCOUNT}.pairs.p{n}]\nlocal={local:?}\nremote={remote}\nmode='download'\n"
        ));
        pairs.push((remote, local));
    }
    let revision = daemon.call(Command::Snapshot)?.revision;
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision,
        config,
    })?;
    daemon.call(Command::Apply {
        token: preview.folders.unwrap().preview.unwrap().token,
    })?;
    daemon.kill()?;
    let gate = lab.profile().parent().unwrap().join("secrets.read");
    Ok(Pairs { lab, pairs, gate })
}

fn identity(local: &Path) -> io::Result<String> {
    let meta = local.metadata()?;
    Ok(format!("{}:{}", meta.dev(), meta.ino()))
}

fn retry(daemon: &Daemon, name: &str) -> io::Result<()> {
    daemon.call(Command::Retry {
        account: ACCOUNT,
        name: name.into(),
    })?;
    Ok(())
}

#[test]
fn eight_held_walks_leave_the_ninth_pair_a_turn() -> io::Result<()> {
    let Pairs {
        mut lab,
        pairs,
        gate,
    } = setup(9)?;
    let held = pairs[..8]
        .iter()
        .map(|(_, local)| identity(local))
        .collect::<io::Result<Vec<_>>>()?;
    fs::write(&gate, held.join("\n"))?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    wait("not all eight walks started", || {
        held.iter()
            .all(|id| gate.with_extension(format!("reading-{id}")).exists())
    });
    let (remote, free) = &pairs[8];
    let expected = lab.cloud.library(|library| {
        let id = library.file(*remote, "ready", 1024);
        library.bytes(id)
    })?;
    retry(&daemon, "p8")?;
    wait("eight hung directories starved the ninth pair", || {
        free.join("ready").exists()
    });
    assert!(fs::read(free.join("ready"))? == expected);
    fs::remove_file(gate)
}

#[test]
fn other_downloads_during_each_walk_do_not_restart_the_survey() -> io::Result<()> {
    interrupted_walks(false)
}

#[test]
fn periodic_listings_during_each_walk_do_not_restart_the_survey() -> io::Result<()> {
    interrupted_walks(true)
}

#[test]
fn a_failed_periodic_listing_discards_both_walks_even_if_the_retry_matches() -> io::Result<()> {
    let Pairs {
        mut lab,
        pairs,
        gate,
    } = setup(1)?;
    let (remote, local) = &pairs[0];
    fs::write(&gate, format!("walks:{}", identity(local)?))?;
    lab.downloads = Some((2, Duration::from_millis(350)));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    let passes = || {
        gate.with_extension("passes")
            .metadata()
            .map_or(0, |m| m.len())
    };
    wait("missing first walk", || passes() == 1);
    fs::write(gate.with_extension("release-1"), "")?;
    wait("missing verification walk", || passes() == 2);
    lab.cloud
        .refuse_folder(*remote, Some((403, "AccessDenied")));
    wait("no failed periodic listing", || {
        daemon
            .call(Command::Snapshot)
            .unwrap()
            .warning
            .is_some_and(|s| s.contains("HTTP 403"))
    });
    let (listed, release) = lab.cloud.hold_listing(*remote);
    lab.cloud.refuse_folder(*remote, None);
    fs::write(gate.with_extension("release-2"), "")?;
    listed
        .recv_timeout(Duration::from_secs(5))
        .expect("no automatic retry");
    assert_eq!(passes(), 2);
    drop(release);
    wait("failed listing reused the suspended comparison", || {
        let snapshot = daemon.call(Command::Snapshot).unwrap();
        assert_ne!(
            snapshot.folders.unwrap().pairs[0].state,
            Some(sync_client::State::UpToDate)
        );
        passes() == 3
    });
    fs::remove_file(gate)?;
    wait("retry did not complete", || {
        daemon
            .call(Command::Snapshot)
            .unwrap()
            .folders
            .unwrap()
            .pairs[0]
            .state
            == Some(sync_client::State::UpToDate)
    });
    Ok(())
}

#[test]
fn a_changed_periodic_listing_discards_the_checked_plan() -> io::Result<()> {
    let Pairs {
        mut lab,
        pairs,
        gate,
    } = setup(1)?;
    let (remote, local) = &pairs[0];
    fs::write(&gate, format!("walks:{}", identity(local)?))?;
    lab.downloads = Some((2, Duration::from_millis(350)));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    let passes = || {
        gate.with_extension("passes")
            .metadata()
            .map_or(0, |m| m.len())
    };
    wait("missing first walk", || passes() == 1);
    fs::write(gate.with_extension("release-1"), "")?;
    wait("missing verification walk", || passes() == 2);
    let id = lab
        .cloud
        .library(|library| library.file(*remote, "new", 1024));
    for _ in 0..2 {
        let (listed, release) = lab.cloud.hold_listing(*remote);
        listed
            .recv_timeout(Duration::from_secs(5))
            .expect("no periodic listing");
        drop(release);
    }
    // A later listing would hide acceptance of the stale empty plan.
    let (listed, release) = lab.cloud.hold_listing(*remote);
    fs::write(gate.with_extension("release-2"), "")?;
    wait("no replacement survey", || {
        assert!(
            listed.try_recv().is_err(),
            "accepted the stale empty plan until the next listing"
        );
        passes() == 3
    });
    assert!(!local.join("new").exists());
    fs::remove_file(gate)?;
    drop(release);
    wait("new listing did not progress", || {
        local.join("new").exists()
    });
    assert!(fs::read(local.join("new"))? == lab.cloud.library(|library| library.bytes(id))?);
    daemon.kill()
}

fn interrupted_walks(periodic: bool) -> io::Result<()> {
    let Pairs {
        mut lab,
        pairs,
        gate,
    } = setup(2)?;
    fs::write(&gate, format!("walks:{}", identity(&pairs[0].1)?))?;
    let interval = if periodic {
        Duration::from_millis(350)
    } else {
        Duration::from_secs(3600)
    };
    lab.downloads = Some((2, interval));
    let daemon = lab.signing_in(&lab.cloud.token())?;
    let passes = || {
        gate.with_extension("passes")
            .metadata()
            .map_or(0, |m| m.len())
    };
    for pass in 1..=2 {
        wait("missing directory walk", || passes() == pass);
        if periodic {
            for _ in 0..2 {
                let (listed, release) = lab.cloud.hold_listing(pairs[0].0);
                listed
                    .recv_timeout(Duration::from_secs(5))
                    .expect("no periodic listing");
                drop(release);
            }
        } else {
            for n in 0..3 {
                let before = daemon.call(Command::Snapshot)?.cursor;
                let name = format!("healthy-{pass}-{n}");
                let expected = lab.cloud.library(|library| {
                    let id = library.file(pairs[1].0, &name, 1024);
                    library.bytes(id)
                })?;
                retry(&daemon, "p1")?;
                let path = pairs[1].1.join(name);
                wait("healthy download blocked", || path.exists());
                assert!(fs::read(path)? == expected);
                assert!(daemon.call(Command::Snapshot)?.cursor > before);
            }
        }
        fs::write(gate.with_extension(format!("release-{pass}")), "")?;
    }
    wait("slow pair never completed", || {
        let snapshot = daemon.call(Command::Snapshot).unwrap();
        assert!(passes() <= 2, "the daemon restarted the survey");
        snapshot
            .folders
            .unwrap()
            .pairs
            .iter()
            .any(|p| p.name == "p0" && p.state == Some(sync_client::State::UpToDate))
    });
    fs::remove_file(gate)
}

fn wait(reason: &str, ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < until, "{reason}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn removed(lab: &Lab, id: u64) -> io::Result<u64> {
    let db = rusqlite::Connection::open_with_flags(
        lab.profile().join("runtime.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(io::Error::other)?;
    db.query_row(
        "SELECT count(*) FROM operations
         WHERE json_extract(CAST(data AS TEXT), '$.mapping.id') = ?1
         AND json_type(CAST(data AS TEXT), '$.outcome.Removed') IS NOT NULL",
        [id],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

#[derive(Clone, Copy, PartialEq)]
enum Return {
    Deleted,
    Original,
    Copy,
    DuringWalk,
}

fn during_confirmation(pass: u64, outcome: Return) -> io::Result<()> {
    let Pairs {
        mut lab,
        pairs,
        gate,
    } = setup(2)?;
    let (remote, local) = &pairs[0];
    let file = local.join("tracked");
    let id = lab
        .cloud
        .library(|library| library.file(*remote, "tracked", 1024));
    let moving = lab
        .cloud
        .library(|library| library.file(*remote, "old", 2048));
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let daemon = lab.headless(&lab.cloud.token())?;
    wait("no tracked files", || {
        file.exists() && local.join("old").exists()
    });
    let inode = identity(&local.join("old"))?;
    let original = fs::read(&file)?;
    let settled = |daemon: &Daemon, state| {
        daemon
            .call(Command::Snapshot)
            .unwrap()
            .folders
            .unwrap()
            .pairs
            .iter()
            .any(|p| p.name == "p0" && p.state == Some(state))
    };
    wait("download was not recorded", || {
        settled(&daemon, sync_client::State::UpToDate)
    });
    daemon.kill()?;
    lab.cloud.library(|library| library.rename(moving, "new"))?;
    let away = gate.with_extension("away");
    if outcome != Return::Deleted {
        fs::rename(&file, &away)?;
    } else {
        fs::remove_file(&file)?;
    }
    fs::write(&gate, format!("walks:{}", identity(local)?))?;
    for n in 1..pass {
        fs::write(gate.with_extension(format!("release-{n}")), "")?;
    }
    let daemon = lab.signing_in(&lab.cloud.token())?;
    let passes = || {
        gate.with_extension("passes")
            .metadata()
            .map_or(0, |m| m.len())
    };
    wait("no deletion confirmation", || passes() == pass);
    let call = |command| {
        thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let daemon = &daemon;
            scope.spawn(move || {
                let _ = send.send(daemon.call(command));
            });
            let answer = receive.recv_timeout(Duration::from_secs(1));
            if answer.is_err() {
                fs::remove_file(&gate)?;
            }
            answer.expect("command waited for deletion confirmation")
        })
    };
    assert!(!call(Command::Snapshot)?.stopped);
    let expected = lab.cloud.library(|library| {
        let id = library.file(pairs[1].0, "healthy", 1024);
        library.bytes(id)
    })?;
    call(Command::Retry {
        account: ACCOUNT,
        name: "p1".into(),
    })?;
    let healthy = pairs[1].1.join("healthy");
    wait("healthy pair waited for deletion confirmation", || {
        healthy.exists()
    });
    assert!(fs::read(healthy)? == expected);
    assert_eq!(identity(&local.join("old"))?, inode);
    assert!(!local.join("new").exists());
    if matches!(outcome, Return::Original | Return::Copy) {
        assert!(call(Command::Stop)?.stopped);
        assert_eq!(removed(&lab, id)?, 0);
        assert!(!call(Command::Start)?.stopped);
        // Let the cancelled walk observe the deletion. Only the next walk
        // should see the file return, so reusing that result would be visible.
        fs::write(gate.with_extension(format!("release-{pass}")), "")?;
        wait("no fresh walk after Start", || passes() == pass + 1);
        if outcome == Return::Copy {
            fs::write(&file, &original)?;
        } else {
            fs::rename(&away, &file)?;
        }
    } else if outcome == Return::DuringWalk {
        fs::rename(&away, &file)?;
    }
    fs::remove_file(&gate)?;
    let state = if outcome == Return::Copy {
        // The new inode conflicts with the saved local file.
        sync_client::State::UpToDateWithProblems
    } else {
        sync_client::State::UpToDate
    };
    wait("survey did not finish", || {
        local.join("new").exists() && settled(&daemon, state)
    });
    assert!(call(Command::Stop)?.stopped);
    assert_eq!(identity(&local.join("new"))?, inode);
    assert_eq!(removed(&lab, id)?, u64::from(outcome == Return::Deleted));
    if outcome != Return::Deleted {
        assert!(fs::read(file)? == original);
    } else {
        assert!(!file.exists());
    }
    Ok(())
}

#[test]
fn third_walk_allows_stop_and_start_before_it_returns() -> io::Result<()> {
    during_confirmation(3, Return::Original)?;
    during_confirmation(3, Return::Copy)
}

#[test]
fn fourth_walk_allows_stop_and_start_before_it_returns() -> io::Result<()> {
    during_confirmation(4, Return::Original)?;
    during_confirmation(4, Return::Copy)
}

#[test]
fn resumed_confirmation_records_a_deletion_once() -> io::Result<()> {
    during_confirmation(3, Return::Deleted)?;
    during_confirmation(4, Return::Deleted)
}

#[test]
fn a_file_returning_during_confirmation_is_not_deleted() -> io::Result<()> {
    during_confirmation(3, Return::DuringWalk)?;
    during_confirmation(4, Return::DuringWalk)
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
