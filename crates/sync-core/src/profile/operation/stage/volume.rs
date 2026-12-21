use super::super::{Boundary, Goal, Outcome, Profile, Source};
use crate::folders::{Catalog, Entry, FileId, Filters};
use std::cell::Cell;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::time::SystemTime;

thread_local! {
    pub(super) static OTHER_DEVICE: Cell<bool> = const { Cell::new(false) };
}

const FIRST: &str = "0123456789abcdef0123456789abcdef";
const SECOND: &str = "1123456789abcdef0123456789abcdef";
const THIRD: &str = "2123456789abcdef0123456789abcdef";

struct Pair {
    _dir: tempfile::TempDir,
    root: PathBuf,
    local: PathBuf,
    target: PathBuf,
    catalog: Catalog,
}

impl Pair {
    fn new(nested: bool) -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let root = base.join("profile");
        let local = base.join("films");
        fs::create_dir(&root)?;
        fs::create_dir(&local)?;
        fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
        let mut entries = Vec::new();
        let (parent, folder) = if nested {
            entries.push(Entry {
                id: FileId::new(10),
                parent: FileId::ROOT,
                name: "Extras".into(),
                directory: true,
            });
            fs::create_dir(local.join("Extras"))?;
            (FileId::new(10), local.join("Extras"))
        } else {
            (FileId::ROOT, local.clone())
        };
        entries.push(Entry {
            id: FileId::new(42),
            parent,
            name: "film.bin".into(),
            directory: false,
        });
        let catalog = Catalog::new(7, entries)?.with_complete_trees(&[FileId::ROOT])?;
        let mut profile = Profile::open(&root)?;
        let config = format!(
            "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = 'download'\n"
        );
        let token = profile.preview(&catalog, 1, config)?.token.clone();
        profile.apply(&catalog, &token, |_| Ok(()))?;
        Ok(Self {
            _dir: dir,
            root,
            local,
            target: folder.join("film.bin"),
            catalog,
        })
    }

    fn source(&self, data: &[u8]) -> io::Result<Source> {
        Source::new(self.catalog.clone(), [(42, data.to_vec())].into())
    }

    fn prepare(&self, request: &str, data: &[u8]) -> io::Result<PathBuf> {
        let mut profile = Profile::open(&self.root)?;
        let source = self.source(data)?;
        OTHER_DEVICE.set(true);
        let result =
            profile.prepare_local(&source, profile.current()?.0, "films", 42, request, |_| {
                Ok(())
            });
        OTHER_DEVICE.set(false);
        let op = result?;
        let path = self.local.join(op.staging.unwrap().name());
        let metadata = fs::metadata(&path)?;
        assert_eq!(metadata.dev(), fs::metadata(&self.local)?.dev());
        assert_eq!(metadata.mode() & 0o777, 0o700);
        Ok(path)
    }

    fn step(&self, request: &str, data: &[u8], goal: Goal) -> io::Result<Outcome> {
        Ok(Profile::open(&self.root)?
            .advance(
                7,
                request,
                goal,
                SystemTime::now(),
                || self.source(data),
                |_| Ok(()),
            )?
            .outcome)
    }
}

#[test]
fn resume_in_verified_pair_after_restart_and_ignore_private_entries() -> io::Result<()> {
    for nested in [false, true] {
        let pair = Pair::new(nested)?;
        let scratch = pair.prepare(FIRST, b"abcd")?;
        let stage = scratch.join(format!("{FIRST}.stage"));
        let read = || pair.source(b"abcd");
        let interrupted = Profile::open(&pair.root)?
            .stage_with(
                7,
                FIRST,
                SystemTime::now(),
                read,
                |_, offset, file| {
                    assert_eq!(offset, 0);
                    file.write_all(b"ab")?;
                    Err(io::ErrorKind::ConnectionReset.into())
                },
                |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(interrupted.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(fs::read(&stage)?, b"ab");
        assert!(!pair.root.join(format!("{FIRST}.stage")).try_exists()?);
        let inode = fs::metadata(&stage)?.ino();
        let refuse_resume = || -> io::Result<()> {
            let mut profile = Profile::open(&pair.root)?;
            let result = profile.stage_with(
                7,
                FIRST,
                SystemTime::now(),
                read,
                |_, _, _| panic!("opened media without the original folder"),
                |_| Ok(()),
            );
            assert!(result.is_err());
            assert!(matches!(
                profile.operation(7, FIRST)?.outcome,
                Outcome::Allocated(_)
            ));
            Ok(())
        };
        let away = pair.root.with_file_name("away");
        fs::rename(&pair.local, &away)?;
        refuse_resume()?;
        assert!(!pair.local.try_exists()?);
        fs::create_dir(&pair.local)?;
        fs::copy(
            away.join(".putio-sync-root"),
            pair.local.join(".putio-sync-root"),
        )?;
        refuse_resume()?;
        assert!(!scratch.try_exists()?);
        fs::rename(&pair.local, pair.root.with_file_name("other"))?;
        fs::rename(away, &pair.local)?;
        let retained = scratch.join("unexpected");
        fs::write(&retained, b"keep")?;
        let relative = retained.strip_prefix(&pair.local).unwrap();
        assert!(Filters::new(&[], &[])?.excluded(relative));
        Profile::open(&pair.root)?.stage_with(
            7,
            FIRST,
            SystemTime::now(),
            read,
            |_, offset, file| {
                assert_eq!(offset, 2);
                let mut prefix = Vec::new();
                file.read_to_end(&mut prefix)?;
                assert_eq!(prefix, b"ab");
                file.write_all(b"cd")
            },
            |_| Ok(()),
        )?;
        pair.step(FIRST, b"abcd", Goal::Verify)?;
        assert!(matches!(
            pair.step(FIRST, b"abcd", Goal::Commit)?,
            Outcome::Committed(_)
        ));
        assert_eq!(fs::metadata(&pair.target)?.ino(), inode);
        assert_eq!(fs::read(&pair.target)?, b"abcd");
        assert_eq!(fs::read(retained)?, b"keep");
        assert!(
            Profile::open(&pair.root)?
                .plan(&read()?.catalog, "films")?
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn refuse_replaced_staging_even_when_the_original_file_moves_with_it() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let scratch = pair.prepare(FIRST, b"abc")?;
    let stage = scratch.join(format!("{FIRST}.stage"));
    pair.step(FIRST, b"abc", Goal::Stage)?;
    let saved = pair.root.with_file_name("saved");
    fs::rename(&scratch, &saved)?;
    symlink(&saved, &scratch)?;
    assert!(pair.step(FIRST, b"abc", Goal::Verify).is_err());
    fs::remove_file(&scratch)?;
    assert!(pair.step(FIRST, b"abc", Goal::Verify).is_err());
    assert!(!scratch.try_exists()?);
    fs::create_dir(&scratch)?;
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700))?;
    fs::copy(
        saved.join(".putio-sync-root"),
        scratch.join(".putio-sync-root"),
    )?;
    let original = saved.join(format!("{FIRST}.stage"));
    fs::rename(&original, &stage)?;
    assert!(pair.step(FIRST, b"abc", Goal::Verify).is_err());
    assert!(pair.prepare(SECOND, b"abc").is_err());
    assert_eq!(fs::read(&stage)?, b"abc");
    fs::rename(stage, original)?;
    fs::rename(&scratch, pair.root.with_file_name("other"))?;
    fs::rename(saved, &scratch)?;
    let marker = scratch.join(".putio-sync-root");
    fs::rename(&marker, scratch.join("unbound"))?;
    assert!(pair.step(FIRST, b"abc", Goal::Verify).is_err());
    fs::rename(scratch.join("unbound"), marker)?;
    pair.step(FIRST, b"abc", Goal::Verify)?;
    fs::write(&pair.target, b"editor")?;
    assert!(pair.step(FIRST, b"abc", Goal::Commit).is_err());
    assert_eq!(fs::read(pair.target)?, b"editor");
    Ok(())
}

#[test]
fn cancellation_reopens_private_storage_and_retains_changed_bytes() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let scratch = pair.prepare(FIRST, b"abc")?;
    let stage = scratch.join(format!("{FIRST}.stage"));
    let read = || pair.source(b"abc");
    let mut profile = Profile::open(&pair.root)?;
    profile
        .stage_with(
            7,
            FIRST,
            SystemTime::now(),
            read,
            |_, _, file| {
                file.write_all(b"x")?;
                Err(io::ErrorKind::ConnectionReset.into())
            },
            |_| Ok(()),
        )
        .unwrap_err();
    profile
        .cancel(7, FIRST, read, |at| {
            if at == Boundary::CleanupPending {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        })
        .unwrap_err();
    drop(profile);
    let moved = pair.local.join("renamed");
    fs::rename(&scratch, &moved)?;
    let mut profile = Profile::open(&pair.root)?;
    assert!(profile.cancel(7, FIRST, read, |_| Ok(())).is_err());
    assert!(profile.plan(&read()?.catalog, "films").is_err());
    drop(profile);
    fs::rename(moved, &scratch)?;
    let saved = scratch.join("saved");
    fs::rename(&stage, &saved)?;
    fs::write(&stage, b"x")?;
    assert!(
        Profile::open(&pair.root)?
            .cancel(7, FIRST, read, |_| Ok(()))
            .is_err()
    );
    assert_eq!(fs::read(&stage)?, b"x");
    fs::rename(&stage, scratch.join("editor"))?;
    fs::rename(saved, &stage)?;
    assert_eq!(
        Profile::open(&pair.root)?
            .cancel(7, FIRST, read, |_| Ok(()))?
            .outcome,
        Outcome::Cancelled
    );
    assert!(
        Profile::open(&pair.root)?
            .inspect_operation(7, FIRST)?
            .1
            .is_some()
    );
    assert_eq!(pair.prepare(SECOND, b"abc")?, scratch);
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        pair.step(SECOND, b"abc", goal)?;
    }
    assert_eq!(fs::read(stage)?, b"x");
    assert_eq!(fs::read(pair.target)?, b"abc");
    Ok(())
}

#[test]
fn late_changes_never_publish_a_substitute_or_overwrite_an_occupant() -> io::Result<()> {
    for swap in [false, true] {
        let pair = Pair::new(false)?;
        let scratch = pair.prepare(FIRST, b"abc")?;
        pair.step(FIRST, b"abc", Goal::Stage)?;
        pair.step(FIRST, b"abc", Goal::Verify)?;
        let stage = scratch.join(format!("{FIRST}.stage"));
        let saved = scratch.join("saved");
        let result = Profile::open(&pair.root)?.advance(
            7,
            FIRST,
            Goal::Commit,
            SystemTime::now(),
            || pair.source(b"abc"),
            |at| {
                if at == Boundary::BeforeInstall {
                    if swap {
                        fs::rename(&stage, &saved)?;
                        fs::write(&stage, b"bad")?;
                    } else {
                        fs::write(&pair.target, b"editor")?;
                    }
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        if swap {
            assert!(!pair.target.try_exists()?);
            assert_eq!(fs::read(&stage)?, b"bad");
            assert_eq!(fs::read(&saved)?, b"abc");
        } else {
            assert_eq!(fs::read(&pair.target)?, b"editor");
            assert_eq!(fs::read(&stage)?, b"abc");
        }
    }
    Ok(())
}

#[test]
fn replacement_keeps_backup_on_destination_through_recovery_and_rollback() -> io::Result<()> {
    let pair = Pair::new(true)?;
    let scratch = pair.prepare(FIRST, b"old")?;
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        pair.step(FIRST, b"old", goal)?;
    }
    let original = fs::metadata(&pair.target)?.ino();
    for (request, stop) in [(SECOND, Boundary::Installed), (THIRD, Boundary::Backup)] {
        assert_eq!(pair.prepare(request, b"new")?, scratch);
        pair.step(request, b"new", Goal::Stage)?;
        pair.step(request, b"new", Goal::Verify)?;
        let backup = scratch.join(format!("{request}.previous"));
        let error = Profile::open(&pair.root)?
            .advance(
                7,
                request,
                Goal::Commit,
                SystemTime::now(),
                || pair.source(b"new"),
                |at| {
                    if at == stop {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::metadata(&backup)?.ino(), original);
        assert_eq!(fs::read(&backup)?, b"old");
        assert!(!pair.root.join(format!("{request}.previous")).try_exists()?);
        if stop == Boundary::Installed {
            let saved = pair.root.with_file_name("saved");
            assert!(
                Profile::open(&pair.root)?
                    .rollback(7, request, |at| {
                        if at == Boundary::BeforeRetract {
                            fs::rename(&scratch, &saved)?;
                        }
                        Ok(())
                    })
                    .is_err()
            );
            assert_eq!(fs::read(&pair.target)?, b"new");
            fs::rename(saved, &scratch)?;
            let original_backup = scratch.join("original");
            assert!(
                Profile::open(&pair.root)?
                    .rollback(7, request, |at| {
                        if at == Boundary::BeforeRestore {
                            fs::rename(&backup, &original_backup)?;
                            fs::write(&backup, b"editor")?;
                        }
                        Ok(())
                    })
                    .is_err()
            );
            assert!(!pair.target.try_exists()?);
            assert_eq!(fs::read(&backup)?, b"editor");
            fs::rename(&backup, scratch.join("edited"))?;
            fs::rename(original_backup, &backup)?;
            Profile::open(&pair.root)?.rollback(7, request, |_| Ok(()))?;
            assert_eq!(fs::read(scratch.join(format!("{request}.stage")))?, b"new");
            assert_eq!(fs::metadata(&pair.target)?.ino(), original);
        } else {
            assert!(matches!(
                pair.step(request, b"new", Goal::Commit)?,
                Outcome::Recovered(_)
            ));
            assert_eq!(fs::read(&pair.target)?, b"new");
            assert_eq!(fs::read(backup)?, b"old");
        }
    }
    Ok(())
}
