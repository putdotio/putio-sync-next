#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Hold the worker just before NOREPLACE, after the final cancellation check.
//! This simulates irrevocable submission. The kernel only sees the call after
//! release, and no request survives killing the daemon here.

use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};
use std::{fs, io, thread};
use sync_client::{Command, State};
use sync_lab::{ACCOUNT, Lab, Library};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Stop,
    Sibling,
    StopStart,
    Release,
    Verify,
    LoseReply,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    None,
    Edit,
    Occupy,
}

fn wait(what: &str, mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready()? {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn sync_pairs(
    lab: &Lab,
    films: u64,
    other: u64,
) -> io::Result<(std::path::PathBuf, std::path::PathBuf, String)> {
    let (local, sibling) = (lab.local("films")?, lab.local("other")?);
    let daemon = lab.headless(&lab.cloud.token())?;
    let config = format!(
        "download_limit_kib = 1048576
         [folders.{ACCOUNT}.pairs.films]
         local={local:?}
         remote={films}
         mode='download'
         [folders.{ACCOUNT}.pairs.other]
         local={sibling:?}
         remote={other}
         mode='download'"
    );
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision: daemon.call(Command::Snapshot)?.revision,
        config: config.clone(),
    })?;
    daemon.call(Command::Apply {
        token: preview.folders.unwrap().preview.unwrap().token,
    })?;
    wait("initial download", || {
        let pairs = daemon.call(Command::Snapshot)?.folders.unwrap().pairs;
        Ok(pairs.len() == 2 && pairs.iter().all(|p| p.state == Some(State::UpToDate)))
    })?;
    daemon.kill()?;
    Ok((local, sibling, config))
}

fn run(held: bool, action: Action, change: Change) -> io::Result<()> {
    let mut cloud = Library::new(227);
    let films = cloud.folder(0, "Films");
    let folder = cloud.folder(films, "inside");
    let file = cloud.file(folder, "old", 1024);
    let original = cloud.bytes(file)?;
    let other = cloud.folder(0, "Other");
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), cloud)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let (local, sibling, config) = sync_pairs(&lab, films, other)?;
    let before = local.join("inside/old");
    let after = local.join("inside/new");
    assert_eq!(fs::read(&before)?, original);
    let inode = before.metadata()?.ino();
    let gate = lab.profile().parent().unwrap().join("secrets.move");
    let entries = gate.with_extension("moving");
    let release = gate.with_extension("release");
    fs::write(&gate, inode.to_string())?;
    if action == Action::Release {
        fs::write(gate.with_extension("precheck"), [])?;
    }
    if action == Action::Verify {
        fs::write(gate.with_extension("verify"), [])?;
    }
    if action == Action::LoseReply {
        fs::write(gate.with_extension("hold-reply"), [])?;
    }
    if !held {
        fs::write(&release, [])?;
    }
    lab.cloud.library(|l| l.rename(file, "new"))?;
    // The first scheduled survey on reopen must reach the rename without a manual retry.
    let daemon = lab.signing_in(&lab.cloud.token())?;
    wait("rename entry", || {
        Ok(fs::read(&entries).is_ok_and(|v| !v.is_empty()))
    })?;
    if action == Action::LoseReply {
        wait("native call returned, reply withheld", || {
            Ok(fs::read(&entries)? == b">.")
        })?;
        assert_eq!(after.metadata()?.ino(), inode);
        assert!(!before.try_exists()?);
        daemon.kill()?;
        fs::write(gate.with_extension("deliver"), [])?;
        let expected = lab.cloud.library(|l| {
            l.remove(file)?;
            l.file(folder, "old", 2048);
            l.file(folder, "new", 2048);
            let id = l.file(other, "healthy", 1024);
            l.bytes(id)
        })?;
        let reopened = lab.headless(&lab.cloud.token())?;
        wait("missing reply and sibling progress", || {
            let pairs = reopened.call(Command::Snapshot)?.folders.unwrap().pairs;
            let films = pairs.iter().find(|p| p.name == "films").unwrap();
            assert_ne!(films.state, Some(State::UpToDate));
            Ok(films.state == Some(State::Waiting)
                && films.problems > 0
                && fs::read(sibling.join("healthy")).is_ok_and(|v| v == expected))
        })?;
        reopened.kill()?;
        assert_eq!(fs::read(&entries)?, b">.");
        assert!(!before.try_exists()?);
        assert_eq!(after.metadata()?.ino(), inode);
        assert_eq!(fs::read(after)?, original);
        return Ok(());
    }
    if action == Action::Verify {
        wait("verification entry", || {
            gate.with_extension("verifying").try_exists()
        })?;
        assert_eq!(after.metadata()?.ino(), inode);
    }
    if held {
        assert_eq!(before.metadata()?.ino(), inode);
        assert!(!after.try_exists()?);
    }
    let finish = || -> io::Result<()> {
        if action == Action::Verify {
            assert_eq!(fs::read(&entries)?, b">.");
            fs::write(gate.with_extension("verified"), [])?;
        }
        if held {
            assert_eq!(before.metadata()?.ino(), inode);
            assert!(!after.try_exists()?);
            assert_eq!(fs::read(&entries)?, b">");
            match change {
                Change::None => (),
                Change::Edit => fs::write(&before, b"my edit")?,
                Change::Occupy => fs::write(&after, b"my other file")?,
            }
            fs::write(&release, [])?;
        }
        Ok(())
    };
    let healthy = sibling.join("healthy");
    let start = Instant::now();
    let timely = thread::scope(|scope| -> io::Result<_> {
        if action == Action::Release {
            finish()?;
            return Ok(true);
        }
        let status = scope.spawn(|| daemon.call(Command::Snapshot));
        let commands = scope.spawn(|| -> io::Result<()> {
            if action != Action::Sibling {
                assert!(daemon.call(Command::Stop)?.stopped);
                eprintln!("Stop acknowledged at {:?}", start.elapsed());
                if action == Action::Stop {
                    return Ok(());
                }
                assert!(!daemon.call(Command::Start)?.stopped);
                eprintln!("Start acknowledged at {:?}", start.elapsed());
                if held && change == Change::None {
                    let preview = daemon.call(Command::Preview {
                        account: ACCOUNT,
                        revision: daemon.call(Command::Snapshot)?.revision,
                        config: format!("{config}\ndownload_limit_kib=4096\n"),
                    })?;
                    daemon.call(Command::Apply {
                        token: preview.folders.unwrap().preview.unwrap().token,
                    })?;
                    for paused in [true, false] {
                        daemon.call(Command::Pause {
                            account: ACCOUNT,
                            revision: daemon.call(Command::Snapshot)?.revision,
                            name: "other".into(),
                            paused,
                        })?;
                    }
                }
            }
            let expected = lab.cloud.library(|l| {
                let id = l.file(other, "healthy", 1024);
                l.bytes(id)
            })?;
            daemon.call(Command::Retry {
                account: ACCOUNT,
                name: "other".into(),
            })?;
            wait("healthy sibling bytes", || {
                Ok(fs::read(&healthy).is_ok_and(|v| v == expected))
            })
        });
        let limit = Duration::from_secs(5);
        while start.elapsed() < limit && !(status.is_finished() && commands.is_finished()) {
            thread::sleep(Duration::from_millis(2));
        }
        let timely = start.elapsed() < limit && status.is_finished() && commands.is_finished();
        eprintln!(
            "{action:?} held={held} {:?}: Snapshot={} commands={} sibling={}",
            start.elapsed(),
            status.is_finished(),
            commands.is_finished(),
            healthy.exists()
        );
        finish()?;
        status.join().unwrap()?;
        commands.join().unwrap()?;
        Ok(timely)
    })?;
    // The rename can return while a conflict still needs the user's attention.
    wait("checked rename returned", || {
        Ok(fs::read(&entries)?.contains(&b'.'))
    })?;
    assert_eq!(
        gate.with_extension("submitted").try_exists()?,
        action != Action::Release
    );
    if action == Action::Stop {
        assert!(daemon.call(Command::Snapshot)?.stopped);
        wait("arrival while stopped", || after.try_exists())?;
    } else if change == Change::None || action == Action::Release {
        wait("survey after release", || {
            let pairs = daemon.call(Command::Snapshot)?.folders.unwrap().pairs;
            Ok(pairs.iter().any(|p| {
                p.name == "films"
                    && matches!(p.state, Some(State::UpToDate | State::UpToDateWithProblems))
            }))
        })?;
    }
    daemon.kill()?;
    if action == Action::Stop {
        let reopened = lab.headless(&lab.cloud.token())?;
        assert!(reopened.call(Command::Snapshot)?.stopped);
        reopened.kill()?;
    }
    if action == Action::StopStart && change != Change::None {
        let reopened = lab.headless(&lab.cloud.token())?;
        wait("unresolved move on reopen", || {
            let pairs = reopened.call(Command::Snapshot)?.folders.unwrap().pairs;
            Ok(pairs
                .iter()
                .any(|p| p.name == "films" && p.state == Some(State::Waiting) && p.problems > 0))
        })?;
        reopened.kill()?;
    }
    match change {
        Change::None => {
            assert!(!before.try_exists()?);
            assert_eq!(after.metadata()?.ino(), inode);
            assert_eq!(fs::read(&after)?, original);
        }
        Change::Edit if action == Action::Release => {
            assert_eq!(before.metadata()?.ino(), inode);
            assert_eq!(fs::read(&before)?, b"my edit");
        }
        Change::Edit => {
            let old = before.try_exists()?;
            assert_ne!(old, after.try_exists()?, "expected exactly one edited copy");
            assert!(!old, "the submitted rename must reach the kernel");
            let edited = if old { &before } else { &after };
            assert_eq!(edited.metadata()?.ino(), inode);
            assert_eq!(fs::read(edited)?, b"my edit");
        }
        Change::Occupy => {
            assert_eq!(before.metadata()?.ino(), inode);
            assert_eq!(fs::read(&before)?, original);
            assert_eq!(fs::read(&after)?, b"my other file");
        }
    }
    let trace = fs::read_to_string(entries)?;
    eprintln!("rename trace: {trace} (> forward, < reverse, . returned)");
    assert_eq!(trace.matches('>').count(), 1, "duplicate forward move");
    assert!(
        timely,
        "Snapshot and {action:?} must finish within 5s before release ({change:?})"
    );
    if action == Action::Release && change == Change::Edit {
        assert!(matches!(trace.as_str(), ">." | "><."));
    } else {
        assert_eq!(trace, ">.", "unexpected second move");
    }
    Ok(())
}

#[test]
fn kill_after_native_success_before_the_worker_replies_keeps_both_names() -> io::Result<()> {
    run(false, Action::LoseReply, Change::None)
}

#[test]
fn verification_allows_stop_start_and_sibling_downloads() -> io::Result<()> {
    run(false, Action::Verify, Change::None)
}

/// The command line ends the service. The next one has to know how the move went.
#[test]
fn ending_the_service_during_a_move_leaves_nothing_unresolved() -> io::Result<()> {
    end_during_move(true)
}

#[test]
fn ending_with_a_missing_reply_stays_stopped_and_warns() -> io::Result<()> {
    end_during_move(false)
}

fn end_during_move(deliver: bool) -> io::Result<()> {
    const PREFIX: u64 = 16 * 1024;
    let mut cloud = Library::new(418);
    let films = cloud.folder(0, "Films");
    let file = cloud.file(films, "old", 1024);
    let expected = cloud.bytes(file)?;
    let other = cloud.folder(0, "Other");
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), cloud)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let (local, sibling, _) = sync_pairs(&lab, films, other)?;
    let gate = lab.profile().with_file_name("secrets.move");
    fs::write(&gate, local.join("old").metadata()?.ino().to_string())?;
    fs::write(gate.with_extension("hold-reply"), [])?;
    fs::write(gate.with_extension("release"), [])?;
    lab.cloud.library(|l| l.rename(file, "new"))?;
    if !deliver {
        lab.cloud.hold();
        lab.cloud.library(|l| l.file(other, "partial", 4 * PREFIX));
    }
    let daemon = lab.headless(&lab.cloud.token())?;
    wait("native rename returned, reply withheld", || {
        Ok(fs::read(gate.with_extension("moving")).is_ok_and(|v| v == b">."))
    })?;
    let prefix = || -> io::Result<bool> {
        for entry in fs::read_dir(lab.profile())? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "stage") {
                return Ok(entry.metadata()?.len() == PREFIX);
            }
        }
        Ok(false)
    };
    if !deliver {
        wait("first block of the sibling download", prefix)?;
    }
    let started = Instant::now();
    let ended = thread::scope(|scope| -> io::Result<_> {
        let end = scope.spawn(|| sync_client::call(&lab.profile(), Command::End));
        wait("End waiting for the rename reply", || {
            assert!(!end.is_finished(), "End abandoned a completed rename");
            gate.with_extension("draining").try_exists()
        })?;
        let db = rusqlite::Connection::open(lab.profile().join("runtime.sqlite"))
            .map_err(io::Error::other)?;
        let stopped: bool = db
            .query_row("SELECT stopped FROM runtime", [], |row| row.get(0))
            .map_err(io::Error::other)?;
        assert!(stopped, "waiting before saving Stop");
        if deliver {
            fs::write(gate.with_extension("deliver"), [])?;
        } else {
            // The remaining blocks are available throughout the wait.
            lab.cloud.release();
        }
        end.join().unwrap()
    })?;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "End took {elapsed:?}");
    assert!(ended.stopped);
    drop(daemon);
    let daemon = lab.headless(&lab.cloud.token())?;
    let reopened = daemon.call(Command::Snapshot)?;
    assert!(reopened.stopped);
    if !deliver {
        assert!(elapsed >= Duration::from_secs(1), "End took {elapsed:?}");
        assert!(prefix()?, "the sibling kept downloading after Stop");
        assert!(!sibling.join("partial").try_exists()?);
        for snapshot in [ended, reopened] {
            let warning = snapshot.warning.unwrap_or_default();
            assert!(warning.contains(sync_client::MOVE_PENDING), "{warning}");
        }
        assert_eq!(fs::read(gate.with_extension("moving"))?, b">.");
        assert_eq!(fs::read(local.join("new"))?, expected);
        return Ok(());
    }
    assert!(!daemon.call(Command::Start)?.stopped);
    wait("the pair goes on after Start", || {
        let pairs = daemon.call(Command::Snapshot)?.folders.unwrap().pairs;
        Ok(pairs.len() == 2 && pairs.iter().all(|p| p.state == Some(State::UpToDate)))
    })?;
    assert_eq!(fs::read(local.join("new"))?, expected);
    assert!(!local.join("old").try_exists()?);
    Ok(())
}

#[test]
fn open_stop() -> io::Result<()> {
    run(false, Action::Stop, Change::None)
}

#[test]
fn open_sibling() -> io::Result<()> {
    run(false, Action::Sibling, Change::None)
}

#[test]
fn open_stop_start() -> io::Result<()> {
    run(false, Action::StopStart, Change::None)
}

#[test]
fn edit_survives_release() -> io::Result<()> {
    run(true, Action::Release, Change::Edit)
}

#[test]
fn occupied_destination_survives_release() -> io::Result<()> {
    run(true, Action::Release, Change::Occupy)
}

#[test]
fn held_stop() -> io::Result<()> {
    run(true, Action::Stop, Change::None)
}

#[test]
fn held_sibling() -> io::Result<()> {
    run(true, Action::Sibling, Change::None)
}

#[test]
fn held_stop_start() -> io::Result<()> {
    run(true, Action::StopStart, Change::None)
}

#[test]
fn held_stop_start_with_edit() -> io::Result<()> {
    run(true, Action::StopStart, Change::Edit)
}

#[test]
fn held_stop_start_with_occupied_destination() -> io::Result<()> {
    run(true, Action::StopStart, Change::Occupy)
}
