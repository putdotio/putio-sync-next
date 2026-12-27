use super::*;

struct RestorePermissions<'a> {
    directory: &'a File,
    original: &'a fs::Permissions,
}

impl Drop for RestorePermissions<'_> {
    fn drop(&mut self) {
        let _ = self.directory.set_permissions(self.original.clone());
    }
}

const UPDATED: &[u8] = b"ABCDEFGH";

fn assert_denied(error: io::Error) {
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    assert_eq!(
        error.to_string(),
        "Restore write access to the folder, so that Sync can continue."
    );
    let cause = std::error::Error::source(&error)
        .and_then(|cause| cause.downcast_ref::<io::Error>())
        .expect("missing write error");
    assert_native_denied(cause);
}

fn assert_command_denied(error: io::Error) {
    let message = error.to_string();
    assert!(message.contains("Restore write access"));
    assert!(message.contains("operation commit"));
    assert!(message.contains("operation rollback"));
    assert!(message.contains("same request ID"));
    assert_native_denied(&error);
}

fn assert_native_denied(error: &io::Error) {
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    let cause = std::error::Error::source(error)
        .and_then(|cause| cause.downcast_ref::<io::Error>())
        .expect("missing native permission error");
    assert_eq!(cause.kind(), ErrorKind::PermissionDenied);
    assert!(cause.raw_os_error().is_some());
}

fn verified_replacement() -> io::Result<(Pair, String, Receipt, Receipt)> {
    let (mut pair, id) = Pair::prepare()?;
    let staged = pair.download(&id, DATA, full(DATA))?;
    let original = pair.commit_download(&id, DATA, staged, None)?;
    pair.catalog.verify_bytes(FILE.get(), UPDATED)?;
    let replacement = pair.begin("films", FILE)?;
    let Outcome::Staged(file) = pair.download(&replacement, UPDATED, full(UPDATED))? else {
        panic!("expected completed replacement");
    };
    assert_ne!(file.identity, original.identity);
    assert_eq!(
        pair.advance_request(&replacement, Goal::Verify)?,
        Outcome::Verified(file)
    );
    Ok((pair, replacement, original, file))
}

fn without_write_access(pair: &Pair, check: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let directory = File::open(pair.target.parent().unwrap())?;
    let permissions = directory.metadata()?.permissions();
    {
        let _restore = RestorePermissions {
            directory: &directory,
            original: &permissions,
        };
        let mut locked = permissions.clone();
        locked.set_readonly(true);
        directory.set_permissions(locked)?;
        check()?;
    }
    assert_eq!(directory.metadata()?.permissions(), permissions);
    Ok(())
}

fn resume_after_denial(pair: &Pair, id: &str) -> io::Result<Receipt> {
    let allocated = pair.interrupt_at(id, DATA, 3)?;
    let stage = pair.entry(allocated.identity)?.path();
    let mut profile = pair.open()?;
    profile.pause(&pair.catalog, profile.current()?.0, "films", true)?;
    let revision = profile.current()?.0;
    drop(profile);
    without_write_access(pair, || {
        assert_command_denied(
            pair.open()?
                .pause(&pair.catalog, revision, "films", false)
                .unwrap_err(),
        );
        Ok(())
    })?;
    let mut profile = pair.open()?;
    assert_eq!(profile.current()?.0, revision);
    assert!(profile.folders(&pair.catalog)?.1[0].paused);
    assert_eq!(
        profile.operation(7, id)?.outcome,
        Outcome::Allocated(allocated.identity)
    );
    assert_eq!(fs::read(&stage)?, &DATA[..3]);
    assert!(!pair.target.try_exists()?);
    profile.pause(&pair.catalog, revision, "films", false)?;
    drop(profile);
    assert!(!pair.open()?.folders(&pair.catalog)?.1[0].paused);
    Ok(allocated)
}

#[test]
fn denied_pair_resume_keeps_the_pause_and_stale_allocation() -> io::Result<()> {
    let pair = Pair::unprepared(DATA)?;
    let mut profile = pair.open()?;
    let op = profile.prepare_local(
        &pair.read()?,
        profile.current()?.0,
        "films",
        FILE.get(),
        "0123456789abcdef0123456789abcdef",
        |_| Ok(()),
    )?;
    assert_eq!(op.outcome, Outcome::Intent);
    drop(profile);
    let allocated = resume_after_denial(&pair, &op.id)?;
    let error = pair.download(&op.id, DATA, []).unwrap_err();
    assert!(error.to_string().contains("Operation changed"), "{error}");
    assert_eq!(
        fs::read(pair.entry(allocated.identity)?.path())?,
        &DATA[..3]
    );
    Ok(())
}

#[test]
fn automatic_download_resumes_the_suffix_after_a_denied_pair_resume() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let allocated = resume_after_denial(&pair, &id)?;
    let staged = pair.download(&id, DATA, range(DATA.len(), 3, &DATA[3..]))?;
    assert_eq!(staged, Outcome::Staged(allocated));
    pair.commit_download(&id, DATA, staged, None)?;
    Ok(())
}

#[test]
fn restoring_access_without_a_settings_change_resumes_only_the_suffix() -> io::Result<()> {
    let (pair, id) = Pair::prepare()?;
    let revision = pair.open()?.current()?.0;
    let allocated = pair.interrupt_at(&id, DATA, 3)?;
    without_write_access(&pair, || {
        assert_denied(pair.download(&id, DATA, []).unwrap_err());
        Ok(())
    })?;
    assert_eq!(pair.open()?.current()?.0, revision);
    assert_eq!(
        fs::read(pair.entry(allocated.identity)?.path())?,
        &DATA[..3]
    );
    let staged = pair.download(&id, DATA, range(DATA.len(), 3, &DATA[3..]))?;
    assert_eq!(staged, Outcome::Staged(allocated));
    pair.commit_download(&id, DATA, staged, None)?;
    Ok(())
}

#[test]
fn rename_denied_after_backup_keeps_both_files_for_recovery() -> io::Result<()> {
    let (pair, replacement, original, file) = verified_replacement()?;
    let stage = pair.entry(file.identity)?.path();
    let directory = File::open(pair.target.parent().unwrap())?;
    let permissions = directory.metadata()?.permissions();
    let mut denied = false;
    {
        let _restore = RestorePermissions {
            directory: &directory,
            original: &permissions,
        };
        let result = pair.open()?.advance(
            7,
            &replacement,
            Goal::Commit,
            SystemTime::now(),
            || pair.read(),
            |phase| {
                if phase == Boundary::BeforeInstall {
                    assert!(!pair.target.try_exists()?);
                    let mut locked = permissions.clone();
                    locked.set_readonly(true);
                    directory.set_permissions(locked)?;
                    denied = true;
                }
                Ok(())
            },
        );
        assert!(denied);
        assert_denied(result.unwrap_err());
        assert_denied(
            pair.advance_request(&replacement, Goal::Commit)
                .unwrap_err(),
        );
    }
    assert_eq!(directory.metadata()?.permissions(), permissions);
    assert_eq!(
        pair.open()?.operation(7, &replacement)?.outcome,
        Outcome::Ambiguous(file)
    );
    assert!(!pair.target.try_exists()?);
    assert_eq!(fs::read(pair.entry(original.identity)?.path())?, DATA);
    assert_eq!(stage.metadata()?.ino(), file.identity);
    assert_eq!(fs::read(&stage)?, UPDATED);
    assert_eq!(
        pair.advance_request(&replacement, Goal::Commit)?,
        Outcome::Recovered(file)
    );
    assert!(!stage.try_exists()?);
    pair.assert_target(Some((file, UPDATED)))?;
    assert_eq!(
        pair.open()?.operation(7, &replacement)?.outcome,
        Outcome::Recovered(file)
    );
    assert!(pair.open()?.plan(&pair.catalog, "films")?.is_empty());
    Ok(())
}

#[test]
fn rollback_denied_before_restore_repeats_with_the_same_request() -> io::Result<()> {
    let (pair, replacement, original, file) = verified_replacement()?;
    let error = pair
        .open()?
        .advance(
            7,
            &replacement,
            Goal::Commit,
            SystemTime::now(),
            || pair.read(),
            |phase| {
                if phase == Boundary::BeforeInstall {
                    return Err(ErrorKind::Interrupted.into());
                }
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    let directory = File::open(pair.target.parent().unwrap())?;
    let permissions = directory.metadata()?.permissions();
    {
        let _restore = RestorePermissions {
            directory: &directory,
            original: &permissions,
        };
        let error = pair
            .open()?
            .rollback(7, &replacement, |phase| {
                if phase == Boundary::BeforeRestore {
                    let mut locked = permissions.clone();
                    locked.set_readonly(true);
                    directory.set_permissions(locked)?;
                }
                Ok(())
            })
            .unwrap_err();
        assert_command_denied(error);
    }
    assert!(!pair.target.try_exists()?);
    assert_eq!(fs::read(pair.entry(original.identity)?.path())?, DATA);
    assert_eq!(fs::read(pair.entry(file.identity)?.path())?, UPDATED);
    assert_eq!(
        pair.open()?.rollback(7, &replacement, |_| Ok(()))?.outcome,
        Outcome::RolledBack
    );
    pair.assert_target(Some((original, DATA)))?;
    assert_eq!(fs::read(pair.entry(file.identity)?.path())?, UPDATED);
    Ok(())
}

#[test]
fn locked_destination_preserves_original_and_retries_verified_replacement() -> io::Result<()> {
    let (pair, replacement, original, file) = verified_replacement()?;
    let request = &replacement;
    let bytes = UPDATED;
    let stage = pair.entry(file.identity)?.path();

    without_write_access(&pair, || {
        assert_denied(pair.advance_request(request, Goal::Commit).unwrap_err());
        Ok(())
    })?;
    pair.assert_target(Some((original, DATA)))?;
    assert_eq!(stage.metadata()?.ino(), file.identity);
    assert_eq!(fs::read(&stage)?, bytes);
    assert_eq!(
        pair.open()?.operation(7, request)?.outcome,
        Outcome::Verified(file)
    );
    assert_eq!(pair.download(request, bytes, [])?, Outcome::Verified(file));
    assert_eq!(
        pair.advance_request(request, Goal::Commit)?,
        Outcome::Committed(file)
    );
    assert!(!stage.try_exists()?);
    pair.assert_target(Some((file, bytes)))?;
    let profile = pair.open()?;
    assert_eq!(
        profile.operation(7, request)?.outcome,
        Outcome::Committed(file)
    );
    assert!(profile.plan(&pair.catalog, "films")?.is_empty());
    Ok(())
}
