//! A program can keep writing to either version after Sync moves it out of the folder.

use super::*;
use rusqlite::{Connection, OpenFlags};
use sync_client::{Problem, Reason};
use sync_lab::installed::wait;

const FILM: &str = "Show/film.mkv";
const OLD: &[u8] = b"old handle edit";
const NEW: &[u8] = b"new handle edit";

struct Update {
    case: Case,
    previous: PathBuf,
    old: fs::File,
    new: fs::File,
}

enum Install {
    Interrupted,
    Finished,
}

fn update(install: Install) -> io::Result<Update> {
    let mut film = 0;
    let case = Case::new(1, HOUR, |library, remote| {
        let show = library.folder(remote, "Show");
        film = library.file(show, "film.mkv", 70_000);
    })?;
    let daemon = case.pair()?;
    case.synced()?;
    case.finished(&daemon)?;
    let dir = case.local.join("Show");
    let path = case.local.join(FILM);
    let open = || fs::OpenOptions::new().write(true).open(&path);
    let old = open()?;
    let bytes = fs::read(&path)?;
    let cloud = &case.lab.cloud;
    cloud.hold();
    cloud.library(|library| library.overwrite(film, 80_000))?;
    case.check(&daemon)?;
    stages(&case, 1)?;
    let staged = stage(&case.lab.profile())?.expect("the replacement is downloading");
    let previous = staged.with_extension("previous");
    match install {
        Install::Interrupted => {
            // Stop after the claim, then reproduce the two moves before the journal commit.
            let permissions = dir.metadata()?.permissions();
            fs::set_permissions(&dir, PermissionsExt::from_mode(0o555))?;
            cloud.release();
            wait("the update did not stop", || {
                Ok(daemon.call(Command::Snapshot)?.warning.is_some())
            })?;
            daemon.kill()?;
            fs::set_permissions(&dir, permissions)?;
            let journal = Connection::open_with_flags(
                case.lab.profile().join("runtime.sqlite"),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(io::Error::other)?;
            let claim = journal
                .query_row("SELECT id FROM operations WHERE ambiguous=1", [], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(io::Error::other)?;
            assert_eq!(staged.file_stem().unwrap(), claim.as_str());
            fs::rename(&path, &previous)?;
            fs::rename(staged, &path)?;
        }
        Install::Finished => {
            cloud.release();
            case.synced()?;
            case.finished(&daemon)?;
            daemon.kill()?;
        }
    }
    assert_eq!(old.metadata()?.ino(), previous.metadata()?.ino());
    assert!(fs::read(&previous)? == bytes);
    assert!(files(&case.local)? == case.listed()?);
    let new = open()?;
    Ok(Update {
        case,
        previous,
        old,
        new,
    })
}

fn save(mut handle: fs::File, bytes: &[u8]) -> io::Result<()> {
    handle.set_len(0)?;
    handle.write_all(bytes)?;
    handle.sync_all()
}

fn problems(daemon: &Daemon) -> io::Result<Vec<Problem>> {
    let reply = daemon.call(Command::Problems { account: ACCOUNT })?;
    Ok(reply
        .folders
        .and_then(|folders| folders.problems)
        .expect("problems for the signed-in account")
        .items)
}

fn reported(case: &Case, daemon: &Daemon, copy: &Path) -> io::Result<()> {
    let path = copy.to_str().expect("a lab path");
    wait(&format!("problems did not name {path}"), || {
        Ok(problems(daemon)?
            .iter()
            .any(|item| item.text.contains(path)))
    })?;
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_lab-cli"))
        .env_clear()
        .arg("--profile")
        .arg(case.lab.profile())
        .arg("problems")
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(path), "{text}");
    Ok(())
}

/// A fresh daemon starts a new pass over retained copies even on the same day.
fn after_restart(
    case: &Case,
    daemon: Daemon,
    copy: &Path,
    visible: &[u8],
    private: &[u8],
) -> io::Result<()> {
    let intact = || -> io::Result<()> {
        assert_eq!(fs::read(case.local.join(FILM))?, visible);
        assert_eq!(fs::read(copy)?, private);
        Ok(())
    };
    intact()?;
    let pairs = |daemon: &Daemon| -> io::Result<usize> {
        Ok(daemon.call(Command::Snapshot)?.folders.unwrap().pairs.len())
    };
    let before = pairs(&daemon)?;
    daemon.kill()?;
    let daemon = case.start()?;
    assert_eq!(pairs(&daemon)?, before);
    intact()?;
    reported(case, &daemon, copy)?;
    intact()
}

#[test]
fn removing_the_pair_keeps_the_path_of_the_edited_previous_version() -> io::Result<()> {
    let Update {
        case,
        previous,
        old,
        new,
    } = update(Install::Interrupted)?;
    save(old, OLD)?;
    save(new, NEW)?;
    let daemon = case.start()?;
    let name = previous.file_name().unwrap().to_str().unwrap();
    wait("recovery did not find the edited backup", || {
        Ok(problems(&daemon)?
            .iter()
            .any(|item| item.text.contains(name)))
    })?;
    let current = daemon.call(Command::Snapshot)?;
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision: current.revision,
        config: format!("download_limit_kib = {}\n", current.download_limit_kib),
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    daemon.call(Command::Apply { token })?;
    let folders = daemon.call(Command::Snapshot)?.folders.unwrap();
    assert!(folders.pairs.is_empty());
    assert_eq!(fs::read(case.local.join(FILM))?, NEW);
    assert_eq!(fs::read(&previous)?, OLD);
    reported(&case, &daemon, &previous)?;
    after_restart(&case, daemon, &previous, NEW, OLD)
}

#[test]
fn an_edit_of_the_old_version_after_recovery_has_its_own_path() -> io::Result<()> {
    let Update {
        case,
        previous,
        old,
        new,
    } = update(Install::Interrupted)?;
    save(new, NEW)?;
    let daemon = case.start()?;
    wait("recovery did not find the visible edit", || {
        Ok(problems(&daemon)?.iter().any(|item| {
            item.reason == Reason::Edited && item.path.as_deref() == Some(Path::new(FILM))
        }))
    })?;
    save(old, OLD)?;
    after_restart(&case, daemon, &previous, NEW, OLD)
}

#[test]
fn an_exclusion_returns_the_old_edit_and_a_later_save_names_the_staged_copy() -> io::Result<()> {
    let Update {
        case,
        previous,
        old,
        new,
    } = update(Install::Interrupted)?;
    save(old, OLD)?;
    let config = case.lab.profile().join("config.toml");
    let text = fs::read_to_string(&config)?;
    fs::write(config, format!("{text}\nexclude = ['{FILM}']\n"))?;
    let daemon = case.start()?;
    let staged = previous.with_extension("stage");
    case.wait("the old edit did not return", |files| {
        Ok(files.get(Path::new(FILM)).map(Vec::as_slice) == Some(OLD))
    })?;
    case.finished(&daemon)?;
    assert_eq!(new.metadata()?.ino(), staged.metadata()?.ino());
    save(new, NEW)?;
    after_restart(&case, daemon, &staged, OLD, NEW)
}

#[test]
fn a_finished_update_reports_a_later_edit_of_the_previous_version() -> io::Result<()> {
    let Update {
        case,
        previous,
        old,
        ..
    } = update(Install::Finished)?;
    save(old, OLD)?;
    let daemon = case.start()?;
    reported(&case, &daemon, &previous)?;
    assert_eq!(fs::read(previous)?, OLD);
    assert!(files(&case.local)? == case.listed()?);
    Ok(())
}

#[test]
fn a_same_size_save_through_the_old_handle_is_reported_before_expiry() -> io::Result<()> {
    for install in [Install::Finished, Install::Interrupted] {
        let Update {
            case,
            previous,
            mut old,
            ..
        } = update(install)?;
        let daemon = case.start()?;
        case.finished(&daemon)?;
        let visible = fs::read(case.local.join(FILM))?;
        let mut edit = fs::read(&previous)?;
        edit[0] ^= 1;
        old.write_all(&edit[..1])?;
        old.sync_all()?;
        after_restart(&case, daemon, &previous, &visible, &edit)?;
    }
    Ok(())
}

#[test]
fn stop_interrupts_pause_while_recovery_reads_the_old_copy() -> io::Result<()> {
    check_stop(true)
}

#[test]
fn stop_interrupts_apply_while_recovery_reads_the_old_copy() -> io::Result<()> {
    check_stop(false)
}

fn hold_read(case: &Case, file: &Path) -> io::Result<PathBuf> {
    let profile = case.lab.profile();
    let gate = profile.parent().unwrap().join("secrets.read");
    let meta = file.metadata()?;
    fs::write(&gate, format!("{}:{}", meta.dev(), meta.ino()))?;
    Ok(gate)
}

fn resume_after_backup(edit: bool) -> io::Result<()> {
    let Update {
        mut case,
        previous,
        old,
        ..
    } = update(Install::Interrupted)?;
    let visible = case.local.join(FILM);
    fs::rename(&visible, previous.with_extension("stage"))?;
    let before = fs::read(&previous)?;
    case.lab.downloads = None;
    let daemon = case.start()?;
    let pause = |paused| {
        daemon.call(Command::Pause {
            account: ACCOUNT,
            revision: daemon.call(Command::Snapshot)?.revision,
            name: "films".into(),
            paused,
        })
    };
    pause(true)?;
    assert_eq!(visible.metadata()?.ino(), old.metadata()?.ino());
    assert!(fs::read(&visible)? == before);
    pause(false)?;
    daemon.kill()?;

    let shipped = sync_daemon::Network::from(sync_daemon::client())
        .downloads
        .expect("The shipped program downloads.");
    case.lab.downloads = Some((shipped.at_once, shipped.every));
    let gate = hold_read(&case, &visible)?;
    let daemon = case.lab.signing_in(&case.lab.cloud.token())?;
    wait("no comparison after resume", || {
        Ok(gate.with_extension("reading").try_exists()?
            && daemon.call(Command::Snapshot)?.folders.unwrap().pairs[0].state
                == Some(State::Checking))
    })?;
    assert!(fs::read(&visible)? == before);
    if edit {
        save(old, OLD)?;
    }
    fs::remove_file(gate)?;
    if edit {
        wait("the edit was not reported", || {
            Ok(problems(&daemon)?.iter().any(|item| {
                item.reason == Reason::Edited && item.path.as_deref() == Some(Path::new(FILM))
            }))
        })?;
        assert_eq!(fs::read(visible)?, OLD);
    } else {
        case.synced()?;
        case.finished(&daemon)?;
    }
    Ok(())
}

#[test]
fn resume_after_backup_publishes_the_update_after_comparison() -> io::Result<()> {
    resume_after_backup(false)
}

#[test]
fn resume_after_backup_keeps_an_edit_during_comparison() -> io::Result<()> {
    resume_after_backup(true)
}

#[test]
fn apply_waits_for_a_filter_edit_during_review() -> io::Result<()> {
    let Update {
        mut case,
        previous,
        old,
        new,
    } = update(Install::Interrupted)?;
    case.lab.downloads = None;
    save(old, OLD)?;
    let daemon = case.start()?;
    let revision = daemon.call(Command::Snapshot)?.revision;
    let config = case.lab.profile().join("config.toml");
    let text = fs::read_to_string(&config)?;
    fs::write(&config, format!("{text}\nexclude = ['{FILM}']\n"))?;
    let reply = std::process::Command::new(env!("CARGO_BIN_EXE_lab-cli"))
        .env_clear()
        .arg("--profile")
        .arg(case.lab.profile())
        .args(["apply", "--yes"])
        .output()?;
    assert!(reply.status.success(), "{reply:?}");
    assert_eq!(reply.stdout, b"Nothing to apply.\n");
    assert_eq!(fs::read(case.local.join(FILM))?, OLD);
    assert_eq!(
        previous.with_extension("stage").metadata()?.ino(),
        new.metadata()?.ino()
    );
    assert_eq!(daemon.call(Command::Snapshot)?.revision, revision + 1);
    Ok(())
}

#[test]
fn a_filter_edit_takes_effect_after_the_recovery_read_without_another_save() -> io::Result<()> {
    let Update {
        mut case,
        previous,
        old,
        new,
    } = update(Install::Interrupted)?;
    case.lab.downloads = None;
    save(old, OLD)?;
    let gate = hold_read(&case, &previous)?;
    let config = case.lab.profile().join("config.toml");
    let text = fs::read_to_string(&config)?;
    fs::write(&config, format!("{text}\nexclude = ['{FILM}']\n"))?;
    let daemon = case.lab.signing_in(&case.lab.cloud.token())?;
    let reading = gate.with_extension("reading");
    wait("no filter recovery read", || reading.try_exists())?;
    let pending = daemon.call(Command::Snapshot)?;
    assert_eq!(previous.metadata()?.len(), OLD.len() as u64);
    assert_eq!(
        case.local.join(FILM).metadata()?.ino(),
        new.metadata()?.ino()
    );
    fs::remove_file(gate)?;
    let visible = case.local.join(FILM);
    wait("the filter edit stayed pending", || {
        match fs::read(&visible) {
            Ok(bytes) => Ok(bytes == OLD),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })?;
    assert_eq!(
        daemon.call(Command::Snapshot)?.revision,
        pending.revision + 1
    );
    assert_eq!(
        previous.with_extension("stage").metadata()?.ino(),
        new.metadata()?.ino()
    );
    Ok(())
}

fn check_stop(pause: bool) -> io::Result<()> {
    let Update {
        mut case, previous, ..
    } = update(Install::Interrupted)?;
    case.lab.downloads = None;
    let gate = hold_read(&case, &previous)?;
    let before = fs::read(&previous)?;
    let visible = files(&case.local)?;
    let daemon = case.start()?;
    let current = daemon.call(Command::Snapshot)?;
    let revision = current.revision;
    let command = if pause {
        Command::Pause {
            account: ACCOUNT,
            revision,
            name: "films".into(),
            paused: true,
        }
    } else {
        let preview = daemon.call(Command::Preview {
            account: ACCOUNT,
            revision,
            config: format!("download_limit_kib = {}\n", current.download_limit_kib),
        })?;
        let token = preview.folders.unwrap().preview.unwrap().token;
        Command::Apply { token }
    };
    thread::scope(|scope| -> io::Result<()> {
        let change = scope.spawn(|| daemon.call(command));
        let reading = gate.with_extension("reading");
        wait("no recovery read", || reading.try_exists())?;
        let (send, receive) = std::sync::mpsc::channel();
        let daemon = &daemon;
        let control = scope.spawn(move || {
            let status = daemon.call(Command::Snapshot);
            let stop = daemon.call(Command::Stop);
            let _ = send.send((status, stop));
        });
        let replies = receive.recv_timeout(Duration::from_secs(2));
        fs::remove_file(gate)?;
        control.join().unwrap();
        let (status, stop) = replies.expect("status and Stop waited for a file read");
        assert_eq!(status?.revision, revision);
        assert!(stop?.stopped);
        let error = change.join().unwrap().unwrap_err();
        assert_eq!(error.to_string(), "Cancelled by stop.");
        Ok(())
    })?;
    daemon.kill()?;
    let saved = case.lab.daemon()?.call(Command::Snapshot)?;
    assert!(saved.stopped);
    assert_eq!(saved.revision, revision);
    assert!(files(&case.local)? == visible);
    assert!(fs::read(previous)? == before);
    Ok(())
}

#[test]
fn an_abandoned_partial_download_that_never_reached_the_folder_is_cleaned_up() -> io::Result<()> {
    let mut film = 0;
    let case = Case::new(1, HOUR, |library, remote| {
        film = library.file(remote, "film.mkv", 80_000);
    })?;
    case.lab.cloud.hold();
    let daemon = case.pair()?;
    stages(&case, 1)?;
    let partial = stage(&case.lab.profile())?.expect("a partial download");
    daemon.kill()?;
    assert!(partial.metadata()?.len() < 80_000);
    case.lab.cloud.library(|library| library.remove(film))?;
    case.lab.cloud.release();
    let daemon = case.start()?;
    wait("the abandoned download stayed", || {
        Ok(!partial.try_exists()?)
    })?;
    case.finished(&daemon)?;
    assert!(files(&case.local)?.is_empty());
    assert!(problems(&daemon)?.is_empty());
    Ok(())
}
