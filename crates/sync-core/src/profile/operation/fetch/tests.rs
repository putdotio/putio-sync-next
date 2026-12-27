use super::super::stage::{paired, prepared};
use super::super::{Goal, Outcome, Retry};
use super::{Boundary, Fetch, Source, Started};
use crate::folders::{Catalog, Entry, FileId, Reading};
use crate::planner::{Action, Verified, Version};
use crate::profile::reads::Digest;
use crate::profile::{Profile, Rescan};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

fn start(profile: &mut Profile, catalog: &Catalog, request: &str) -> io::Result<Fetch> {
    let read = || Source::new(catalog.clone(), Default::default());
    let now = SystemTime::now();
    match profile.start_fetch(7, request, now, read, |_| Ok(()))? {
        Started::Fetch(fetch) => Ok(fetch),
        Started::Settled(op) => panic!("nothing to fetch: {:?}", op.outcome),
    }
}

#[test]
fn a_download_runs_on_another_thread_while_the_profile_works() -> io::Result<()> {
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    let read = || Source::new(catalog.clone(), Default::default());
    let fetch = start(&mut profile, &catalog, &request)?;
    let (begun, wait) = mpsc::channel();
    let (go, hold) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        fetch.run(
            || false,
            |_, offset, stage| {
                assert_eq!(offset, 0);
                stage.write_all(b"a")?;
                begun.send(()).map_err(io::Error::other)?;
                hold.recv().map_err(io::Error::other)?;
                stage.write_all(b"bc")
            },
        )
    });
    wait.recv().map_err(io::Error::other)?;

    assert!(!profile.plan(&catalog, "films")?.is_empty());
    let busy = start(&mut profile, &catalog, &request)
        .err()
        .map(|e| e.kind());
    assert_eq!(busy, Some(io::ErrorKind::WouldBlock));
    let cancel = profile.cancel(7, &request, read, |_| Ok(()));
    assert_eq!(cancel.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let saved = profile.operation(7, &request)?;
    assert!(matches!(saved.outcome, Outcome::Allocated(_)));

    go.send(()).map_err(io::Error::other)?;
    let fetched = worker.join().expect("worker");
    let now = SystemTime::now();
    let staged = profile.finish_fetch(fetched, now, |_| Ok(()))?;
    assert!(matches!(staged.outcome, Outcome::Staged(_)));
    profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
    profile.advance(7, &request, Goal::Commit, now, read, |_| Ok(()))?;
    assert_eq!(std::fs::read(base.join("films/fixture.bin"))?, b"abc");
    Ok(())
}

#[test]
fn a_lost_worker_releases_its_download() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog, request) = prepared(b"abc")?;
    let fetch = start(&mut profile, &catalog, &request)?;
    let worker = std::thread::spawn(move || {
        let _ = fetch.run(
            || false,
            |_, _, stage| {
                stage.write_all(b"ab")?;
                panic!("lost");
            },
        );
    });
    assert!(worker.join().is_err());
    let mut offset = None;
    let fetched = start(&mut profile, &catalog, &request)?.run(
        || false,
        |_, saved, stage| {
            offset = Some(saved);
            stage.write_all(b"c")
        },
    );
    let staged = profile.finish_fetch(fetched, SystemTime::now(), |_| Ok(()))?;
    assert_eq!(offset, Some(2));
    assert!(matches!(staged.outcome, Outcome::Staged(_)));
    Ok(())
}

#[test]
fn a_lost_connection_waits_from_the_end_of_the_download() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog, request) = prepared(b"abc")?;
    let fetched = start(&mut profile, &catalog, &request)?.run(
        || false,
        |_, _, stage| {
            stage.write_all(b"a")?;
            Err(Retry::stream_error(io::ErrorKind::ConnectionReset.into()))
        },
    );
    let end = SystemTime::now() + std::time::Duration::from_secs(3600);
    assert!(profile.finish_fetch(fetched, end, |_| Ok(())).is_err());
    let retry = profile.operation(7, &request)?.retry.expect("a retry");
    assert_eq!(retry.attempts, 1);
    assert!(retry.after > end);
    Ok(())
}

#[test]
fn a_late_result_never_revives_a_cancelled_download() -> io::Result<()> {
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    let fetched = start(&mut profile, &catalog, &request)?
        .run(|| false, |_, _, stage| stage.write_all(b"abc"));
    let mut cancelled = profile.operation(7, &request)?;
    cancelled.outcome = Outcome::Cancelled;
    cancelled.unpublished = None;
    profile.journal.save(&cancelled, |_| Ok(()))?;
    let result = profile.finish_fetch(fetched, SystemTime::now(), |_| Ok(()));
    assert!(result.is_err());
    assert_eq!(profile.operation(7, &request)?, cancelled);
    assert!(!base.join("films/fixture.bin").try_exists()?);
    Ok(())
}

#[test]
fn a_worker_keeps_the_profile_locked_until_it_ends() -> io::Result<()> {
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    let root = base.join("profile");
    let fetch = start(&mut profile, &catalog, &request)?;
    drop(profile);
    assert!(Profile::open(&root).is_err());
    let fetched = fetch.run(|| false, |_, _, stage| stage.write_all(b"abc"));
    assert!(Profile::open(&root).is_err());
    drop(fetched);
    Profile::open(&root)?;
    Ok(())
}

#[test]
fn a_running_download_is_neither_resumed_nor_scanned_again() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog) = paired(b"abc")?;
    let read = || Source::new(catalog.clone(), Default::default());
    let now = SystemTime::now();
    let revision = profile.current()?.0;
    let scan = || Rescan {
        account: 7,
        revision,
        pair: "films",
        now,
    };
    let cut = |_: &_, _, stage: &mut super::Stage<'_>| {
        stage.write_all(b"a")?;
        Err(io::ErrorKind::Interrupted.into())
    };
    assert!(profile.rescan_with(scan(), read, cut, |_| Ok(())).is_err());
    let interrupted = profile.interrupted_streams(7)?;
    let [request] = interrupted.as_slice() else {
        panic!("one interrupted download, not {interrupted:?}");
    };
    let started = profile.start_fetch(7, request, now, read, |_| Ok(()))?;
    assert!(matches!(started, Started::Fetch(_)));
    assert!(profile.interrupted_streams(7)?.is_empty());
    let again = profile.rescan_with(scan(), read, |_, _, _| panic!("twice"), |_| Ok(()))?;
    assert!(again.is_none());
    drop(started);
    assert_eq!(profile.interrupted_streams(7)?, interrupted);
    Ok(())
}

fn listed(id: u64, name: &str, bytes: &[u8]) -> Entry {
    Entry {
        id: FileId::new(id),
        parent: FileId::ROOT,
        name: name.into(),
        directory: false,
        version: Some(Version::of(bytes)),
    }
}

fn publish(
    profile: &mut Profile,
    catalog: &Catalog,
    request: &str,
    bytes: &[u8],
) -> io::Result<()> {
    let read = || Source::new(catalog.clone(), Default::default());
    let now = SystemTime::now();
    let fetched =
        start(profile, catalog, request)?.run(|| false, |_, _, stage| stage.write_all(bytes));
    profile.finish_fetch(fetched, now, |_| Ok(()))?;
    profile.advance(7, request, Goal::Verify, now, read, |_| Ok(()))?;
    profile.advance(7, request, Goal::Commit, now, read, |_| Ok(()))?;
    Ok(())
}

fn settled(profile: &Profile, catalog: &Catalog) -> io::Result<Option<Action>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let action = profile.plan(catalog, "films")?.first().map(|i| i.action);
        if action != Some(Action::Checking) {
            return Ok(action);
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_downloaded_file_is_read_again_only_after_an_edit() -> io::Result<()> {
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    assert!(profile.plan(&catalog, "films")?.is_empty());
    drop(profile);
    let profile = Profile::open(&base.join("profile"))?;
    assert!(profile.plan(&catalog, "films")?.is_empty());

    let file = base.join("films/fixture.bin");
    let action =
        || -> io::Result<_> { Ok(profile.plan(&catalog, "films")?.first().map(|i| i.action)) };
    std::fs::write(&file, b"xyz")?;
    assert_eq!(action()?, Some(Action::Checking));
    assert_eq!(settled(&profile, &catalog)?, Some(Action::Conflict));
    std::fs::write(&file, b"abc")?;
    assert_eq!(settled(&profile, &catalog)?, None);
    std::fs::write(&file, b"longer")?;
    assert_eq!(action()?, Some(Action::Conflict));

    let mut newer = catalog.clone();
    newer.verify_bytes(42, b"longer")?;
    assert_eq!(settled(&profile, &newer)?, None);
    Ok(())
}

#[test]
fn a_staged_file_that_changed_after_the_worker_read_it_is_refused() -> io::Result<()> {
    for early in [true, false] {
        let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
        let read = || Source::new(catalog.clone(), Default::default());
        let now = SystemTime::now();
        let stage = base.join(format!("profile/{request}.stage"));
        let edit = || std::fs::write(&stage, b"xyz");
        let bytes = |_: &_, _, stage: &mut super::Stage<'_>| stage.write_all(b"abc");
        let fetched = start(&mut profile, &catalog, &request)?.run(|| false, bytes);
        if early {
            edit()?;
            assert!(profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        } else {
            profile.finish_fetch(fetched, now, |_| Ok(()))?;
            profile.advance(7, &request, Goal::Verify, now, read, |_| Ok(()))?;
            edit()?;
            let commit = profile.advance(7, &request, Goal::Commit, now, read, |_| Ok(()));
            assert!(commit.is_err());
        }
        assert!(!base.join("films/fixture.bin").try_exists()?);
        assert_eq!(std::fs::read(&stage)?, b"xyz");
    }
    Ok(())
}

/// A program that maps a file into memory can change its bytes before its times change.
fn hide_edit(profile: &Profile, file: &std::path::Path, old: &[u8], new: &[u8]) -> io::Result<()> {
    std::fs::write(file, new)?;
    let mut hidden = Reading::of(&mut std::fs::File::open(file)?, || false)?.expect("a reading");
    hidden.content = Verified::of(old);
    profile.seen.learn(hidden);
    save_reading(profile, file, hidden)
}

fn save_reading(profile: &Profile, file: &std::path::Path, reading: Reading) -> io::Result<()> {
    let scopes = profile.bindings.scopes()?;
    profile.journal.digests().save(&[Digest {
        scope: scopes.into_iter().next().expect("a folder"),
        inode: file.metadata()?.ino(),
        stamp: reading.stamp,
        content: reading.content,
    }])
}

const NEXT: &str = "fedcba9876543210fedcba9876543210";

#[test]
fn the_old_file_is_read_again_before_it_is_replaced() -> io::Result<()> {
    let (_dir, base, mut profile, mut catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    catalog.verify_bytes(42, b"next")?;
    let next = || Source::new(catalog.clone(), [(42, b"next".to_vec())].into());
    let now = SystemTime::now();
    let replacement = profile
        .request_download(&next()?, "films", 42, |_| Ok(()))?
        .expect("a request");
    for goal in [Goal::Stage, Goal::Verify] {
        profile.advance(7, &replacement, goal, now, next, |_| Ok(()))?;
    }
    let file = base.join("films/fixture.bin");
    hide_edit(&profile, &file, b"abc", b"xyz")?;
    let mut backups = 0;
    let result = profile.advance(7, &replacement, Goal::Commit, now, next, |boundary| {
        backups += usize::from(boundary == Boundary::BeforeBackup);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(backups, 1);
    assert_eq!(std::fs::read(&file)?, b"xyz");
    Ok(())
}

#[test]
fn a_renamed_file_is_read_again_before_it_moves() -> io::Result<()> {
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    let renamed = Catalog::new(7, [listed(42, "renamed.bin", b"abc")])?;
    let renamed = renamed.with_complete_trees(&[FileId::ROOT])?;
    let next = || Source::new(renamed.clone(), Default::default());
    let (revision, now) = (profile.current()?.0, SystemTime::now());
    profile.prepare_local(&next()?, revision, "films", 42, NEXT, |_| Ok(()))?;
    for goal in [Goal::Stage, Goal::Verify] {
        profile.advance(7, NEXT, goal, now, next, |_| Ok(()))?;
    }
    let file = base.join("films/fixture.bin");
    hide_edit(&profile, &file, b"abc", b"xyz")?;
    let mut claims = 0;
    let result = profile.advance(7, NEXT, Goal::Commit, now, next, |boundary| {
        claims += usize::from(boundary == Boundary::Ambiguous);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(claims, 1);
    assert_eq!(std::fs::read(&file)?, b"xyz");
    assert!(!base.join("films/renamed.bin").try_exists()?);
    Ok(())
}

#[test]
fn an_automatic_rename_leaves_an_edit_hidden_by_a_cached_digest_in_place() -> io::Result<()> {
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    let renamed = Catalog::new(7, [listed(42, "renamed.bin", b"abc")])?;
    let renamed = renamed.with_complete_trees(&[FileId::ROOT])?;
    let read = || Source::new(renamed.clone(), Default::default());
    let file = base.join("films/fixture.bin");
    hide_edit(&profile, &file, b"abc", b"xyz")?;

    let source = read()?;
    let attempts = profile.reads.attempts();
    let first = profile.survey(7, "films", &source, read, |_| Ok(()))?;
    profile.reads.wait_idle();
    let survey = profile.survey(7, "films", &source, read, |_| Ok(()))?;
    let target = base.join("films/renamed.bin");
    assert!(!target.try_exists()?);
    assert_eq!(std::fs::read(&file)?, b"xyz");
    assert!(first.checking && first.next.is_empty());
    assert!(!survey.checking && !survey.again);
    assert!(survey.next.is_empty());
    assert!(
        survey.kept.iter().any(|item| {
            item.remote == Some(42) && item.reason == crate::folders::Reason::Edited
        })
    );
    profile.reads.wait_idle();
    assert_eq!(profile.reads.attempts(), attempts + 1);
    Ok(())
}

#[test]
fn an_unreadable_move_waits_even_with_a_saved_digest() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    let file = base.join("films/fixture.bin");
    let mut open = std::fs::File::open(&file)?;
    open.set_permissions(PermissionsExt::from_mode(0o000))?;
    if std::fs::File::open(&file).is_ok() {
        return Ok(());
    }
    let saved = Reading::of(&mut open, || false)?.expect("a reading");
    save_reading(&profile, &file, saved)?;
    let renamed = Catalog::new(7, [listed(42, "renamed.bin", b"abc")])?;
    let renamed = renamed.with_complete_trees(&[FileId::ROOT])?;
    let read = || Source::new(renamed.clone(), Default::default());
    let source = read()?;
    let first = profile.survey(7, "films", &source, read, |_| Ok(()))?;
    assert!(first.checking);
    profile.reads.wait_idle();
    let next = profile.survey(7, "films", &source, read, |_| Ok(()))?;
    assert!(!next.checking && next.next.is_empty());
    assert!(
        next.kept
            .iter()
            .any(|item| item.reason == crate::folders::Reason::Unreadable)
    );
    assert!(file.exists());
    assert!(!base.join("films/renamed.bin").exists());
    Ok(())
}

#[test]
fn a_downloaded_file_that_could_not_be_read_is_tried_again() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    let file = base.join("films/fixture.bin");
    let access = |mode| std::fs::set_permissions(&file, PermissionsExt::from_mode(mode));
    access(0o000)?;
    if std::fs::File::open(&file).is_ok() {
        return Ok(());
    }
    let action =
        || -> io::Result<_> { Ok(profile.plan(&catalog, "films")?.first().map(|i| i.action)) };
    assert_eq!(action()?, Some(Action::Checking));
    profile.reads.wait_idle();
    let attempts = profile.reads.attempts();
    for retries in 1..=2 {
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(action()?, Some(Action::Conflict));
        profile.reads.wait_idle();
        assert_eq!(profile.reads.attempts(), attempts + retries);
    }
    let (start, attempts) = (Instant::now(), profile.reads.attempts());
    for _ in 0..20 {
        action()?;
        profile.reads.wait_idle();
    }
    let most = start.elapsed().as_millis() / 200 + 1;
    assert!(((profile.reads.attempts() - attempts) as u128) <= most);

    let both = Catalog::new(
        7,
        [listed(42, "fixture.bin", b"abc"), listed(43, "b", b"two")],
    )?;
    let both = both.with_complete_trees(&[FileId::ROOT])?;
    let source = || Source::new(both.clone(), [(43, b"two".to_vec())].into());
    let now = SystemTime::now();
    let next = profile
        .request_download(&source()?, "films", 43, |_| Ok(()))?
        .expect("a request");
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        std::thread::sleep(Duration::from_millis(250));
        profile.advance(7, &next, goal, now, source, |_| Ok(()))?;
    }

    access(0o600)?;
    assert_eq!(settled(&profile, &both)?, None);
    Ok(())
}

#[test]
fn a_file_published_right_after_it_was_written_is_not_read_again() -> io::Result<()> {
    let (_dir, _base, mut profile, catalog, request) = prepared(b"abc")?;
    let source = || Source::new(catalog.clone(), [(42, b"abc".to_vec())].into());
    let now = SystemTime::now();
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        profile.advance(7, &request, goal, now, source, |_| Ok(()))?;
    }
    assert!(profile.plan(&catalog, "films")?.is_empty());
    Ok(())
}

#[test]
fn an_unread_file_waits_when_put_io_renames_or_removes_it() -> io::Result<()> {
    use crate::planner::Side;
    let named = |name: Option<&str>| {
        let entry = name.map(|name| listed(42, name, b"abc"));
        Catalog::new(7, entry)?.with_complete_trees(&[FileId::ROOT])
    };
    let (_dir, base, mut profile, catalog, request) = prepared(b"abc")?;
    publish(&mut profile, &catalog, &request, b"abc")?;
    profile.stop(true)?;
    std::fs::write(base.join("films/fixture.bin"), b"abc")?;
    let changes = [
        (named(Some("renamed.bin"))?, Action::RenameLocal),
        (named(None)?, Action::ReviewMissing(Side::Remote)),
    ];
    for (changed, _) in &changes {
        let plan = profile.plan(changed, "films")?;
        assert_eq!(plan[0].action, Action::Checking);
    }
    profile.stop(false)?;
    for (changed, action) in &changes {
        assert_eq!(settled(&profile, changed)?, Some(*action));
    }
    Ok(())
}
