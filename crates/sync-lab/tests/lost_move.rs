#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Simulated server, real filesystem. The daemon dies *before* its syscall.
//! The test retains the request independently and executes one native rename
//! without reporting the result. No kernel request actually survives the kill.

use rustix::fs::{RenameFlags, renameat_with};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, State};
use sync_lab::{ACCOUNT, Lab, Library};

/// A rename holds parent handles and names, not a handle to the original file.
struct Request {
    from: File,
    to: File,
}

impl Request {
    fn accept(parent: &Path) -> io::Result<Self> {
        Ok(Self {
            from: File::open(parent)?,
            to: File::open(parent)?,
        })
    }

    fn execute(self) -> rustix::io::Result<()> {
        renameat_with(self.from, "old", self.to, "new", RenameFlags::NOREPLACE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Finish {
    Acknowledged,
    BeforeRestart,
    AfterRestart,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Catalog {
    Same,
    ReplaceOld,
    ReplaceNew,
    ReplaceBoth,
}

fn wait(what: &str, mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready()? {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn run(finish: Finish, catalog: Catalog, edit: bool) -> io::Result<()> {
    let mut library = Library::new(414);
    let films = library.folder(0, "Films");
    let inside = library.folder(films, "inside");
    let file = library.file(inside, "old", 1024);
    let original = library.bytes(file)?;
    let other = library.folder(0, "Other");
    let mut lab = Lab::new(env!("CARGO_BIN_EXE_lab-daemon"), library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let local = lab.local("films")?;
    let sibling = lab.local("other")?;
    let parent = local.join("inside");
    let old = parent.join("old");
    let new = parent.join("new");
    let daemon = lab.headless(&lab.cloud.token())?;
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision: daemon.call(Command::Snapshot)?.revision,
        config: format!(
            "download_limit_kib = 1048576
             [folders.{ACCOUNT}.pairs.films]
             local={local:?}
             remote={films}
             mode='download'
             [folders.{ACCOUNT}.pairs.other]
             local={sibling:?}
             remote={other}
             mode='download'"
        ),
    })?;
    daemon.call(Command::Apply {
        token: preview.folders.unwrap().preview.unwrap().token,
    })?;
    wait("original download", || {
        let pairs = daemon.call(Command::Snapshot)?.folders.unwrap().pairs;
        Ok(pairs.len() == 2 && pairs.iter().all(|p| p.state == Some(State::UpToDate)))
    })?;
    daemon.kill()?;
    assert_eq!(fs::read(&old)?, original);
    let inode = old.metadata()?.ino();
    let gate = lab.profile().parent().unwrap().join("secrets.move");
    let entries = gate.with_extension("moving");
    let release = gate.with_extension("release");
    fs::write(&gate, inode.to_string())?;
    lab.cloud.library(|l| l.rename(file, "new"))?;
    let daemon = lab.signing_in(&lab.cloud.token())?;
    wait("scheduled forward rename", || {
        Ok(fs::read(&entries).is_ok_and(|v| v == b">"))
    })?;
    assert_eq!(old.metadata()?.ino(), inode);
    assert!(!new.try_exists()?);
    let mut pending = None;
    if finish == Finish::Acknowledged {
        fs::write(&release, [])?;
        wait("daemon recorded arrival", || {
            let pairs = daemon.call(Command::Snapshot)?.folders.unwrap().pairs;
            Ok(fs::read(&entries)? == b">."
                && pairs.iter().all(|p| p.state == Some(State::UpToDate)))
        })?;
        daemon.kill()?;
        assert_eq!(new.metadata()?.ino(), inode);
    } else {
        let request = Request::accept(&parent)?;
        daemon.kill()?;
        assert_eq!(fs::read(&entries)?, b">");
        // Observe any replay without holding the restarted daemon.
        fs::write(&release, [])?;
        if edit {
            fs::write(&old, b"my edit")?;
        }
        if finish == Finish::BeforeRestart {
            request.execute()?;
            assert_eq!(new.metadata()?.ino(), inode);
            assert!(!old.try_exists()?);
        } else {
            pending = Some(request);
        }
    }
    let (healthy, replacements) = lab.cloud.library(|l| -> io::Result<_> {
        let mut replacements = Vec::new();
        if catalog != Catalog::Same {
            l.remove(file)?;
            if catalog != Catalog::ReplaceNew {
                let id = l.file(inside, "old", 2048);
                replacements.push((id, l.bytes(id)?));
            }
            if catalog != Catalog::ReplaceOld {
                let id = l.file(inside, "new", 3072);
                replacements.push((id, l.bytes(id)?));
            }
        }
        let id = l.file(other, "healthy", 1024);
        Ok((l.bytes(id)?, replacements))
    })?;
    lab.cloud.take_requests();
    let daemon = lab.headless(&lab.cloud.token())?;
    let mut state = None;
    let mut claimed_current = false;
    wait("sibling bytes and outcome of the restarted survey", || {
        let pairs = daemon.call(Command::Snapshot)?.folders.unwrap().pairs;
        let pair = pairs.iter().find(|p| p.name == "films").unwrap();
        state = pair.state;
        claimed_current |= state == Some(State::UpToDate);
        let done = matches!(state, Some(State::UpToDate | State::UpToDateWithProblems))
            || (state == Some(State::Waiting) && pair.problems > 0);
        Ok(done && fs::read(sibling.join("healthy")).is_ok_and(|v| v == healthy))
    })?;
    let describe = |path: &Path| -> io::Result<_> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let bytes = fs::read(path)?;
        let replacement = replacements
            .iter()
            .find(|(_, data)| *data == bytes)
            .map(|(id, _)| *id);
        Ok(Some((path.metadata()?.ino(), bytes.len(), replacement)))
    };
    let layout = (describe(&old)?, describe(&new)?);
    let outcome = pending.map(Request::execute);
    let requests = lab.cloud.take_requests();
    let downloads: Vec<_> = requests
        .iter()
        .filter(|r| {
            replacements
                .iter()
                .map(|(id, _)| *id)
                .chain([file])
                .any(|id| r.starts_with(&format!("GET /v2/files/{id}/download")))
        })
        .collect();
    daemon.kill()?;
    let trace = fs::read_to_string(entries)?;
    let result = (describe(&old)?, describe(&new)?);
    eprintln!(
        "{finish:?} {catalog:?} edit={edit} sibling verified; state={state:?} trace={trace} \
         downloads={downloads:?} (inode, bytes, matching replacement ID) \
         before={layout:?} delayed={outcome:?} after={result:?}"
    );
    let expected = if edit {
        b"my edit".as_slice()
    } else {
        &original
    };
    if edit {
        let mut copies = 0;
        for path in [&old, &new] {
            if path.try_exists()? && fs::read(path)? == expected {
                assert_eq!(path.metadata()?.ino(), inode);
                copies += 1;
            }
        }
        assert_eq!(copies, 1, "lost or duplicated the edit");
        eprintln!("one edited copy with the original inode");
    }
    if finish == Finish::Acknowledged {
        assert_eq!(state, Some(State::UpToDate));
        assert_eq!(trace, ">.");
        if catalog == Catalog::ReplaceBoth {
            assert_eq!(fs::read(old)?, replacements[0].1);
            assert_eq!(fs::read(new)?, replacements[1].1);
            return Ok(());
        }
    } else {
        assert_eq!(trace, ">", "replayed an unacknowledged move");
        assert!(
            downloads.is_empty(),
            "reused a reserved name: {downloads:?}"
        );
        assert!(!claimed_current, "reported completion without a reply");
        if finish == Finish::AfterRestart {
            assert_eq!(layout, (Some((inode, expected.len(), None)), None));
            assert_eq!(outcome, Some(Ok(())));
        }
    }
    assert!(!old.try_exists()?);
    assert_eq!(new.metadata()?.ino(), inode);
    assert_eq!(fs::read(new)?, expected);
    Ok(())
}

#[test]
fn acknowledged_move_is_current_on_reopen() -> io::Result<()> {
    run(Finish::Acknowledged, Catalog::Same, false)
}

#[test]
fn acknowledged_move_frees_both_names() -> io::Result<()> {
    run(Finish::Acknowledged, Catalog::ReplaceBoth, false)
}

#[test]
fn source_only_does_not_authorize_replay() -> io::Result<()> {
    run(Finish::AfterRestart, Catalog::Same, false)
}

#[test]
fn arrival_alone_is_not_acknowledgement() -> io::Result<()> {
    run(Finish::BeforeRestart, Catalog::Same, false)
}

#[test]
fn delayed_request_cannot_move_a_replacement() -> io::Result<()> {
    run(Finish::AfterRestart, Catalog::ReplaceOld, false)
}

#[test]
fn destination_stays_reserved() -> io::Result<()> {
    run(Finish::AfterRestart, Catalog::ReplaceNew, false)
}

#[test]
fn both_names_stay_reserved_after_arrival() -> io::Result<()> {
    run(Finish::BeforeRestart, Catalog::ReplaceBoth, false)
}

#[test]
fn both_names_stay_reserved_before_arrival() -> io::Result<()> {
    run(Finish::AfterRestart, Catalog::ReplaceBoth, false)
}

#[test]
fn edit_survives_late_delivery() -> io::Result<()> {
    run(Finish::AfterRestart, Catalog::ReplaceBoth, true)
}

#[test]
fn edit_survives_early_delivery() -> io::Result<()> {
    run(Finish::BeforeRestart, Catalog::ReplaceBoth, true)
}
