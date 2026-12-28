use super::super::{Boundary, Goal, Operation, Outcome, Profile, Source, Stale, Unattended};
use crate::folders::{Catalog, Entry, FileId, Filters};
use std::cell::Cell;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::time::SystemTime;

thread_local! {
    pub(in crate::profile::operation) static OTHER_DEVICE: Cell<bool> = const { Cell::new(false) };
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
                version: None,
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
            version: None,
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

    fn request(&self, data: &[u8]) -> io::Result<Operation> {
        let mut profile = Profile::open(&self.root)?;
        let id = profile
            .request_download(&self.source(data)?, "films", 42, |_| Ok(()))?
            .expect("a download request");
        profile.operation(7, &id)
    }

    fn prepare(&self, data: &[u8]) -> io::Result<(String, PathBuf)> {
        OTHER_DEVICE.set(true);
        let result = self.request(data);
        OTHER_DEVICE.set(false);
        let op = result?;
        let path = self.private_path(&op)?;
        Ok((op.id, path))
    }

    fn explicit(&self, request: &str, data: &[u8]) -> io::Result<Operation> {
        let mut profile = Profile::open(&self.root)?;
        let source = self.source(data)?;
        let revision = profile.current()?.0;
        profile.prepare_local(&source, revision, "films", 42, request, |_| Ok(()))
    }

    fn manual(&self, request: &str, data: &[u8]) -> io::Result<PathBuf> {
        OTHER_DEVICE.set(true);
        let result = self.explicit(request, data);
        OTHER_DEVICE.set(false);
        self.private_path(&result?)
    }

    // Captured from earlier_intent_cannot_stream_during_a_pending_install at
    // 29ad5135. Only the folder and private staging identities vary per run.
    fn captured_intent(&self, profile: &mut Profile, request: &str) -> io::Result<Operation> {
        let settings = Profile::saved_settings(&profile.active, 7)?;
        let (root, dir) = profile.bindings.open(&self.root, &settings, 7, "films")?;
        let mut op: Operation = serde_json::from_value(serde_json::json!({
            "id": request,
            "directory": {"account": 7, "pair": "films", "root_marker": root.marker, "parent": 0},
            "identity": root.key()?,
            "subfolder": null,
            "mapping": {"id": 42, "remote": "film.bin", "local": "film.bin"},
            "outcome": "Intent", "retry": null, "download": "Explicit",
            "revision": 2, "baseline": 0,
            "local": [79,83,205,161,140,43,170,12,3,84,187,95,154,62,203,229,
                      237,18,171,77,142,17,186,135,60,47,17,22,18,2,185,69],
            "remote": [60,116,166,169,13,197,224,80,141,208,108,173,210,189,112,148,
                       88,109,214,178,73,129,208,227,209,100,118,120,219,207,212,8],
            "content": {"size": 3, "crc32": 891_568_578},
            "change": "Create",
        }))?;
        OTHER_DEVICE.set(true);
        let scratch = profile.prepare_scratch(&mut op, &dir);
        OTHER_DEVICE.set(false);
        scratch?;
        Ok(op)
    }

    fn private_path(&self, op: &Operation) -> io::Result<PathBuf> {
        let path = self.local.join(op.staging.as_ref().unwrap().name());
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
fn missing_idle_staging_is_replaced_only_when_a_new_download_needs_it() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let (first, scratch) = pair.prepare(b"old")?;
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        pair.step(&first, b"old", goal)?;
    }
    fs::remove_file(scratch.join(".putio-sync-root"))?;
    fs::remove_dir(&scratch)?;
    let mut profile = Profile::open(&pair.root)?;
    let catalog = pair.source(b"old")?.catalog;
    assert!(profile.folders(&catalog)?.1[0].unavailable.is_none());
    assert!(profile.plan(&catalog, "films")?.is_empty());
    let config = fs::read_to_string(pair.root.join("config.toml"))?;
    profile.preview(&catalog, profile.current()?.0, config)?;
    drop(profile);
    assert_eq!(fs::read_dir(&pair.local)?.count(), 2);
    let (second, next) = pair.prepare(b"new")?;
    assert_ne!(next, scratch);
    assert!(!scratch.try_exists()?);
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        pair.step(&second, b"new", goal)?;
    }
    assert_eq!(fs::read(pair.target)?, b"new");
    assert_eq!(fs::read(next.join(format!("{second}.previous")))?, b"old");
    Ok(())
}

#[test]
fn a_new_directory_cannot_resume_an_old_request_or_expose_returned_stages() -> io::Result<()> {
    let pair = Pair::new(true)?;
    let scratch = pair.manual(FIRST, b"abc")?;
    pair.step(FIRST, b"abc", Goal::Stage)?;
    let away = pair.root.with_file_name("away");
    fs::rename(&scratch, &away)?;
    let next = pair.manual(SECOND, b"abc")?;
    let name = format!("{FIRST}.stage");
    fs::rename(away.join(&name), next.join(&name))?;
    assert!(pair.step(FIRST, b"abc", Goal::Verify).is_err());
    assert_eq!(fs::read(next.join(&name))?, b"abc");
    fs::rename(next.join(&name), away.join(&name))?;
    let moved = pair.local.join("Extras/renamed");
    fs::rename(&away, &moved)?;
    let mut profile = Profile::open(&pair.root)?;
    let catalog = pair.source(b"abc")?.catalog;
    assert!(profile.plan(&catalog, "films").is_err());
    let config = fs::read_to_string(pair.root.join("config.toml"))?;
    assert!(
        profile
            .preview(
                &catalog,
                profile.current()?.0,
                config.replace("download'", "two-way'")
            )
            .is_err()
    );
    assert_eq!(fs::read(moved.join(name))?, b"abc");
    Ok(())
}

#[test]
fn cancel_releases_the_claim_when_private_staging_is_missing() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let (first, scratch) = pair.prepare(b"abc")?;
    pair.step(&first, b"abc", Goal::Stage)?;
    let away = pair.root.with_file_name("away");
    fs::rename(&scratch, &away)?;
    let mut profile = Profile::open(&pair.root)?;
    let cancelled = profile.cancel(7, &first, || panic!("unexpected read"), |_| Ok(()))?;
    assert_eq!(cancelled.outcome, Outcome::Cancelled);
    drop(profile);
    assert!(!Profile::open(&pair.root)?.operation(7, &first)?.claimed());
    assert_eq!(fs::read(away.join(format!("{first}.stage")))?, b"abc");
    assert!(!scratch.try_exists()?);
    Ok(())
}

#[test]
fn offline_cancellation_retains_stages_and_keeps_publication_claims() -> io::Result<()> {
    for paused in [false, true] {
        let pair = Pair::new(false)?;
        let scratch = pair.manual(FIRST, b"abc")?;
        pair.step(FIRST, b"abc", Goal::Stage)?;
        pair.manual(SECOND, b"abc")?;
        pair.step(SECOND, b"abc", Goal::Stage)?;
        pair.step(SECOND, b"abc", Goal::Verify)?;
        let mut profile = Profile::open(&pair.root)?;
        let error = profile
            .advance(
                7,
                SECOND,
                Goal::Commit,
                SystemTime::now(),
                || pair.source(b"abc"),
                |at| {
                    if at == Boundary::Ambiguous {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        let away = pair.root.with_file_name("away");
        if paused {
            profile.pause(&pair.catalog, profile.current()?.0, "films", true)?;
        } else {
            fs::rename(&pair.local, &away)?;
        }
        let no_read = || panic!("cancel read the remote source");
        let error = profile
            .cancel(7, FIRST, no_read, |at| {
                if at == Boundary::CleanupPending {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        drop(profile);
        let mut profile = Profile::open(&pair.root)?;
        assert_eq!(
            profile.cancel(7, FIRST, no_read, |_| Ok(()))?.outcome,
            Outcome::Cancelled
        );
        assert!(profile.cancel(7, SECOND, no_read, |_| Ok(())).is_err());
        drop(profile);
        let profile = Profile::open(&pair.root)?;
        assert!(profile.operation(7, SECOND)?.claimed());
        assert!(profile.inspect_operation(7, FIRST)?.1.is_some());
        if !paused {
            assert!(!pair.local.try_exists()?);
            fs::rename(&away, &pair.local)?;
        }
        for id in [FIRST, SECOND] {
            assert_eq!(fs::read(scratch.join(format!("{id}.stage")))?, b"abc");
        }
        assert!(!pair.target.try_exists()?);
    }
    Ok(())
}

#[test]
fn a_running_download_reserves_space_unless_its_volume_is_surely_another() -> io::Result<()> {
    use serde_json::{Value, json};

    #[derive(Clone, Copy)]
    enum Reservation {
        ProfileDisk,
        Same,
        Other,
        Inconsistent,
        Unknown,
    }
    use Reservation::*;

    for reservation in [ProfileDisk, Same, Other, Inconsistent, Unknown] {
        let pair = Pair::new(false)?;
        let (first, _) = pair.prepare(b"abc")?;
        let mut profile = Profile::open(&pair.root)?;
        let mut other = profile.operation(7, &first)?;
        other.directory.pair = "disconnected".into();
        other.id = THIRD.into();
        other.content.size = i64::MAX.unsigned_abs();
        let mut stage = serde_json::to_value(&other.staging)?;
        let mut root: Value = serde_json::from_slice(&other.identity)?;
        #[cfg(target_os = "macos")]
        let (key, different, unknown) = ("volume_uuid", json!(vec![17_u8; 16]), Value::Null);
        #[cfg(target_os = "linux")]
        let (key, different, unknown) = ("volume", json!(u64::MAX), json!(0));
        assert_ne!(root[key], different);
        match reservation {
            ProfileDisk => stage = Value::Null,
            Same => (),
            Other => {
                root[key] = different.clone();
                stage["id"][key] = different;
            }
            Inconsistent => stage["id"][key] = different,
            Unknown => {
                root[key] = unknown.clone();
                stage["id"][key] = unknown;
            }
        }
        other.identity = serde_json::to_vec(&root)?;
        other.staging = serde_json::from_value(stage)?;
        profile.journal.insert(&other)?;
        let first = profile.operation(7, &first)?;
        let scratch = profile.scratch(&first)?;
        profile.check_space(&first, &scratch, 0)?;
        let running = profile.running.lease(THIRD, profile.deadlines());
        let checked = profile.check_space(&first, &scratch, 0);
        if matches!(reservation, Other) {
            checked?;
        } else {
            assert_eq!(checked.unwrap_err().kind(), io::ErrorKind::StorageFull);
        }
        drop(running);
        profile.check_space(&first, &scratch, 0)?;
    }
    Ok(())
}

#[test]
fn resume_in_verified_pair_after_restart_and_ignore_private_entries() -> io::Result<()> {
    for nested in [false, true] {
        let pair = Pair::new(nested)?;
        let (first, scratch) = pair.prepare(b"abcd")?;
        let stage = scratch.join(format!("{first}.stage"));
        let read = || pair.source(b"abcd");
        let interrupted = Profile::open(&pair.root)?
            .stage_with(
                7,
                &first,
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
        assert!(!pair.root.join(format!("{first}.stage")).try_exists()?);
        let inode = fs::metadata(&stage)?.ino();
        let refuse_resume = || -> io::Result<()> {
            let mut profile = Profile::open(&pair.root)?;
            let result = profile.stage_with(
                7,
                &first,
                SystemTime::now(),
                read,
                |_, _, _| panic!("opened media without the original folder"),
                |_| Ok(()),
            );
            assert!(result.is_err());
            assert!(matches!(
                profile.operation(7, &first)?.outcome,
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
            &first,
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
        pair.step(&first, b"abcd", Goal::Verify)?;
        assert!(matches!(
            pair.step(&first, b"abcd", Goal::Commit)?,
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
    let (id, scratch) = pair.prepare(b"abc")?;
    let stage = scratch.join(format!("{id}.stage"));
    pair.step(&id, b"abc", Goal::Stage)?;
    let saved = pair.root.with_file_name("saved");
    fs::rename(&scratch, &saved)?;
    symlink(&saved, &scratch)?;
    assert!(pair.step(&id, b"abc", Goal::Verify).is_err());
    fs::remove_file(&scratch)?;
    assert!(pair.step(&id, b"abc", Goal::Verify).is_err());
    assert!(!scratch.try_exists()?);
    fs::create_dir(&scratch)?;
    fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700))?;
    fs::copy(
        saved.join(".putio-sync-root"),
        scratch.join(".putio-sync-root"),
    )?;
    let original = saved.join(format!("{id}.stage"));
    fs::rename(&original, &stage)?;
    assert!(pair.step(&id, b"abc", Goal::Verify).is_err());
    let error = pair.prepare(b"abc").unwrap_err();
    assert_eq!(error.to_string(), "Restore the original staging directory.");
    assert_eq!(fs::read(&stage)?, b"abc");
    fs::rename(stage, original)?;
    fs::rename(&scratch, pair.root.with_file_name("other"))?;
    fs::rename(saved, &scratch)?;
    let marker = scratch.join(".putio-sync-root");
    fs::rename(&marker, scratch.join("unbound"))?;
    assert!(pair.step(&id, b"abc", Goal::Verify).is_err());
    fs::rename(scratch.join("unbound"), marker)?;
    pair.step(&id, b"abc", Goal::Verify)?;
    fs::write(&pair.target, b"editor")?;
    assert!(pair.step(&id, b"abc", Goal::Commit).is_err());
    assert_eq!(fs::read(pair.target)?, b"editor");
    Ok(())
}

#[test]
fn cancellation_reopens_private_storage_and_retains_changed_bytes() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let (first, scratch) = pair.prepare(b"abc")?;
    let stage = scratch.join(format!("{first}.stage"));
    let read = || pair.source(b"abc");
    let mut profile = Profile::open(&pair.root)?;
    profile
        .stage_with(
            7,
            &first,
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
        .cancel(7, &first, read, |at| {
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
    assert!(profile.plan(&read()?.catalog, "films").is_err());
    fs::create_dir(&scratch)?;
    assert!(profile.cancel(7, &first, read, |_| Ok(())).is_err());
    fs::remove_dir(&scratch)?;
    drop(profile);
    fs::rename(moved, &scratch)?;
    let saved = scratch.join("saved");
    fs::rename(&stage, &saved)?;
    fs::write(&stage, b"x")?;
    assert!(
        Profile::open(&pair.root)?
            .cancel(7, &first, read, |_| Ok(()))
            .is_err()
    );
    assert_eq!(fs::read(&stage)?, b"x");
    fs::rename(&stage, scratch.join("editor"))?;
    fs::rename(saved, &stage)?;
    assert_eq!(
        Profile::open(&pair.root)?
            .cancel(7, &first, read, |_| Ok(()))?
            .outcome,
        Outcome::Cancelled
    );
    assert!(
        Profile::open(&pair.root)?
            .inspect_operation(7, &first)?
            .1
            .is_some()
    );
    let (second, next) = pair.prepare(b"abc")?;
    assert_eq!(next, scratch);
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        pair.step(&second, b"abc", goal)?;
    }
    assert_eq!(fs::read(stage)?, b"x");
    assert_eq!(fs::read(pair.target)?, b"abc");
    Ok(())
}

#[test]
fn earlier_intent_cannot_stream_during_a_pending_install() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let scratch = pair.manual(FIRST, b"abc")?;
    assert_eq!(pair.manual(SECOND, b"abc")?, scratch);
    let mut profile = Profile::open(&pair.root)?;
    for id in [FIRST, SECOND] {
        let prepared = profile.operation(7, id)?;
        assert_eq!(pair.captured_intent(&mut profile, id)?, prepared);
    }
    drop(profile);
    check_pending_install(pair, scratch)
}

#[test]
fn saved_intent_cannot_stream_during_a_pending_install() -> io::Result<()> {
    let pair = Pair::new(false)?;
    let mut profile = Profile::open(&pair.root)?;
    let first = pair.captured_intent(&mut profile, FIRST)?;
    let scratch = pair.private_path(&first)?;
    profile.journal.insert(&first)?;
    let second = pair.captured_intent(&mut profile, SECOND)?;
    assert_eq!(pair.private_path(&second)?, scratch);
    profile.journal.insert(&second)?;
    drop(profile);
    check_pending_install(pair, scratch)
}

fn check_pending_install(pair: Pair, scratch: PathBuf) -> io::Result<()> {
    pair.step(FIRST, b"abc", Goal::Stage)?;
    pair.step(FIRST, b"abc", Goal::Verify)?;
    let stage = scratch.join(format!("{FIRST}.stage"));
    let inode = stage.metadata()?.ino();
    let interrupted = Profile::open(&pair.root)?.advance(
        7,
        FIRST,
        Goal::Commit,
        SystemTime::now(),
        || pair.source(b"abc"),
        |at| {
            if at == Boundary::BeforeInstall {
                return Err(io::Error::other("interrupted"));
            }
            Ok(())
        },
    );
    assert_eq!(interrupted.unwrap_err().to_string(), "interrupted");
    let mut profile = Profile::open(&pair.root)?;
    let result = profile.stage_with(
        7,
        SECOND,
        SystemTime::now(),
        || pair.source(b"abc"),
        |_, _, _| panic!("requested a second stream"),
        |_| Ok(()),
    );
    assert!(result.unwrap_err().to_string().contains(FIRST));
    assert_eq!(profile.operation(7, SECOND)?.outcome, Outcome::Intent);
    assert!(!scratch.join(format!("{SECOND}.stage")).try_exists()?);
    assert!(!pair.target.try_exists()?);
    assert_eq!(stage.metadata()?.ino(), inode);
    assert_eq!(fs::read(stage)?, b"abc");
    drop(profile);
    pair.step(FIRST, b"abc", Goal::Commit)?;
    assert_eq!(pair.target.metadata()?.ino(), inode);
    assert_eq!(fs::read(pair.target)?, b"abc");
    Ok(())
}

#[test]
fn profile_stages_keep_the_claim_when_bytes_change_at_install() -> io::Result<()> {
    for replace in [false, true] {
        for boundary in [Boundary::BeforeInstall, Boundary::Installed] {
            let pair = Pair::new(false)?;
            if replace {
                let first = pair.request(b"old")?.id;
                for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
                    pair.step(&first, b"old", goal)?;
                }
            }
            let reservation = !replace && boundary == Boundary::BeforeInstall;
            let prepare = |id: &str| {
                if reservation {
                    pair.explicit(id, b"new")
                } else {
                    pair.request(b"new")
                }
            };
            let op = prepare(SECOND)?;
            assert!(op.staging.is_none());
            let second = op.id.as_str();
            pair.step(second, b"new", Goal::Stage)?;
            pair.step(second, b"new", Goal::Verify)?;
            let stage = pair.root.join(format!("{second}.stage"));
            let changed = if boundary == Boundary::BeforeInstall {
                &stage
            } else {
                &pair.target
            };
            let result = Profile::open(&pair.root)?.advance(
                7,
                second,
                Goal::Commit,
                SystemTime::now(),
                || pair.source(b"new"),
                |at| {
                    if at == boundary {
                        assert_eq!(fs::read(changed)?, b"new");
                        fs::write(changed, b"bad")?;
                    }
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(pair.target.try_exists()?, boundary == Boundary::Installed);
            assert_eq!(fs::read(changed)?, b"bad");
            if replace {
                assert_eq!(
                    fs::read(pair.root.join(format!("{second}.previous")))?,
                    b"old"
                );
            }
            let op = Profile::open(&pair.root)?.operation(7, second)?;
            assert!(matches!(op.outcome, Outcome::Ambiguous(_)));
            assert!(op.claimed());
            let error = prepare(THIRD).unwrap_err();
            if reservation {
                assert_eq!(
                    error.to_string(),
                    format!("File already reserved. Inspect request {second} before retrying.")
                );
                assert!(Profile::open(&pair.root)?.operation(7, THIRD).is_err());
                assert!(!pair.target.try_exists()?);
                assert_eq!(fs::read(&stage)?, b"bad");
            } else {
                let error = error.downcast::<Unattended>().unwrap();
                assert!(error.cause.get_ref().unwrap().is::<Stale>());
            }
        }
    }
    Ok(())
}

#[test]
fn late_changes_never_publish_a_substitute_or_overwrite_an_occupant() -> io::Result<()> {
    for swap in [false, true] {
        let pair = Pair::new(false)?;
        let (first, scratch) = pair.prepare(b"abc")?;
        pair.step(&first, b"abc", Goal::Stage)?;
        pair.step(&first, b"abc", Goal::Verify)?;
        let stage = scratch.join(format!("{first}.stage"));
        let saved = scratch.join("saved");
        let result = Profile::open(&pair.root)?.advance(
            7,
            &first,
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
fn nested_install_requires_the_original_parent_even_with_private_staging() -> io::Result<()> {
    for (replace, inside) in [(false, false), (true, false), (false, true), (true, true)] {
        let pair = Pair::new(true)?;
        if replace {
            let (first, _) = pair.prepare(b"old")?;
            for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
                pair.step(&first, b"old", goal)?;
            }
        }
        let (id, scratch) = pair.prepare(b"new")?;
        let request = id.as_str();
        pair.step(request, b"new", Goal::Stage)?;
        pair.step(request, b"new", Goal::Verify)?;
        let stage = scratch.join(format!("{request}.stage"));
        let backup = scratch.join(format!("{request}.previous"));
        let inode = stage.metadata()?.ino();
        let parent = pair.local.join("Extras");
        let away = if inside {
            pair.local.join("Other")
        } else {
            pair.local.with_file_name("away")
        };
        let result = Profile::open(&pair.root)?.advance(
            7,
            request,
            Goal::Commit,
            SystemTime::now(),
            || pair.source(b"new"),
            |at| {
                if at == Boundary::BeforeInstall {
                    fs::rename(&parent, &away)?;
                    fs::create_dir(&parent)?;
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read_dir(&away)?.count(), 0);
        assert_eq!(fs::read_dir(&parent)?.count(), 0);
        assert!(pair.step(request, b"new", Goal::Commit).is_err());
        let op = Profile::open(&pair.root)?.operation(7, request)?;
        assert!(matches!(op.outcome, Outcome::Ambiguous(_)));
        assert!(op.claimed());
        assert_eq!(fs::read(&stage)?, b"new");
        assert_eq!(stage.metadata()?.ino(), inode);
        if replace {
            assert_eq!(fs::read(&backup)?, b"old");
        }
        fs::remove_dir(&parent)?;
        fs::rename(&away, &parent)?;
        assert!(matches!(
            pair.step(request, b"new", Goal::Commit)?,
            Outcome::Recovered(_)
        ));
        assert_eq!(pair.target.metadata()?.ino(), inode);
        assert_eq!(fs::read(&pair.target)?, b"new");
        if replace {
            assert_eq!(fs::read(backup)?, b"old");
        }
    }
    Ok(())
}

#[test]
fn replacement_keeps_backup_on_destination_through_recovery_and_rollback() -> io::Result<()> {
    let pair = Pair::new(true)?;
    let (first, scratch) = pair.prepare(b"old")?;
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        pair.step(&first, b"old", goal)?;
    }
    let original = fs::metadata(&pair.target)?.ino();
    for stop in [Boundary::Installed, Boundary::Backup] {
        let (id, next) = pair.prepare(b"new")?;
        assert_eq!(next, scratch);
        let request = id.as_str();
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
            let profile = Profile::open(&pair.root)?;
            profile.plan(&pair.source(b"new")?.catalog, "films")?;
            profile.reads.wait_idle();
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
