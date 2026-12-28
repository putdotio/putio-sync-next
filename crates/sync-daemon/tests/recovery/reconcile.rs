use super::*;

fn manual_backup(case: &Case) -> io::Result<Owner> {
    let (owner, _) = interrupted(case, "Backup", Replacement::Manual)?;
    Ok(owner)
}

fn interrupted(case: &Case, phase: &str, mode: Replacement) -> io::Result<(Owner, String)> {
    let owner = case.pair()?;
    let first = first_download(case)?;
    case.files(&[(2, MOVIE, b"new")])?;
    let request = crash_change(case, owner, phase, mode)?;
    assert_ne!(request, first, "{phase}");
    if phase == "Backup" {
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert_eq!(
            fs::read(case.root.join(format!("{request}.previous")))?,
            b"old"
        );
    }
    Ok((case.start()?, request))
}

fn change_command(case: &Case, mode: Replacement) -> io::Result<Command> {
    match mode {
        Replacement::Manual => {
            case.verify(SECOND, 2)?;
            Ok(commit(SECOND))
        }
        Replacement::Automatic => Ok(rescan_films()),
    }
}

fn change_request(case: &Case, mode: Replacement) -> io::Result<String> {
    let operation = case.latest_download()?;
    assert_eq!(operation.mapping.id, 2);
    assert!(matches!(
        operation.outcome,
        sync_core::profile::Outcome::Ambiguous(_)
    ));
    match mode {
        Replacement::Manual => assert_eq!(operation.id, SECOND),
        Replacement::Automatic => {
            assert_eq!(serde_json::to_value(&operation)?["download"], "Rescan");
        }
    }
    Ok(operation.id)
}

fn crash_change(case: &Case, owner: Owner, phase: &str, mode: Replacement) -> io::Result<String> {
    case.crash(owner, phase, change_command(case, mode)?)?;
    change_request(case, mode)
}

pub(super) fn other(case: &Case) -> io::Result<()> {
    case.files(&[(2, MOVIE, b"new"), (3, "other", b"x")])?;
    case.call(Command::PrepareLocal {
        account: 7,
        revision: case.call(Command::Snapshot)?.revision,
        name: "films".into(),
        remote: 3,
        request: THIRD.into(),
    })?;
    case.call(op(THIRD, Step::Stage))?;
    case.call(op(THIRD, Step::Verify))?;
    assert_eq!(case.status(commit(THIRD))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join("other"))?, b"x");
    Ok(())
}

fn change_limit_after_backup(case: &Case, mode: Replacement) -> io::Result<(Owner, String)> {
    let (owner, request) = interrupted(case, "Backup", mode)?;
    let pending = case.latest_download()?;
    let changed = case.call(Command::SetLimit {
        revision: 2,
        kib: 200,
    })?;
    assert_eq!(changed.download_limit_kib, 200);
    if matches!(mode, Replacement::Manual) {
        assert_stale_change(case.call(commit(&request)), mode);
    }
    assert_refusal(
        case.call(op(&request, Step::Cancel)),
        "Inspect the local commit. Retry commit or use operation rollback with the same request ID.",
    );
    let inspected = case.call(op(&request, Step::Inspect))?;
    assert_eq!(inspected.cursor, changed.cursor);
    assert_eq!(inspected.operation.unwrap().outcome, Outcome::Ambiguous);
    assert_eq!(case.latest_download()?, pending);
    assert!(!case.local.join(MOVIE).try_exists()?);
    assert_eq!(
        fs::read(case.root.join(format!("{request}.previous")))?,
        b"old"
    );
    assert_eq!(
        fs::read(case.root.join(format!("{request}.stage")))?,
        b"new"
    );
    Ok((owner, request))
}

#[test]
fn automatic_backup_can_recover_after_limit_change() -> io::Result<()> {
    let case = Case::new()?;
    let (_owner, request) = change_limit_after_backup(&case, Replacement::Automatic)?;
    let resumed = case
        .call(Command::RescanLocal {
            account: 7,
            revision: case.call(Command::Snapshot)?.revision,
            name: "films".into(),
        })?
        .operation
        .unwrap();
    assert_eq!(resumed.request, request);
    assert_eq!(resumed.outcome, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
    assert_eq!(
        fs::read(case.root.join(format!("{request}.previous")))?,
        b"old"
    );
    assert!(!case.root.join(format!("{request}.stage")).try_exists()?);
    case.checkpoint(2, &[(2, MOVIE, MOVIE)])
}

#[test]
fn backup_then_limit_change_needs_explicit_rollback() -> io::Result<()> {
    check_limit_rollback(Replacement::Manual)
}

#[test]
fn automatic_backup_can_roll_back_offline_after_limit_change() -> io::Result<()> {
    check_limit_rollback(Replacement::Automatic)
}

fn check_limit_rollback(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (_owner, request) = change_limit_after_backup(&case, mode)?;
    fs::write(case.root.join("source-timeout"), b"")?;
    assert_eq!(
        case.status(op(&request, Step::Rollback))?,
        Outcome::RolledBack
    );
    assert_eq!(case.latest_download()?.id, request);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
    assert_eq!(
        fs::read(case.root.join(format!("{request}.stage")))?,
        b"new"
    );
    fs::remove_file(case.root.join("source-timeout"))?;
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    other(&case)?;
    assert_eq!(case.settled_plan()?[0].action, Action::Download);
    Ok(())
}

#[test]
fn backup_then_local_sibling() -> io::Result<()> {
    check_local_sibling(Replacement::Manual)?;
    check_local_sibling(Replacement::Automatic)
}

fn check_local_sibling(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (_owner, request) = interrupted(&case, "Backup", mode)?;
    fs::write(case.local.join("notes.txt"), b"user")?;
    assert_eq!(case.status(commit(&request))?, Outcome::Recovered);
    assert_eq!(fs::read(case.local.join("notes.txt"))?, b"user");
    case.files(&[(2, MOVIE, b"new"), (3, "other", b"x")])?;
    rescan_sibling(&case, &request, b"new")?;
    assert_eq!(fs::read(case.local.join("notes.txt"))?, b"user");
    Ok(())
}

#[test]
fn backup_then_remote_sibling() -> io::Result<()> {
    check_remote_sibling(Replacement::Manual)?;
    check_remote_sibling(Replacement::Automatic)
}

fn check_remote_sibling(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (_owner, request) = interrupted(&case, "Backup", mode)?;
    case.files(&[(2, MOVIE, b"new"), (3, "other", b"x")])?;
    assert_eq!(case.status(commit(&request))?, Outcome::Recovered);
    rescan_sibling(&case, &request, b"new")
}

fn rescan_sibling(case: &Case, previous: &str, expected: &[u8]) -> io::Result<()> {
    let movie = case.local.join(MOVIE);
    assert_eq!(fs::read(&movie)?, expected);
    let inode = movie.metadata()?.ino();
    let next = case.call(rescan_films())?.operation.unwrap();
    assert_ne!(next.request, previous);
    assert_eq!(next.remote, 3);
    assert_eq!(next.local, "other");
    assert_eq!(next.outcome, Outcome::Committed);
    let saved = case.latest_download()?;
    assert_eq!(saved.id, next.request);
    assert_eq!(serde_json::to_value(&saved)?["download"], "Rescan");
    assert_eq!(fs::read(case.local.join("other"))?, b"x");
    assert_eq!(movie.metadata()?.ino(), inode);
    assert_eq!(fs::read(movie)?, expected);
    Ok(())
}

fn sibling_after_rollback(case: &Case, request: &str, movie: &[u8]) -> io::Result<()> {
    case.files(&[(2, MOVIE, b"new"), (3, "other", b"x")])?;
    rescan_sibling(case, request, movie)?;
    assert_eq!(
        case.status(op(request, Step::Inspect))?,
        Outcome::RolledBack
    );
    assert_eq!(
        fs::read(case.root.join(format!("{request}.stage")))?,
        b"new"
    );
    assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
    Ok(())
}

#[test]
fn unrelated_commit_while_backup_needs_inspection() -> io::Result<()> {
    let case = Case::new()?;
    let owner = manual_backup(&case)?;
    other(&case)?;
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.status(commit(SECOND))?, Outcome::Recovered);
    drop(owner);
    let _next = case.start()?;
    case.checkpoint(3, &[(2, MOVIE, MOVIE), (3, "other", "other")])?;
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn edit_to_original_while_confirmation_is_pending() -> io::Result<()> {
    check_pending_edit(Replacement::Manual)?;
    check_pending_edit(Replacement::Automatic)
}

fn assert_stale_change(reply: io::Result<Snapshot>, mode: Replacement) {
    let expected = match mode {
        Replacement::Manual => {
            "Operation changed or lacks verified evidence. Keep both copies and rescan. For an interrupted local commit, inspect the request and use operation rollback."
        }
        Replacement::Automatic => {
            "The download no longer matches its file or folder. Sync checks both again."
        }
    };
    assert_refusal(reply, expected);
}

fn check_pending_edit(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    case.files(&[(2, MOVIE, b"new")])?;
    let command = change_command(&case, mode)?;
    case.hold("BeforeBackup")?;
    let request = thread::scope(|scope| -> io::Result<_> {
        let reply = scope.spawn(|| case.call(command));
        case.paused("BeforeBackup")?;
        let request = change_request(&case, mode)?;
        assert_ne!(request, first);
        fs::write(case.local.join(MOVIE), b"user edit")?;
        case.release()?;
        assert_stale_change(reply.join().unwrap(), mode);
        Ok(request)
    })?;
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"user edit");
    assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
    assert_eq!(
        fs::read(case.root.join(format!("{request}.stage")))?,
        b"new"
    );
    drop(owner);
    let _next = case.start()?;
    assert_eq!(
        case.status(op(&request, Step::Rollback))?,
        Outcome::RolledBack
    );
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"user edit");
    sibling_after_rollback(&case, &request, b"user edit")?;
    assert_eq!(case.plan()?[0].action, Action::Conflict);
    Ok(())
}

#[test]
fn pre_move_rollback_preserves_atomic_saves_and_deletions() -> io::Result<()> {
    check_pre_move(Replacement::Manual, &[false, true])?;
    check_pre_move(Replacement::Automatic, &[false])
}

fn check_pre_move(mode: Replacement, changes: &[bool]) -> io::Result<()> {
    for &rename in changes {
        for delete in [false, true] {
            let case = Case::new()?;
            let owner = case.pair()?;
            let first = first_download(&case)?;
            let phase = if rename {
                case.files(&[(2, "renamed.mp4", b"old")])?;
                "Ambiguous"
            } else {
                case.files(&[(2, MOVIE, b"new")])?;
                "BeforeBackup"
            };
            let command = change_command(&case, mode)?;
            let original = case.local.join(MOVIE);
            case.hold(phase)?;
            let request = thread::scope(|scope| -> io::Result<_> {
                let reply = scope.spawn(|| case.call(command));
                case.paused(phase)?;
                let request = change_request(&case, mode)?;
                assert_ne!(request, first);
                if delete {
                    fs::remove_file(&original)?;
                } else {
                    let temp = case.local.join(".tmp-save");
                    fs::write(&temp, b"user edit")?;
                    fs::rename(temp, &original)?;
                }
                case.release()?;
                assert_stale_change(reply.join().unwrap(), mode);
                Ok(request)
            })?;
            drop(owner);
            let next = case.start()?;
            assert_eq!(
                case.status(op(&request, Step::Inspect))?,
                Outcome::Ambiguous
            );
            assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
            assert_eq!(
                case.status(op(&request, Step::Rollback))?,
                Outcome::RolledBack
            );
            drop(next);
            let _again = case.start()?;
            assert_eq!(
                case.status(op(&request, Step::Inspect))?,
                Outcome::RolledBack
            );
            assert!(!case.local.join("renamed.mp4").try_exists()?);
            if delete {
                assert!(!original.try_exists()?);
            } else {
                assert_eq!(fs::read(&original)?, b"user edit");
            }
            if !rename {
                assert_eq!(
                    fs::read(case.root.join(format!("{request}.stage")))?,
                    b"new"
                );
            }
            let db = Connection::open_with_flags(
                case.root.join("runtime.sqlite"),
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let reserved: bool = db
                .query_row(
                    "SELECT ambiguous FROM operations WHERE id=?1",
                    [&request],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!reserved);
            case.plan()?;
        }
    }
    Ok(())
}

#[test]
fn rollback_rechecks_the_source_before_moving_it() -> io::Result<()> {
    check_rollback_source(Replacement::Manual)?;
    check_rollback_source(Replacement::Automatic)
}

fn ownership_refusal(request: &str, name: &str) -> String {
    format!(
        "Cannot prove ownership. Keep {name:?}, {request}.previous and {request}.stage. Restore the original to its vacant name or move a new occupant aside, then repeat operation rollback."
    )
}

fn check_rollback_source(mode: Replacement) -> io::Result<()> {
    for (stop, boundary) in [("Installed", "BeforeRetract"), ("Backup", "BeforeRestore")] {
        let case = Case::new()?;
        let (owner, request) = interrupted(&case, stop, mode)?;
        let target = case.local.join(MOVIE);
        let stage = case.root.join(format!("{request}.stage"));
        let backup = case.root.join(format!("{request}.previous"));
        let saved = case.root.join("saved");
        let source = if stop == "Installed" {
            &target
        } else {
            &backup
        };
        let undo = || op(&request, Step::Rollback);
        case.hold(boundary)?;
        let reply = thread::scope(|scope| -> io::Result<_> {
            let reply = scope.spawn(|| case.call(undo()));
            case.paused(boundary)?;
            fs::rename(source, &saved)?;
            fs::write(source, b"bad")?;
            case.release()?;
            Ok(reply.join().unwrap())
        })?;
        assert!(
            source.try_exists()?,
            "{boundary}: moved the substituted file"
        );
        let refusal = ownership_refusal(&request, MOVIE);
        assert_refusal(reply, &refusal);
        drop(owner);
        let _owner = case.start()?;
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::RollingBack
        );
        assert_refusal(case.call(undo()), &refusal);
        assert_eq!(fs::read(source)?, b"bad");
        if stop == "Installed" {
            assert!(!stage.try_exists()?);
            assert_eq!(fs::read(&backup)?, b"old");
        } else {
            assert!(!target.try_exists()?);
            assert_eq!(fs::read(&stage)?, b"new");
        }
        fs::rename(source, case.root.join("editor"))?;
        fs::rename(saved, source)?;
        assert_eq!(case.status(undo())?, Outcome::RolledBack);
        assert_eq!(fs::read(target)?, b"old");
        assert_eq!(fs::read(stage)?, b"new");
        assert_eq!(fs::read(case.root.join("editor"))?, b"bad");
    }
    Ok(())
}

#[test]
fn rollback_never_reports_success_with_an_editor_save_hidden_in_staging() -> io::Result<()> {
    check_editor_save(Replacement::Manual)?;
    check_editor_save(Replacement::Automatic)
}

fn check_editor_save(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (owner, request) = interrupted(&case, "Installed", mode)?;
    let target = case.local.join(MOVIE);
    let stage = case.root.join(format!("{request}.stage"));
    let undo = || op(&request, Step::Rollback);
    let retract = |action| trace::retract(&case, &request, action);
    case.hold("RollingBack")?;
    let result = thread::scope(|scope| -> io::Result<_> {
        let reply = scope.spawn(|| case.status(undo()));
        case.paused("RollingBack")?;
        retract("")?;
        case.hold("RetractChecked")?;
        case.paused("RetractChecked")?;
        retract("Inspect")?;
        let edited = case.local.join("editor.tmp");
        fs::write(&edited, b"editor save")?;
        fs::rename(edited, &target)?;
        retract("Save")?;
        case.hold("Retracted")?;
        case.paused("Retracted")?;
        retract("Move")?;
        case.release()?;
        Ok(reply.join().unwrap())
    })?;
    retract("Resume")?;
    drop(owner);
    let _next = case.start()?;
    retract("Restart")?;
    let state = case.status(op(&request, Step::Inspect))?;
    let message = result.unwrap_err().to_string();
    assert!(message.contains(&format!("{request}.stage")), "{message}");
    assert_eq!(state, Outcome::RollingBack);
    assert!(!target.try_exists()?);
    assert_eq!(
        fs::read(case.root.join(format!("{request}.previous")))?,
        b"old"
    );
    assert_eq!(fs::read(&stage)?, b"editor save");
    assert!(case.call(undo()).is_err());
    retract("Resume")?;
    fs::rename(&stage, case.local.join("recovered"))?;
    retract("Recover")?;
    assert_eq!(case.status(undo())?, Outcome::RolledBack);
    retract("Resume")?;
    assert_eq!(fs::read(&target)?, b"old");
    assert_eq!(fs::read(case.local.join("recovered"))?, b"editor save");
    Ok(())
}

#[test]
fn rollback_rechecks_retracted_bytes_after_a_crash() -> io::Result<()> {
    check_retracted_bytes(Replacement::Manual)?;
    check_retracted_bytes(Replacement::Automatic)
}

fn check_retracted_bytes(mode: Replacement) -> io::Result<()> {
    use std::os::unix::fs::FileExt;

    for replace in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        if replace {
            first_download(&case)?;
        }
        case.files(&[(2, MOVIE, b"new")])?;
        let request = crash_change(&case, owner, "Installed", mode)?;
        let target = case.local.join(MOVIE);
        let editor = fs::OpenOptions::new().write(true).open(&target)?;
        let undo = || op(&request, Step::Rollback);
        case.crash(case.start()?, "Retracted", undo())?;
        editor.write_all_at(b"usr", 0)?;
        drop(editor);
        let _next = case.start()?;
        let message = case.call(undo()).unwrap_err().to_string();
        assert!(message.contains(&format!("{request}.stage")), "{message}");
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::RollingBack
        );
        assert!(!target.try_exists()?);
        let saved = case.local.join("saved");
        fs::rename(case.root.join(format!("{request}.stage")), &saved)?;
        assert_eq!(case.status(undo())?, Outcome::RolledBack);
        assert_eq!(fs::read(saved)?, b"usr");
        if replace {
            assert_eq!(fs::read(target)?, b"old");
        } else {
            assert!(!target.try_exists()?);
        }
    }
    Ok(())
}

#[test]
fn rollback_is_durable_at_every_reverse_move() -> io::Result<()> {
    check_reverse_moves(Replacement::Manual)?;
    check_reverse_moves(Replacement::Automatic)
}

fn check_reverse_moves(mode: Replacement) -> io::Result<()> {
    for phase in ["RollingBack", "Retracted", "Restored", "RolledBack"] {
        let case = Case::new()?;
        let (owner, request) = interrupted(&case, "Installed", mode)?;
        let undo = || op(&request, Step::Rollback);
        case.crash(owner, phase, undo())?;
        let owner = case.start()?;
        if phase != "RolledBack" {
            assert_eq!(
                case.status(op(&request, Step::Inspect))?,
                Outcome::RollingBack
            );
            assert!(case.call(commit(&request)).is_err());
            assert!(case.call(op(&request, Step::Cancel)).is_err());
        }
        assert_eq!(case.status(undo())?, Outcome::RolledBack);
        let cursor = case.call(Command::Snapshot)?.cursor;
        assert_eq!(case.status(undo())?, Outcome::RolledBack);
        assert_eq!(case.status(commit(&request))?, Outcome::RolledBack);
        assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
        assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
        assert_eq!(
            fs::read(case.root.join(format!("{request}.stage")))?,
            b"new"
        );
        assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
        drop(owner);
        let _next = case.start()?;
        case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
        sibling_after_rollback(&case, &request, b"old")?;
    }
    Ok(())
}

#[test]
fn rollback_refuses_an_arrival_and_preserves_edits_to_the_backup() -> io::Result<()> {
    check_arrival(Replacement::Manual)?;
    check_arrival(Replacement::Automatic)
}

fn check_arrival(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (_owner, request) = interrupted(&case, "Backup", mode)?;
    let target = case.local.join(MOVIE);
    let backup = case.root.join(format!("{request}.previous"));
    let undo = || op(&request, Step::Rollback);
    let refusal = ownership_refusal(&request, MOVIE);
    case.hold("BeforeRestore")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(undo()));
        case.paused("BeforeRestore")?;
        fs::write(&target, b"arrival")?;
        case.release()?;
        assert_refusal(reply.join().unwrap(), &refusal);
        Ok(())
    })?;
    assert_refusal(case.call(undo()), &refusal);
    assert_eq!(fs::read(&target)?, b"arrival");
    assert_eq!(fs::read(&backup)?, b"old");
    match mode {
        Replacement::Manual => other(&case)?,
        Replacement::Automatic => {
            let pending = other(&case).unwrap_err().to_string();
            assert!(pending.contains(&request), "{pending}");
        }
    }
    fs::rename(&target, case.root.join("arrival"))?;
    fs::write(&backup, b"user edit")?;
    let error = case.call(undo()).unwrap_err().to_string();
    assert!(
        error.contains(".previous") && error.contains("rollback"),
        "{error}"
    );
    assert!(!target.try_exists()?);
    assert_eq!(fs::read(&backup)?, b"user edit");
    fs::rename(&backup, &target)?;
    assert_eq!(case.status(undo())?, Outcome::RolledBack);
    assert_eq!(fs::read(target)?, b"user edit");
    assert_eq!(fs::read(case.root.join("arrival"))?, b"arrival");
    if matches!(mode, Replacement::Automatic) {
        other(&case)?;
    }
    assert_eq!(
        fs::read(case.root.join(format!("{request}.stage")))?,
        b"new"
    );
    Ok(())
}

#[test]
fn rollback_rechecks_running_pair_and_original_root() -> io::Result<()> {
    check_rollback_root(Replacement::Manual)?;
    check_rollback_root(Replacement::Automatic)
}

fn check_rollback_root(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (mut owner, request) = interrupted(&case, "Backup", mode)?;
    let undo = || op(&request, Step::Rollback);
    let backup = case.root.join(format!("{request}.previous"));
    let stage = case.root.join(format!("{request}.stage"));
    let check_pending = || -> io::Result<()> {
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Ambiguous
        );
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert_eq!(fs::read(&backup)?, b"old");
        assert_eq!(fs::read(&stage)?, b"new");
        Ok(())
    };
    let pause = |revision, paused| Command::Pause {
        account: 7,
        revision,
        name: "films".into(),
        paused,
    };
    case.call(Command::Stop)?;
    assert_refusal(
        case.call(undo()),
        "Sync stopped. Start explicitly to continue.",
    );
    check_pending()?;
    case.call(Command::Start)?;
    case.call(pause(2, true))?;
    match mode {
        Replacement::Manual => {
            assert_refusal(
                case.call(undo()),
                "Resume the folder pair before continuing.",
            );
            check_pending()?;
        }
        Replacement::Automatic => {
            assert_refusal(
                case.call(undo()),
                "Only interrupted local commits can roll back.",
            );
            assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Verified);
            assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
            assert_eq!(fs::read(&stage)?, b"new");
            assert!(!backup.try_exists()?);
        }
    }
    case.call(pause(3, false))?;
    if matches!(mode, Replacement::Automatic) {
        let inode = stage.metadata()?.ino();
        drop(owner);
        owner = case.start()?;
        let plan = case.settled_plan()?;
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].remote, Some(2));
        assert_eq!(plan[0].action, Action::Download);
        let rescan = Command::RescanLocal {
            account: 7,
            revision: 4,
            name: "films".into(),
        };
        case.crash(owner, "Backup", rescan)?;
        assert_eq!(change_request(&case, mode)?, request);
        assert_eq!(stage.metadata()?.ino(), inode);
        owner = case.start()?;
        check_pending()?;
        case.files(&[(2, MOVIE, b"newer")])?;
    }
    assert_stale_change(case.call(commit(&request)), mode);
    check_pending()?;
    let away = case.root.join("away");
    fs::rename(&case.local, &away)?;
    fs::create_dir(&case.local)?;
    fs::copy(
        away.join(".putio-sync-root"),
        case.local.join(".putio-sync-root"),
    )?;
    assert_refusal(
        case.call(undo()),
        "Restore the original drive, folder and marker. To replace it, confirm removal of the pair first.",
    );
    check_pending()?;
    assert!(!away.join(MOVIE).try_exists()?);
    fs::rename(&case.local, case.root.join("replacement"))?;
    fs::rename(away, &case.local)?;
    drop(owner);
    let _restart = case.start()?;
    check_pending()?;
    assert_eq!(case.status(undo())?, Outcome::RolledBack);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert_eq!(fs::read(&stage)?, b"new");
    assert!(!backup.try_exists()?);
    assert!(!case.root.join("replacement").join(MOVIE).try_exists()?);
    Ok(())
}

#[test]
fn only_an_existing_claim_can_reconcile_unrelated_drift() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.verify(FIRST, 2)?;
    case.verify(SECOND, 2)?;
    fs::write(case.local.join("notes"), b"new")?;
    assert!(case.call(commit(FIRST)).is_err());
    fs::remove_file(case.local.join("notes"))?;
    case.crash(owner, "Ambiguous", commit(FIRST))?;
    let _next = case.start()?;
    let collision = case.call(commit(SECOND)).unwrap_err().to_string();
    assert!(
        collision.contains(FIRST) && collision.contains("Inspect"),
        "{collision}"
    );
    assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::Verified);
    case.files(&[(2, "renamed.mp4", b"old")])?;
    assert!(case.call(commit(FIRST)).is_err());
    case.files(&[(3, "MOVIE.MP4", b"other")])?;
    case.verify(THIRD, 3)?;
    let alias = case.call(commit(THIRD)).unwrap_err().to_string();
    assert!(alias.contains(FIRST), "{alias}");
    assert!(!case.local.join(MOVIE).try_exists()?);
    assert_eq!(case.status(op(FIRST, Step::Rollback))?, Outcome::RolledBack);
    assert_eq!(case.status(commit(THIRD))?, Outcome::Committed);
    Ok(())
}

#[test]
fn reverse_rename_keeps_an_edit_at_the_new_name_until_repaired() -> io::Result<()> {
    check_reverse_rename()?;
    check_rescan_reverse_rename()
}

fn check_reverse_rename() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    let previous = case.local.join(MOVIE);
    let inode = previous.metadata()?.ino();
    case.files(&[(2, "other", b"old")])?;
    let request = crash_change(&case, owner, "Installed", Replacement::Manual)?;
    assert_ne!(request, first);
    let target = case.local.join("other");
    assert_eq!(target.metadata()?.ino(), inode);
    let owner = case.start()?;
    let undo = || op(&request, Step::Rollback);
    case.hold("BeforeRestore")?;
    let result = thread::scope(|scope| -> io::Result<_> {
        let reply = scope.spawn(|| case.call(undo()));
        case.paused("BeforeRestore")?;
        fs::write(&target, b"new")?;
        case.release()?;
        Ok(reply.join().unwrap())
    })?;
    let check_edit = || -> io::Result<()> {
        assert!(!previous.try_exists()?, "moved an edited file back");
        assert_eq!(target.metadata()?.ino(), inode);
        assert_eq!(fs::read(&target)?, b"new");
        Ok(())
    };
    check_edit()?;
    let refusal = ownership_refusal(&request, "other");
    assert_refusal(result, &refusal);
    drop(owner);
    let _owner = case.start()?;
    assert_eq!(
        case.status(op(&request, Step::Inspect))?,
        Outcome::RollingBack
    );
    assert_refusal(case.call(undo()), &refusal);
    check_edit()?;
    let saved = case.root.join("saved-edit");
    fs::copy(&target, &saved)?;
    fs::write(&target, b"old")?;
    assert_eq!(case.status(undo())?, Outcome::RolledBack);
    assert_eq!(previous.metadata()?.ino(), inode);
    assert_eq!(fs::read(previous)?, b"old");
    assert_eq!(fs::read(saved)?, b"new");
    assert!(!target.try_exists()?);
    Ok(())
}

fn check_rescan_reverse_rename() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    let previous = case.local.join(MOVIE);
    let inode = previous.metadata()?.ino();
    let target = case.local.join("other");
    case.files(&[(2, "other", b"old")])?;
    let rescan = || -> io::Result<()> {
        assert!(case.call(rescan_films())?.operation.is_none());
        Ok(())
    };
    wait(|| {
        rescan()?;
        target.try_exists()
    })?;
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(&target)?, b"old");
    assert!(!previous.try_exists()?);
    case.files(&[(2, MOVIE, b"old")])?;
    case.hold("Moving")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| {
            wait(|| {
                rescan()?;
                Ok(!case.root.join("hold").try_exists()?)
            })
        });
        case.paused("Moving")?;
        fs::write(&target, b"user edit")?;
        case.release()?;
        reply.join().unwrap()
    })?;
    let check_edit = || -> io::Result<()> {
        assert!(!previous.try_exists()?);
        assert_eq!(target.metadata()?.ino(), inode);
        assert_eq!(fs::read(&target)?, b"user edit");
        Ok(())
    };
    check_edit()?;
    drop(owner);
    // A rescan records the forward move as recovered. The blocked reverse move
    // must leave that record in place.
    let moved = case.latest_download()?;
    assert_ne!(moved.id, first);
    assert_eq!(moved.mapping.id, 2);
    assert_eq!(moved.mapping.local, "other");
    assert_eq!(serde_json::to_value(&moved)?["download"], "Rescan");
    let _owner = case.start()?;
    assert_eq!(
        case.status(op(&moved.id, Step::Inspect))?,
        Outcome::Recovered
    );
    assert_refusal(
        case.call(op(&moved.id, Step::Rollback)),
        "Only interrupted local commits can roll back.",
    );
    rescan()?;
    case.settled_plan()?;
    rescan()?;
    check_edit()?;
    let saved = case.root.join("saved-edit");
    fs::copy(&target, &saved)?;
    fs::write(&target, b"old")?;
    wait(|| {
        rescan()?;
        previous.try_exists()
    })?;
    assert_eq!(previous.metadata()?.ino(), inode);
    assert_eq!(fs::read(previous)?, b"old");
    assert_eq!(fs::read(saved)?, b"user edit");
    assert!(!target.try_exists()?);
    Ok(())
}

#[test]
fn installed_create_and_rename_can_be_undone_without_removing_edits() -> io::Result<()> {
    check_installed_edits(Replacement::Manual, &[false, true])?;
    check_installed_edits(Replacement::Automatic, &[false])
}

fn check_installed_edits(mode: Replacement, changes: &[bool]) -> io::Result<()> {
    for &rename in changes {
        let case = Case::new()?;
        let owner = case.pair()?;
        if rename {
            first_download(&case)?;
        }
        case.files(&[(2, "other", b"old")])?;
        let request = crash_change(&case, owner, "Installed", mode)?;
        let _restart = case.start()?;
        let target = case.local.join("other");
        fs::write(&target, b"user edit")?;
        assert!(case.call(op(&request, Step::Rollback)).is_err());
        assert_eq!(fs::read(&target)?, b"user edit");
        fs::copy(&target, case.root.join("saved-edit"))?;
        fs::write(&target, b"old")?;
        assert_eq!(
            case.status(op(&request, Step::Rollback))?,
            Outcome::RolledBack
        );
        assert!(!target.try_exists()?);
        let previous = if rename {
            case.local.join(MOVIE)
        } else {
            case.root.join(format!("{request}.stage"))
        };
        assert_eq!(fs::read(previous)?, b"old");
        assert_eq!(fs::read(case.root.join("saved-edit"))?, b"user edit");
    }
    Ok(())
}

#[test]
fn installed_rollback_releases_vacant_names_without_touching_user_edits() -> io::Result<()> {
    check_vacant_names(Replacement::Manual, &["create", "rename", "replace"])?;
    check_vacant_names(Replacement::Automatic, &["create", "replace"])
}

fn check_vacant_names(mode: Replacement, changes: &[&str]) -> io::Result<()> {
    for &change in changes {
        for edit in ["in-place", "atomic", "delete"] {
            let case = Case::new()?;
            let owner = case.pair()?;
            if change != "create" {
                first_download(&case)?;
            }
            let name = if change == "replace" { MOVIE } else { "other" };
            let content = if change == "rename" { b"old" } else { b"new" };
            case.files(&[(2, name, content)])?;
            let request = crash_change(&case, owner, "Installed", mode)?;
            let next = case.start()?;
            let target = case.local.join(name);
            let saved = case.local.join("saved");
            assert_eq!(fs::read(&target)?, content);
            match edit {
                "in-place" => fs::write(&target, b"user")?,
                "atomic" => {
                    let temp = case.local.join(".tmp-save");
                    fs::write(&temp, b"user")?;
                    fs::rename(temp, &target)?;
                }
                _ => fs::remove_file(&target)?,
            }
            let undo = || op(&request, Step::Rollback);
            if edit != "delete" {
                let result = case.status(undo());
                assert_eq!(fs::read(&target)?, b"user");
                if change == "rename" && edit == "atomic" {
                    assert_eq!(result?, Outcome::RolledBack);
                } else {
                    assert!(result.is_err(), "{change} {edit}");
                }
                fs::rename(&target, &saved)?;
            }
            assert_eq!(case.status(undo())?, Outcome::RolledBack, "{change} {edit}");
            drop(next);
            let _again = case.start()?;
            assert_eq!(case.status(undo())?, Outcome::RolledBack);
            if change == "replace" {
                assert_eq!(fs::read(&target)?, b"old");
            } else {
                assert!(!target.try_exists()?);
            }
            if edit != "delete" {
                assert_eq!(fs::read(&saved)?, b"user");
            }
            if change == "create" {
                // Rescan leaves a rolled-back create alone. An explicit retry can reuse the name.
                case.commit(THIRD, 2)?;
                assert_eq!(fs::read(&target)?, b"new");
            }
            case.plan()?;
        }
    }
    Ok(())
}

fn migrate_claim(case: &Case, earlier: u32) -> io::Result<Owner> {
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    if earlier == 1 {
        db.execute_batch(
            "DROP INDEX committing; CREATE UNIQUE INDEX committing ON operations(scope) WHERE ambiguous=1",
        )
        .unwrap();
    }
    if earlier < 3 {
        db.execute_batch("DROP TABLE digests").unwrap();
    }
    if earlier < 6 {
        db.execute_batch("DROP TABLE restores").unwrap();
    }
    db.pragma_update(None, "user_version", earlier).unwrap();
    drop(db);
    case.hold("Migrating")?;
    let owner = case.spawn()?;
    case.paused("Migrating")?;
    drop(owner);
    case.release()?;
    let version = || {
        Connection::open(case.root.join("runtime.sqlite"))
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap()
    };
    assert_eq!(version(), earlier);
    let next = case.start()?;
    assert_eq!(version(), 8);
    Ok(next)
}

// Captured at 91372288 with stage_with interrupted after three bytes of 42u64.to_be_bytes().
// Schema 2 wrote null for two-way pairs. Earlier records without a download field
// used SHA-256 instead of CRC32 and are refused (journal::tests).
fn schema_two_stream(case: &Case, download: Option<&str>) -> io::Result<Vec<u8>> {
    // Bind the captured operation to this folder. Whole Linux profiles with
    // device-number locations are refused separately. Scope compares JSON bytes.
    let text = fs::read_to_string(case.root.join("sync.db"))?;
    let (_, json) = text.split_once("\n\0").unwrap();
    let checkpoint: serde_json::Value = serde_json::from_str(json)?;
    let root = &checkpoint["bindings"]["7"]["films"]["root"];
    let directory = Directory {
        account: 7,
        pair: "films".into(),
        parent: 1,
        root_marker: root["marker"].as_str().unwrap().into(),
    };
    let id = &root["id"];
    let key = if cfg!(target_os = "macos") {
        "volume_uuid"
    } else {
        "volume"
    };
    let identity = format!(r#"{{"{key}":{},"inode":{}}}"#, id[key], id["inode"]).into_bytes();
    let scope = serde_json::to_vec(&(&directory, &identity))?;
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let stage = case.root.join(format!("{FIRST}.stage"));
    fs::write(&stage, &42u64.to_be_bytes()[..3])?;
    let data = serde_json::to_vec(&serde_json::json!({
        "id": FIRST,
        "directory": directory,
        "mapping": {"id": 2, "remote": "movie.mp4", "local": "movie.mp4"},
        "outcome": {"Allocated": stage.metadata()?.ino()},
        "retry": null,
        "identity": identity,
        "download": download,
        "subfolder": null,
        "streamed": true,
        "revision": 2,
        "baseline": 0,
        "local": [79,83,205,161,140,43,170,12,3,84,187,95,154,62,203,229,
                  237,18,171,77,142,17,186,135,60,47,17,22,18,2,185,69],
        "remote": [77,122,211,102,154,157,190,203,21,238,141,206,99,124,82,56,
                   16,182,235,193,64,47,127,137,196,50,217,0,154,252,175,37],
        "content": {"size": 8, "crc32": 3_197_703_871_u32},
        "change": "Create",
    }))?;
    assert_eq!(
        db.execute(
            "INSERT INTO operations (id,scope,data,ambiguous,reserved,account,updated)
             SELECT ?1,?2,?3,0,8,'7',cursor+1 FROM runtime",
            rusqlite::params![FIRST, scope, data],
        )
        .unwrap(),
        1
    );
    db.execute("UPDATE runtime SET cursor=cursor+1", [])
        .unwrap();
    Ok(data)
}

fn saved_data(case: &Case, request: &str) -> Vec<u8> {
    Connection::open(case.root.join("runtime.sqlite"))
        .unwrap()
        .query_row(
            "SELECT data FROM operations WHERE id=?1",
            [request],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn cancelling_a_schema_two_stream_leaves_the_competing_rescan_intact() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(4, "other", b"next")])?;
    let rescan = crash_download(&case, owner, "Verified")?;
    let before = saved_data(&case, &rescan);
    let stage = case.root.join(format!("{rescan}.stage"));
    let inode = stage.metadata()?.ino();
    // Recreate the overlap in SQLite: today's daemon rejects a second request.
    case.files(&[(2, MOVIE, &42u64.to_be_bytes()), (4, "other", b"next")])?;
    schema_two_stream(&case, Some("Explicit"))?;
    let owner = case.start()?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan_films())?.cursor, cursor);
    assert_eq!(case.status(op(FIRST, Step::Inspect))?, Outcome::Allocated);
    assert_eq!(case.status(op(FIRST, Step::Cancel))?, Outcome::Cancelled);
    drop(owner);
    assert_eq!(saved_data(&case, &rescan), before);
    assert_eq!(stage.metadata()?.ino(), inode);
    assert_eq!(fs::read(stage)?, b"next");
    let _owner = case.start()?;
    let finished = case.call(rescan_films())?.operation.unwrap();
    assert_eq!(finished.request, rescan);
    assert_eq!(finished.outcome, Outcome::Committed);
    assert_eq!(case.local.join("other").metadata()?.ino(), inode);
    assert_eq!(fs::read(case.local.join("other"))?, b"next");
    assert!(!case.local.join(MOVIE).try_exists()?);
    Ok(())
}

#[test]
fn only_a_schema_two_rescan_resumes_after_migration() -> io::Result<()> {
    use sync_core::profile::Profile;
    for download in [None, Some("Explicit"), Some("Rescan")] {
        let case = Case::new()?;
        let mode = if download.is_none() {
            "two-way"
        } else {
            "download"
        };
        drop(case.pair_with(mode)?);
        let bytes = 42u64.to_be_bytes();
        case.files(&[(2, MOVIE, &bytes)])?;
        let automatic = download == Some("Rescan");
        let saved = schema_two_stream(&case, download)?;
        let stage = case.root.join(format!("{FIRST}.stage"));
        let inode = stage.metadata()?.ino();
        let target = case.local.join(MOVIE);
        let owner = migrate_claim(&case, 2)?;
        assert_eq!(case.status(op(FIRST, Step::Inspect))?, Outcome::Allocated);
        drop(owner);
        assert_eq!(saved_data(&case, FIRST), saved);
        let pending = Profile::open(&case.root)?.interrupted_streams(7)?;
        assert_eq!(pending, if automatic { vec![FIRST] } else { vec![] });
        fs::write(case.root.join("range-download"), [])?;
        fs::write(case.root.join("resume-downloads"), [])?;
        let owner = case.start()?;
        if automatic {
            wait(|| target.try_exists())?;
            assert_eq!(case.status(op(FIRST, Step::Inspect))?, Outcome::Committed);
            assert_eq!(target.metadata()?.ino(), inode);
            assert_eq!(fs::read(target)?, bytes);
            drop(owner);
            assert_eq!(case._fixture.finish()?.range_starts, [3]);
        } else {
            assert_eq!(case.status(op(FIRST, Step::Inspect))?, Outcome::Allocated);
            assert_eq!(case.status(op(FIRST, Step::Cancel))?, Outcome::Cancelled);
            drop(owner);
            let next = case.start()?;
            assert_eq!(case.status(op(FIRST, Step::Inspect))?, Outcome::Cancelled);
            drop(next);
            assert!(!target.try_exists()?);
            assert_eq!(stage.metadata()?.ino(), inode);
            assert_eq!(fs::read(stage)?, &bytes[..3]);
            assert!(case._fixture.finish()?.range_starts.is_empty());
        }
    }
    Ok(())
}

#[test]
fn an_earlier_claim_migrates_atomically() -> io::Result<()> {
    for earlier in [1, 3, 4, 5, 6] {
        let case = Case::new()?;
        drop(manual_backup(&case)?);
        let _next = migrate_claim(&case, earlier)?;
        other(&case)?;
        assert_eq!(case.status(commit(SECOND))?, Outcome::Recovered);
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}

#[test]
fn an_earlier_rescan_claim_migrates_atomically() -> io::Result<()> {
    for earlier in 2..=7 {
        let case = Case::new()?;
        let (owner, request) = interrupted(&case, "Backup", Replacement::Automatic)?;
        drop(owner);
        let _next = migrate_claim(&case, earlier)?;
        assert_eq!(change_request(&case, Replacement::Automatic)?, request);
        let backup = case.root.join(format!("{request}.previous"));
        let stage = case.root.join(format!("{request}.stage"));
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert_eq!(fs::read(&backup)?, b"old");
        assert_eq!(fs::read(&stage)?, b"new");
        let resumed = case.call(rescan_films())?.operation.unwrap();
        assert_eq!(resumed.request, request);
        assert_eq!(resumed.outcome, Outcome::Committed);
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Committed
        );
        assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
        assert_eq!(fs::read(backup)?, b"old");
        assert!(!stage.try_exists()?);
        case.files(&[(2, MOVIE, b"new"), (3, "other", b"x")])?;
        let next = case.call(rescan_films())?.operation.unwrap();
        assert_ne!(next.request, request);
        assert_eq!(next.remote, 3);
        assert_eq!(next.outcome, Outcome::Committed);
        assert_eq!(fs::read(case.local.join("other"))?, b"x");
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}
