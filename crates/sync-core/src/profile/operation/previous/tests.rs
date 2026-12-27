use super::super::Boundary;
use super::super::removals::Next;
use super::super::removals::tests::{Pair, listing};
use super::*;
use crate::profile::Goal;
use std::cell::Cell;
use std::fs;
use std::io::Seek;
use std::os::unix::fs::MetadataExt;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

const OLD: &[u8] = b"old";
const SECOND: Duration = Duration::from_secs(1);
/// Only a hang takes this long, also on a slow machine.
const HANG: Duration = Duration::from_secs(60);
const DAYS_30: Duration = Duration::from_secs(2_592_000);

/// An automatic update that finished, its request, the version that it replaced and when the
/// first pass saw that version.
fn updated(apart: bool) -> io::Result<(Pair, String, PathBuf, SystemTime)> {
    let (mut pair, request) = Pair::updated_in(apart, OLD, b"new")?;
    let fetched = pair.fetch_apart(&request, b"new")?;
    pair.publish(fetched)?;
    let op = pair.profile.operation(7, &request)?;
    let folder = match &op.staging {
        Some(staging) => pair.local.join(staging.name()),
        None => pair.private(""),
    };
    assert_eq!(op.staging.is_some(), apart);
    let copy = folder.join(op.backup());
    assert_eq!(fs::read(&copy)?, OLD);
    assert_eq!(op.replaced_at, None);
    let at = SystemTime::now();
    pass(&mut pair.profile, at)?;
    assert_eq!(pair.profile.operation(7, &request)?.replaced_at, Some(at));
    pair.profile.cleaning.last = None;
    Ok((pair, request, copy, at))
}

/// Holds a reader after its first bytes and before the end of the file.
pub(super) struct Gate {
    begun: Sender<()>,
    go: Receiver<()>,
}

pub(super) fn held(
    gate: Option<Gate>,
    file: File,
    stopped: impl Fn() -> bool,
) -> impl Fn() -> bool {
    let gate = Cell::new(gate);
    move || {
        // The copy of the file shares its position with the reader.
        if (&file).stream_position().is_ok_and(|at| at > 0)
            && let Some(gate) = gate.take()
        {
            let _ = gate.begun.send(());
            let _ = gate.go.recv();
        }
        stopped()
    }
}

fn edited(profile: &Profile) -> Vec<EditedVersion> {
    assert_eq!(profile.edited_versions(8).count(), 0);
    profile.edited_versions(7).collect()
}

/// Work like the daemon until the pass ends.
fn pass(profile: &mut Profile, now: SystemTime) -> io::Result<()> {
    let deadline = Instant::now() + HANG;
    while profile.clean_previous(now)? {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Start a pass and wait until its worker has read the file.
fn read(profile: &mut Profile, now: SystemTime) -> io::Result<()> {
    assert!(profile.clean_previous(now)?);
    let deadline = Instant::now() + HANG;
    let worker = profile.cleaning.worker.as_ref().expect("a worker");
    while !worker.thread.is_finished() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[test]
fn finished_copies_recheck_legacy_and_untrustworthy_times() -> io::Result<()> {
    let (mut pair, request, copy, at) = updated(false)?;
    let scope = format!("{request}.previous");
    let inode = copy.metadata()?.ino();
    let digests = pair.profile.journal.digests();
    digests.forget(scope.as_bytes(), &[inode])?;
    read(&mut pair.profile, at + DAY)?;
    pass(&mut pair.profile, at + DAY)?;
    assert!(digests.one(scope.as_bytes(), inode)?.is_some());
    let file = File::options().write(true).open(&copy)?;
    for uncertain in [UNIX_EPOCH, SystemTime::now() + DAY] {
        file.set_modified(uncertain)?;
        read(&mut pair.profile, at + 2 * DAY)?;
        pass(&mut pair.profile, at + 2 * DAY)?;
        read(&mut pair.profile, at + 3 * DAY)?;
        pass(&mut pair.profile, at + 3 * DAY)?;
        assert_eq!(edited(&pair.profile), []);
    }
    Ok(())
}

#[test]
fn finished_copies_verify_changes_once_and_read_again_at_expiry() -> io::Result<()> {
    for recovered in [false, true] {
        let (mut pair, request) = if recovered {
            let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
            pair.survey()?;
            (pair, request)
        } else {
            let (mut pair, request) = Pair::updated_in(false, OLD, b"new")?;
            let fetched = pair.fetch_apart(&request, b"new")?;
            pair.publish(fetched)?;
            (pair, request)
        };
        let copy = pair.private(&format!("{request}.previous"));
        let at = SystemTime::now();
        fs::write(&copy, b"own")?;
        let reads = crate::folders::READS.get();
        pass(&mut pair.profile, at)?;
        assert_eq!(crate::folders::READS.get(), reads);
        assert_eq!(edited(&pair.profile).len(), 1);
        fs::write(&copy, OLD)?;
        pass(&mut pair.profile, at + DAY)?;
        assert_eq!(edited(&pair.profile), []);
        pair.configure("")?;
        let mut pair = pair.reopen()?;
        assert!(!pair.profile.clean_previous(at + 2 * DAY)?);
        fs::write(&copy, OLD)?;
        read(&mut pair.profile, at + 3 * DAY)?;
        pass(&mut pair.profile, at + 3 * DAY)?;
        assert_eq!(edited(&pair.profile), []);
        assert!(!pair.profile.clean_previous(at + 4 * DAY)?);
        read(&mut pair.profile, at + DAY + DAYS_30)?;
        assert!(copy.exists());
        pass(&mut pair.profile, at + DAY + DAYS_30)?;
        assert!(!copy.exists());
    }
    Ok(())
}

#[test]
fn finished_copies_do_not_save_a_later_stat_as_verified() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(false)?;
    fs::write(&copy, OLD)?;
    read(&mut pair.profile, at + DAY)?;
    fs::write(&copy, b"own")?;
    pass(&mut pair.profile, at + DAY)?;
    let mut pair = pair.reopen()?;
    pass(&mut pair.profile, at + DAY)?;
    assert_eq!(edited(&pair.profile).len(), 1);
    assert_eq!(fs::read(&copy)?, b"own");
    Ok(())
}

#[test]
fn retained_reports_stop_when_another_entry_takes_the_name() -> io::Result<()> {
    for link in [false, true] {
        let (mut pair, _, copy, at) = updated(false)?;
        fs::write(&copy, b"edited")?;
        pass(&mut pair.profile, at + DAY)?;
        assert_eq!(edited(&pair.profile).len(), 1);
        let saved = pair.local.join("saved");
        fs::rename(&copy, &saved)?;
        if link {
            std::os::unix::fs::symlink(&saved, &copy)?;
        } else {
            fs::write(&copy, b"edited")?;
        }
        assert_eq!(edited(&pair.profile), []);
        pass(&mut pair.profile, at + DAYS_30)?;
        assert_eq!(edited(&pair.profile).len(), usize::from(!link));
        assert_eq!(fs::read(&saved)?, b"edited");
        assert_eq!(fs::read(&copy)?, b"edited");
    }
    Ok(())
}

#[test]
fn retained_checks_do_not_restart_on_every_survey() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let copy = pair.private(&format!("{request}.previous"));
    let now = SystemTime::now();
    pass(&mut pair.profile, now)?;
    fs::write(pair.local.join("a"), b"mine")?;
    pair.survey()?;
    fs::write(&copy, b"first edit")?;
    pass(&mut pair.profile, now)?;
    assert_eq!(edited(&pair.profile).len(), 1);
    fs::write(&copy, OLD)?;
    pair.survey()?;
    assert!(!pair.profile.clean_previous(now)?);
    pass(&mut pair.profile, now + DAY)?;
    assert_eq!(edited(&pair.profile), []);
    Ok(())
}

#[test]
fn retained_same_size_edit_after_recovery_is_visible_before_expiry() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    pair.survey()?;
    let op = pair.profile.operation(7, &request)?;
    assert!(matches!(op.outcome, Outcome::Recovered(_)));
    let copy = pair.private(&op.backup());
    let at = SystemTime::now();
    pass(&mut pair.profile, at)?;
    assert_eq!(edited(&pair.profile), []);
    fs::write(&copy, b"own")?;
    for _ in 0..2 {
        pass(&mut pair.profile, at + DAY)?;
        assert_eq!(edited(&pair.profile).len(), 1);
        assert_eq!(fs::read(&copy)?, b"own");
        pair = pair.reopen()?;
    }
    Ok(())
}

#[test]
fn retained_after_both_versions_changed_and_the_pair_left() -> io::Result<()> {
    let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
    let copy = pair.private(&format!("{request}.previous"));
    fs::write(&copy, b"own")?;
    fs::write(pair.local.join("a"), b"mine")?;
    pair.configure("")?;
    pair.profile.drop_orphans(7)?;
    for _ in 0..2 {
        pass(&mut pair.profile, SystemTime::now())?;
        assert_eq!(edited(&pair.profile)[0].copy, copy);
        assert_eq!(edited(&pair.profile)[0].pair, None);
        assert_eq!(fs::read(&copy)?, b"own");
        assert_eq!(fs::read(pair.local.join("a"))?, b"mine");
        pair = pair.reopen()?;
    }
    Ok(())
}

#[test]
fn retained_after_a_late_edit_of_either_private_file() -> io::Result<()> {
    for stage in [false, true] {
        let (mut pair, request) = Pair::interrupted(true, Boundary::Installed)?;
        let file = pair.local.join("a");
        let previous = pair.private(&format!("{request}.previous"));
        let copy = if stage {
            fs::write(&previous, b"mine")?;
            pair.configure(&format!("{}exclude = ['a']\n", pair.films()))?;
            previous.with_extension("stage")
        } else {
            fs::write(&file, b"mine")?;
            previous
        };
        pair.survey()?;
        assert_eq!(
            pair.profile.operation(7, &request)?.outcome,
            Outcome::Dropped
        );
        let original = fs::read(&copy)?;
        let now = SystemTime::now();
        pass(&mut pair.profile, now)?;
        assert_eq!(edited(&pair.profile), []);
        assert_eq!(original.len(), 3);
        fs::write(&copy, b"own")?;
        for _ in 0..2 {
            let reads = crate::folders::READS.get();
            pass(&mut pair.profile, now + DAY)?;
            assert_eq!(crate::folders::READS.get(), reads);
            assert_eq!(edited(&pair.profile)[0].copy, copy);
            assert_eq!(edited(&pair.profile)[0].staged, stage);
            assert_eq!(fs::read(&file)?, b"mine");
            fs::write(&copy, &original)?;
            pass(&mut pair.profile, now + 2 * DAYS_30)?;
            assert_eq!(edited(&pair.profile), []);
            assert_eq!(fs::read(&copy)?, original);
            fs::write(&copy, b"own")?;
            pair = pair.reopen()?;
        }
    }
    Ok(())
}

#[test]
fn retained_on_the_original_drive_after_name_reuse() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(true)?;
    fs::write(&copy, b"longer")?;
    pair.configure("")?;
    let other = pair.local.with_file_name("other");
    fs::create_dir(&other)?;
    pair.configure(
        &pair
            .films()
            .replace(pair.local.to_str().unwrap(), other.to_str().unwrap()),
    )?;
    let mut pair = pair.reopen()?;
    pass(&mut pair.profile, at + DAY)?;
    assert_eq!(edited(&pair.profile)[0].copy, copy);
    assert_eq!(edited(&pair.profile)[0].pair, None);
    let away = pair.local.with_file_name("away");
    fs::rename(&pair.local, away)?;
    fs::create_dir_all(copy.parent().unwrap())?;
    fs::write(copy, b"substitute")?;
    assert_eq!(edited(&pair.profile), []);
    Ok(())
}

#[test]
fn a_replaced_version_is_deleted_after_30_days() -> io::Result<()> {
    for apart in [false, true] {
        let (mut pair, _, copy, at) = updated(apart)?;
        let open = File::open(&copy)?;
        for now in [at - DAYS_30, at, at + 29 * DAY, at + DAYS_30 - SECOND] {
            pair.profile.cleaning.last = None;
            pass(&mut pair.profile, now)?;
            assert!(pair.profile.cleaning.last == Some(now));
            assert_eq!(fs::read(&copy)?, OLD);
        }
        let mut pair = pair.reopen()?;
        let reads = crate::folders::READS.get();
        pass(&mut pair.profile, at + DAYS_30)?;
        assert_eq!(crate::folders::READS.get(), reads);
        assert!(!copy.try_exists()?);
        assert_eq!(open.metadata()?.nlink(), 0);
        assert_eq!(fs::read(pair.local.join("a"))?, b"new");
        assert_eq!(pair.profile.journal.previous(), [""; 0]);
        let mut pair = pair.reopen()?;
        pass(&mut pair.profile, at + DAYS_30)?;
        assert_eq!(pair.survey()?, []);
        assert_eq!(edited(&pair.profile), []);
    }
    Ok(())
}

#[test]
fn a_replaced_version_is_deleted_on_time_after_the_file_got_a_new_place() -> io::Result<()> {
    for apart in [false, true] {
        let (mut pair, request, copy, at) = updated(apart)?;
        fs::rename(pair.local.join("a"), pair.local.join("z"))?;
        pair.catalog = listing(&[(2, "z", b"new")])?;
        for _ in 0..2 {
            assert_eq!(pair.survey()?, []);
            pair.profile.reads.wait_idle();
        }
        let moved = pair.profile.latest(7)?.expect("a new place");
        assert_eq!(moved.mapping.local, "z");
        let mut pair = pair.reopen()?;
        let old = pair.profile.operation(7, &request)?;
        assert_eq!(old.replaced_at, Some(at));
        pass(&mut pair.profile, at + DAYS_30 - SECOND)?;
        assert_eq!(fs::read(&copy)?, OLD);
        pair.profile.cleaning.last = None;
        pass(&mut pair.profile, at + DAYS_30)?;
        assert!(!copy.try_exists()?);
        assert_eq!(fs::read(pair.local.join("z"))?, b"new");
        assert_eq!(pair.survey()?, []);
    }
    Ok(())
}

#[test]
fn a_replaced_version_keeps_its_time_when_the_file_is_deleted_and_restored() -> io::Result<()> {
    for apart in [false, true] {
        for restored in [false, true] {
            let (pair, request, copy, at) = updated(apart)?;
            let mut pair = pair.reopen()?;
            let id = pair.profile.operation(7, &request)?.mapping.id;
            fs::remove_file(pair.local.join("a"))?;
            assert_eq!(pair.survey()?, []);
            let removed = pair.profile.latest(7)?.expect("a removal");
            assert!(matches!(removed.outcome, Outcome::Removed(_)));
            assert_eq!(removed.replaced_at, None);
            if restored {
                pair.profile.restore(&pair.catalog, "films", id)?;
                assert_eq!(pair.survey()?, [Next::Download(id)]);
                let request = pair.request(id)?;
                pair.complete(&request, b"new")?;
            }
            let old = pair.profile.operation(7, &request)?;
            assert_eq!(old.replaced_at, Some(at));
            let mut pair = pair.reopen()?;
            pass(&mut pair.profile, at + DAYS_30 - SECOND)?;
            assert_eq!(fs::read(&copy)?, OLD);
            pair.profile.cleaning.last = None;
            pass(&mut pair.profile, at + DAYS_30)?;
            assert!(!copy.try_exists()?);
            assert_eq!(pair.local.join("a").try_exists()?, restored);
            assert_eq!(pair.survey()?, []);
        }
    }
    Ok(())
}

/// The file moves to a new ID on put.io, or another file gets its name. The replaced version keeps
/// its own time.
#[test]
fn a_replaced_version_keeps_its_time_when_the_file_gets_a_new_id() -> io::Result<()> {
    for apart in [false, true] {
        for (overtaken, edit) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut pair, request, copy, at) = updated(apart)?;
            pair = pair.reopen()?;
            let id = pair.profile.operation(7, &request)?.mapping.id;
            let next: (u64, &str, &[u8]) = (50, "a", b"new");
            if overtaken {
                pair.catalog = listing(&[(id, "a", b"new"), next])?;
                let [Next::Download(50)] = pair.survey()?[..] else {
                    panic!("no second file");
                };
                let second = pair.request(50)?;
                pair.complete(&second, b"new")?;
            }
            pair.catalog = listing(&[next])?;
            assert_eq!(pair.survey()?, []);
            let old = pair.profile.operation(7, &request)?;
            assert_eq!((old.replaced_at, old.overtaken), (Some(at), overtaken));
            let latest = pair.profile.latest(7)?.expect("a request");
            assert_eq!((latest.mapping.id, latest.replaced_at), (50, None));
            if edit {
                fs::write(&copy, b"own")?;
            }
            let mut pair = pair.reopen()?;
            pass(&mut pair.profile, at + DAYS_30 - SECOND)?;
            assert!(copy.try_exists()?);
            pair.profile.cleaning.last = None;
            pass(&mut pair.profile, at + DAYS_30)?;
            assert_eq!(copy.try_exists()?, edit);
            let named = edited(&pair.profile);
            assert_eq!(named.len(), usize::from(edit));
            assert!(named.iter().all(|named| named.copy == copy));
            assert_eq!(fs::read(pair.local.join("a"))?, b"new");
        }
    }
    Ok(())
}

#[test]
fn a_pass_starts_once_a_day() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(false)?;
    let early = at + DAYS_30 - SECOND;
    pass(&mut pair.profile, early)?;
    pass(&mut pair.profile, early + DAY - SECOND)?;
    assert!(copy.try_exists()?);
    pass(&mut pair.profile, early + DAY)?;
    assert!(!copy.try_exists()?);
    Ok(())
}

#[test]
fn an_edited_copy_is_kept_and_named() -> io::Result<()> {
    for apart in [false, true] {
        for bytes in [&b"own"[..], b"longer"] {
            let (mut pair, _, copy, at) = updated(apart)?;
            fs::write(&copy, bytes)?;
            let named = EditedVersion {
                account: 7,
                pair: Some("films".into()),
                staged: false,
                path: "a".into(),
                copy: copy.clone(),
            };
            for day in 0..3 {
                pass(&mut pair.profile, at + DAYS_30 + day * DAY)?;
                assert_eq!(fs::read(&copy)?, bytes);
                assert_eq!(edited(&pair.profile), std::slice::from_ref(&named));
            }
            let mut pair = pair.reopen()?;
            pass(&mut pair.profile, at + 2 * DAYS_30)?;
            assert_eq!(fs::read(&copy)?, bytes);
            assert_eq!(edited(&pair.profile), [named]);
            fs::rename(&copy, pair.local.join("saved"))?;
            assert_eq!(edited(&pair.profile), []);
        }
    }
    Ok(())
}

#[test]
fn an_unchanged_copy_is_no_longer_named_after_a_short_link() -> io::Result<()> {
    for seen in [false, true] {
        let (mut pair, request, copy, at) = updated(false)?;
        if !seen {
            let mut op = pair.profile.operation(7, &request)?;
            op.replaced_at = None;
            pair.profile.journal.annotate(&op)?;
        }
        let link = pair.local.with_file_name("link");
        fs::hard_link(&copy, &link)?;
        pass(&mut pair.profile, at + DAY)?;
        assert_eq!(edited(&pair.profile).len(), 1);
        fs::remove_file(&link)?;
        pass(&mut pair.profile, at + 2 * DAY)?;
        assert_eq!(edited(&pair.profile), []);
        assert_eq!(fs::read(&copy)?, OLD);
    }
    Ok(())
}

#[test]
fn a_substituted_copy_is_kept() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(false)?;
    let original = copy.with_extension("original");
    fs::rename(&copy, &original)?;
    fs::write(&copy, OLD)?;
    pass(&mut pair.profile, at + DAYS_30)?;
    assert_eq!(fs::read(&copy)?, OLD);
    assert_eq!(fs::read(&original)?, OLD);
    assert_eq!(edited(&pair.profile).len(), 1);
    Ok(())
}

#[test]
fn a_change_between_the_read_and_the_delete_keeps_the_copy() -> io::Result<()> {
    for swapped in [false, true] {
        let (mut pair, _, copy, at) = updated(false)?;
        read(&mut pair.profile, at + DAYS_30)?;
        if swapped {
            fs::rename(&copy, copy.with_extension("original"))?;
            fs::write(&copy, OLD)?;
        } else {
            fs::write(&copy, b"own")?;
        }
        let bytes = fs::read(&copy)?;
        pass(&mut pair.profile, at + DAYS_30)?;
        assert_eq!(fs::read(&copy)?, bytes);
        pass(&mut pair.profile, at + DAYS_30 + DAY)?;
        assert_eq!(fs::read(&copy)?, bytes);
        assert_eq!(edited(&pair.profile).len(), 1);
    }
    Ok(())
}

#[test]
fn a_clock_that_jumped_back_during_the_read_keeps_the_copy() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(false)?;
    read(&mut pair.profile, at + DAYS_30)?;
    pass(&mut pair.profile, at - DAY)?;
    assert_eq!(fs::read(&copy)?, OLD);
    Ok(())
}

#[test]
fn a_missing_or_replaced_drive_changes_nothing() -> io::Result<()> {
    for during in [false, true] {
        let (mut pair, _, copy, at) = updated(true)?;
        let away = pair.local.with_file_name("away");
        if during {
            read(&mut pair.profile, at + DAYS_30)?;
        }
        fs::rename(&pair.local, &away)?;
        pass(&mut pair.profile, at + DAYS_30)?;
        let folder = copy.parent().expect("a private folder");
        fs::create_dir_all(folder)?;
        fs::write(&copy, OLD)?;
        pass(&mut pair.profile, at + DAYS_30 + DAY)?;
        assert_eq!(fs::read(&copy)?, OLD);
        assert_eq!(edited(&pair.profile), []);
        fs::remove_dir_all(&pair.local)?;
        fs::rename(&away, &pair.local)?;
        assert_eq!(fs::read(&copy)?, OLD);
        pass(&mut pair.profile, at + DAYS_30 + 2 * DAY)?;
        assert!(!copy.try_exists()?);
    }
    Ok(())
}

#[test]
fn an_interrupted_update_keeps_the_replaced_version() -> io::Result<()> {
    for step in [Boundary::Backup, Boundary::Installed] {
        let (mut pair, request) = Pair::interrupted(true, step)?;
        let copy = pair.private(&format!("{request}.previous"));
        pass(&mut pair.profile, SystemTime::now() + 2 * DAYS_30)?;
        assert_eq!(fs::read(&copy)?, OLD, "{step:?}");
        pair.survey()?;
        let arrived = step == Boundary::Installed;
        let kept: &[u8] = if arrived { b"new" } else { OLD };
        assert_eq!(fs::read(pair.local.join("a"))?, kept, "{step:?}");
        if arrived {
            let mut pair = pair.reopen()?;
            let now = SystemTime::now();
            pass(&mut pair.profile, now)?;
            assert_eq!(fs::read(&copy)?, OLD);
            pass(&mut pair.profile, now + DAYS_30)?;
            assert!(!copy.try_exists()?);
        }
    }
    Ok(())
}

#[test]
fn a_crash_during_the_cleanup_is_harmless() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(false)?;
    assert!(pair.profile.clean_previous(at + DAYS_30)?);
    let mut pair = pair.reopen()?;
    assert_eq!(fs::read(&copy)?, OLD);
    read(&mut pair.profile, at + DAYS_30)?;
    let mut pair = pair.reopen()?;
    assert_eq!(fs::read(&copy)?, OLD);
    fs::remove_file(&copy)?;
    pass(&mut pair.profile, at + DAYS_30)?;
    let mut pair = pair.reopen()?;
    assert_eq!(pair.survey()?, []);
    assert_eq!(fs::read(pair.local.join("a"))?, b"new");
    Ok(())
}

#[test]
fn stop_ends_the_read_and_start_repeats_it() -> io::Result<()> {
    let (mut pair, _, copy, at) = updated(false)?;
    let (begun, reading) = channel();
    let (go, hold) = channel();
    pair.profile.cleaning.gate = Some(Gate { begun, go: hold });
    assert!(pair.profile.clean_previous(at + DAYS_30)?);
    reading.recv_timeout(HANG).expect("a read under way");
    pair.profile.stop(true)?;
    go.send(()).expect("a held reader");
    let worker = pair.profile.cleaning.worker.take().expect("a worker");
    let read = worker.thread.join().expect("a reader");
    let kind = read.as_ref().err().map(io::Error::kind);
    assert_eq!(kind, Some(io::ErrorKind::Interrupted));
    pair.profile
        .finish_previous(worker.request, worker.purpose, read, at + DAYS_30)?;
    assert!(!pair.profile.clean_previous(at + DAYS_30)?);
    assert!(copy.try_exists()?);
    pair.profile.stop(false)?;
    pass(&mut pair.profile, at + DAYS_30)?;
    assert!(!copy.try_exists()?);
    Ok(())
}

#[test]
fn an_explicit_request_keeps_the_replaced_version() -> io::Result<()> {
    let (mut pair, request) = Pair::updated_in(false, OLD, b"new")?;
    let read = || super::super::Source::new(pair.catalog.clone(), Default::default());
    pair.profile.cancel(7, &request, read, |_| Ok(()))?;
    let source = || super::super::Source::new(pair.catalog.clone(), [(2, b"new".to_vec())].into());
    let (revision, now) = (pair.profile.current()?.0, SystemTime::now());
    let explicit = "0123456789abcdef0123456789abcdef";
    let profile = &mut pair.profile;
    profile.prepare_local(&source()?, revision, "films", 2, explicit, |_| Ok(()))?;
    for goal in [Goal::Stage, Goal::Verify, Goal::Commit] {
        profile.advance(7, explicit, goal, now, source, |_| Ok(()))?;
    }
    let op = profile.operation(7, explicit)?;
    pass(profile, now)?;
    assert_eq!(profile.operation(7, explicit)?.replaced_at, None);
    pass(profile, now + 2 * DAYS_30)?;
    assert_eq!(fs::read(pair.private(&op.backup()))?, OLD);
    Ok(())
}

/// Removing or changing a pair ends an update whose files are all in place without a commit.
#[test]
fn an_update_that_ends_with_its_pair_is_cleaned_up_like_any_other() -> io::Result<()> {
    for replaces in [false, true] {
        for then in ["removed", "paused", "two-way"] {
            let case = format!("{replaces} {then}");
            let (mut pair, request) = Pair::interrupted(replaces, Boundary::Installed)?;
            match then {
                "removed" => pair.configure("")?,
                "paused" => {
                    let revision = pair.profile.current()?.0;
                    pair.profile.pause(&pair.catalog, revision, "films", true)?;
                }
                _ => {
                    let films = pair.films().replace("'download'", "'two-way'");
                    pair.configure(&films)?;
                }
            }
            let mut pair = pair.reopen()?;
            pair.profile.drop_orphans(7)?;
            let op = pair.profile.operation(7, &request)?;
            assert!(matches!(op.outcome, Outcome::Recovered(_)), "{case}");
            assert_eq!(op.unpublished, None, "{case}");
            assert_eq!(op.replaced_at, None, "{case}");
            let copy = pair.private(&op.backup());
            let at = SystemTime::now() + DAYS_30;
            pass(&mut pair.profile, at)?;
            let seen = pair.profile.operation(7, &request)?.replaced_at;
            assert_eq!(seen, replaces.then_some(at), "{case}");
            pass(&mut pair.profile, at + 29 * DAY)?;
            assert_eq!(
                fs::read(&copy).ok(),
                replaces.then(|| OLD.to_vec()),
                "{case}"
            );
            pass(&mut pair.profile, at + DAYS_30)?;
            assert!(!copy.try_exists()?, "{case}");
            assert_eq!(fs::read(pair.local.join("a"))?, b"new", "{case}");
        }
    }
    Ok(())
}

#[test]
fn a_paused_or_removed_pair_is_cleaned_up_after_30_days() -> io::Result<()> {
    for apart in [false, true] {
        for removed in [false, true] {
            let case = format!("apart: {apart} removed: {removed}");
            let (mut pair, _, copy, at) = updated(apart)?;
            if removed {
                pair.configure("")?;
            } else {
                let revision = pair.profile.current()?.0;
                pair.profile.pause(&pair.catalog, revision, "films", true)?;
            }
            let away = pair.local.with_file_name("away");
            fs::rename(&pair.local, &away)?;
            fs::create_dir(&pair.local)?;
            pass(&mut pair.profile, at + DAYS_30 - SECOND)?;
            assert_eq!(edited(&pair.profile), [], "{case}");
            fs::remove_dir(&pair.local)?;
            fs::rename(&away, &pair.local)?;
            assert_eq!(fs::read(&copy)?, OLD, "{case}");
            pass(&mut pair.profile, at + DAYS_30 + DAY)?;
            assert!(!copy.try_exists()?, "{case}");
            while pair.profile.clean_stages(7, |_| Ok(()))? {}
            let private = copy.parent().unwrap();
            assert_eq!(private.exists(), !(apart && removed), "{case}");
        }
    }
    Ok(())
}

#[test]
fn a_first_pass_over_many_old_records_takes_short_steps() -> io::Result<()> {
    const VERSIONS: [&[u8]; 10] = [b"1", b"2", b"3", b"4", b"5", b"6", b"7", b"8", b"9", b"10"];
    let (mut pair, mut request) = Pair::updated_in(false, OLD, VERSIONS[0])?;
    let mut requests = Vec::new();
    for (n, version) in VERSIONS.into_iter().enumerate() {
        if n > 0 {
            request = pair.update(version)?;
        }
        let fetched = pair.fetch_apart(&request, version)?;
        pair.publish(fetched)?;
        requests.push(request.clone());
    }
    let mut pair = pair.reopen()?;
    let latest = pair.profile.journal.latest(7)?;
    assert_eq!(latest.as_ref(), requests.last());
    let at = SystemTime::now();
    let mut known = 0;
    let mut more = true;
    while more {
        more = pair.profile.clean_previous(at)?;
        let times = requests.iter().map(|request| {
            let op = pair.profile.operation(7, request)?;
            Ok(usize::from(op.replaced_at == Some(at)))
        });
        let now = times.sum::<io::Result<usize>>()?;
        assert!(now - known <= 4, "{known} {now}");
        known = now;
    }
    assert_eq!(known, VERSIONS.len());
    assert_eq!(pair.profile.journal.latest(7)?, latest);
    let mut pair = pair.reopen()?;
    pass(&mut pair.profile, at + DAYS_30)?;
    assert_eq!(pair.profile.journal.previous(), [""; 0]);
    for request in requests {
        assert!(!pair.private(&format!("{request}.previous")).try_exists()?);
    }
    assert_eq!(fs::read(pair.local.join("a"))?, b"10");
    Ok(())
}
