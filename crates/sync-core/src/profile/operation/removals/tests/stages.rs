use super::super::{REPORTS, Survey};
use super::*;
use crate::profile::{Fetch, Refusal};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

const NEW: &[u8] = b"new bytes";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum State {
    Allocated,
    Staged,
    Verified,
}

const STATES: [State; 3] = [State::Allocated, State::Staged, State::Verified];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Damage {
    Deleted,
    Replaced,
    Extended,
    Edited,
}

impl Damage {
    fn apply(self, stage: &Path) -> io::Result<()> {
        match self {
            Self::Deleted => fs::remove_file(stage),
            Self::Replaced => {
                let other = stage.with_extension("other");
                fs::write(&other, fs::read(stage)?)?;
                fs::rename(other, stage)
            }
            Self::Extended => fs::write(stage, b"new bytes and more"),
            Self::Edited => {
                let bytes = vec![b'x'; fs::read(stage)?.len()];
                fs::write(stage, bytes)
            }
        }
    }
}

impl Pair {
    /// One automatic download that stopped in this state, staged next to the profile or in the
    /// private folder of another volume.
    pub(super) fn stopped(state: State, apart: bool) -> io::Result<(Self, String, PathBuf)> {
        let mut pair = Self::new(&[(2, "a", NEW)])?;
        let (request, stage) = pair.stop_at(state, apart)?;
        Ok((pair, request, stage))
    }

    pub(super) fn stop_at(&mut self, state: State, apart: bool) -> io::Result<(String, PathBuf)> {
        let request = self.request_in(apart)?;
        let stage = self.stop_request(&request, state, SystemTime::now())?;
        Ok((request, stage))
    }

    pub(super) fn request_in(&mut self, apart: bool) -> io::Result<String> {
        OTHER_DEVICE.set(apart);
        let request = self.request(2);
        OTHER_DEVICE.set(false);
        let request = request?;
        let op = self.profile.operation(7, &request)?;
        assert_eq!(op.staging.is_some(), apart);
        Ok(request)
    }

    fn stop_request(
        &mut self,
        request: &str,
        state: State,
        now: SystemTime,
    ) -> io::Result<PathBuf> {
        let read = || Source::new(self.catalog.clone(), Default::default());
        let started = self
            .profile
            .start_fetch(7, request, now, read, |_| Ok(()))?;
        let Started::Fetch(fetch) = started else {
            panic!("nothing to fetch");
        };
        let partial = state == State::Allocated;
        let fetched = fetch.run(
            || false,
            |_, _, stage| {
                stage.write_all(if partial { &NEW[..3] } else { NEW })?;
                match partial {
                    true => Err(io::ErrorKind::Interrupted.into()),
                    false => Ok(()),
                }
            },
        );
        let finished = self.profile.finish_fetch(fetched, now, |_| Ok(()));
        assert_eq!(finished.is_err(), partial);
        if state == State::Verified {
            let profile = &mut self.profile;
            profile.advance(7, request, Goal::Verify, now, read, |_| Ok(()))?;
        }
        let op = self.profile.operation(7, request)?;
        let folder = match &op.staging {
            Some(staging) => self.local.join(staging.name()),
            None => self.local.with_file_name("profile"),
        };
        Ok(folder.join(op.stage()))
    }

    fn attempt(&mut self, next: Next, now: SystemTime) -> io::Result<()> {
        let request = match next {
            Next::Download(id) => self.request(id)?,
            Next::Resume(request) => request,
        };
        let read = || Source::new(self.catalog.clone(), Default::default());
        let profile = &mut self.profile;
        if let Started::Fetch(fetch) = profile.start_fetch(7, &request, now, read, |_| Ok(()))? {
            let write = |_: &Operation, offset: u64, stage: &mut Stage<'_>| {
                stage.write_all(&NEW[usize::try_from(offset).expect("an offset")..])
            };
            let fetched = fetch.run(|| false, write);
            profile.finish_fetch(fetched, now, |_| Ok(()))?;
        }
        for goal in [Goal::Verify, Goal::Commit] {
            profile.advance(7, &request, goal, now, read, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Work like the daemon until nothing is left. Return the errors on the way.
    fn settle(&mut self) -> io::Result<Vec<String>> {
        let mut errors = Vec::new();
        let mut now = SystemTime::now();
        for _ in 0..6 {
            let before = crate::folders::READS.get();
            let next = self.survey()?.pop();
            assert_eq!(crate::folders::READS.get(), before);
            let Some(next) = next else {
                break;
            };
            now += Duration::from_secs(3600);
            errors.extend(self.attempt(next, now).err().map(|error| error.to_string()));
        }
        Ok(errors)
    }

    fn assert_complete(&mut self, case: &str) -> io::Result<()> {
        assert_eq!(self.survey()?, [], "{case}");
        assert_eq!(self.profile.journal.pending_requests().count(), 0, "{case}");
        assert_eq!(fs::read(self.local.join("a"))?, NEW, "{case}");
        let files = fs::read_dir(&self.local)?.map(|entry| Ok(entry?.file_name()));
        let files: Vec<_> = files.collect::<io::Result<_>>()?;
        let visible = |name: &&std::ffi::OsString| !name.to_string_lossy().starts_with('.');
        assert_eq!(files.iter().filter(visible).count(), 1, "{case}: {files:?}");
        Ok(())
    }
}

#[test]
fn a_missing_or_damaged_stage_starts_a_new_download() -> io::Result<()> {
    use Damage::{Deleted, Edited, Extended, Replaced};
    for state in STATES {
        for damage in [Deleted, Replaced, Extended, Edited] {
            for (apart, restart) in [(false, false), (false, true), (true, true)] {
                let case = format!("{state:?} {damage:?} apart: {apart} restart: {restart}");
                let (mut pair, request, stage) = Pair::stopped(state, apart)?;
                damage.apply(&stage)?;
                let left = fs::read(&stage).ok();
                if restart {
                    pair = pair.reopen()?;
                }
                let errors = pair.settle()?;
                assert!(errors.len() < 2, "{case}: {errors:?}");
                assert!(
                    !errors.iter().any(|error| error.contains("operation")),
                    "{case}: {errors:?}"
                );
                pair.assert_complete(&case)?;
                if (state, damage) == (State::Allocated, Edited) {
                    continue;
                }
                let outcome = pair.profile.operation(7, &request)?.outcome;
                assert_eq!(outcome, Outcome::Dropped, "{case}");
                let kept = left.filter(|_| damage == Replaced);
                assert_eq!(fs::read(&stage).ok(), kept, "{case}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_deleted_private_folder_starts_a_new_download() -> io::Result<()> {
    for state in STATES {
        let (pair, _, stage) = Pair::stopped(state, true)?;
        fs::remove_dir_all(stage.parent().expect("a private folder"))?;
        let mut pair = pair.reopen()?;
        assert_eq!(pair.settle()?, [""; 0]);
        pair.assert_complete(&format!("{state:?}"))?;
    }
    Ok(())
}

#[test]
fn a_drive_or_private_folder_out_of_reach_keeps_the_request() -> io::Result<()> {
    for state in STATES {
        let (mut pair, request, stage) = Pair::stopped(state, true)?;
        let folder = stage.parent().expect("a private folder").to_owned();
        let access = |mode| fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
        let away = pair.local.with_file_name("away");
        let scan = pair.profile.poll(&pair.catalog, "films")?;
        let op = pair.profile.operation(7, &request)?;

        fs::rename(&pair.local, &away)?;
        assert!(pair.profile.fits(&op, &scan, &pair.catalog)?, "{state:?}");
        assert!(pair.survey().is_err());
        fs::create_dir(&pair.local)?;
        assert!(pair.profile.stage_fits(&op), "{state:?}");
        assert!(pair.survey().is_err());
        fs::remove_dir(&pair.local)?;
        fs::rename(&away, &pair.local)?;

        access(0o000)?;
        assert!(pair.profile.fits(&op, &scan, &pair.catalog)?, "{state:?}");
        assert!(pair.survey().is_err());
        access(0o700)?;

        assert_eq!(pair.profile.operation(7, &request)?, op);
        let inode = stage.metadata()?.ino();
        assert_eq!(pair.survey()?, [Next::Resume(request)]);
        assert_eq!(pair.settle()?, [""; 0]);
        pair.assert_complete(&format!("{state:?}"))?;
        assert_eq!(pair.local.join("a").metadata()?.ino(), inode);
    }
    Ok(())
}

#[test]
fn errors_of_automatic_downloads_never_advise_an_operation_command() -> io::Result<()> {
    let (mut pair, request, _) = Pair::stopped(State::Verified, false)?;
    let folder = pair.local.clone();
    let access = |mode| fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
    let now = SystemTime::now();
    let read = || Source::new(pair.catalog.clone(), Default::default());
    access(0o500)?;
    let denied = pair
        .profile
        .advance(7, &request, Goal::Commit, now, read, |_| Ok(()));
    let compared = pair.survey();
    access(0o700)?;
    for error in [denied.map(drop), compared.map(drop)] {
        let error = error.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("Restore write access"));
        assert!(!error.to_string().contains("operation"), "{error}");
    }
    Ok(())
}

impl Pair {
    fn survey_until(&mut self, step: Boundary) -> io::Result<()> {
        let source = self.source()?;
        let read = || Source::new(self.catalog.clone(), Default::default());
        let stop = |at| match at == step {
            true => Err(io::Error::other("crash")),
            false => Ok(()),
        };
        self.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        let cleaned = self.profile.clean_stages(7, stop);
        assert_eq!(cleaned.unwrap_err().to_string(), "crash");
        Ok(())
    }

    fn leftovers(&self) -> usize {
        self.profile.journal.all_reclaimable().count()
    }

    fn assert_dropped(&self, request: &str, case: &str) -> io::Result<()> {
        let op = self.profile.operation(7, request)?;
        assert_eq!(op.outcome, Outcome::Dropped, "{case}");
        assert_eq!(op.unpublished, None, "{case}");
        assert_eq!(self.leftovers(), 0, "{case}");
        Ok(())
    }
}

#[test]
fn a_dropped_request_frees_its_space_even_after_a_crash() -> io::Result<()> {
    for state in STATES {
        for apart in [false, true] {
            for step in [
                None,
                Some(Boundary::CleanupPending),
                Some(Boundary::Cleaned),
            ] {
                let case = format!("{state:?} apart: {apart} crash: {step:?}");
                let (mut pair, request, stage) = Pair::stopped(state, apart)?;
                let open = fs::File::open(&stage)?;
                pair.catalog = listing(&[(2, "a", b"newest")])?;
                if let Some(step) = step {
                    pair.survey_until(step)?;
                    let saved = pair.profile.operation(7, &request)?;
                    assert_eq!(saved.outcome, Outcome::Dropped, "{case}");
                    let deleted = step == Boundary::Cleaned;
                    assert_eq!(stage.try_exists()?, !deleted, "{case}");
                    pair = pair.reopen()?;
                    assert_eq!(pair.leftovers(), 1, "{case}");
                }
                assert_eq!(pair.survey()?, [Next::Download(2)], "{case}");
                assert_eq!(open.metadata()?.nlink(), 0, "{case}");
                pair.assert_dropped(&request, &case)?;
                pair.reopen()?.assert_dropped(&request, &case)?;
            }
        }
    }
    Ok(())
}

#[test]
fn a_staged_file_on_a_missing_drive_is_deleted_when_the_drive_returns() -> io::Result<()> {
    let (mut pair, request, stage) = Pair::stopped(State::Verified, true)?;
    pair.catalog = listing(&[(2, "a", b"newest")])?;
    pair.survey_until(Boundary::CleanupPending)?;
    let away = pair.local.with_file_name("away");
    fs::rename(&pair.local, &away)?;
    let mut pair = pair.reopen()?;
    for replaced in [false, true] {
        if replaced {
            fs::create_dir(&pair.local)?;
        }
        assert!(pair.survey().is_err());
        pair.profile.drop_orphans(7)?;
        pair.clean()?;
        assert_eq!(pair.leftovers(), 1);
    }
    fs::remove_dir(&pair.local)?;
    fs::rename(&away, &pair.local)?;
    assert_eq!(fs::read(&stage)?, NEW);
    pair.survey()?;
    assert!(!stage.try_exists()?);
    pair.assert_dropped(&request, "returned")
}

#[test]
fn a_removed_folder_pair_deletes_its_staged_file() -> io::Result<()> {
    for state in STATES {
        let (mut pair, request, stage) = Pair::stopped(state, false)?;
        pair.configure("")?;
        let mut pair = pair.reopen()?;
        pair.profile.drop_orphans(7)?;
        pair.clean()?;
        assert!(!stage.try_exists()?);
        pair.assert_dropped(&request, "removed")?;
    }
    Ok(())
}

#[test]
fn a_file_that_was_ever_published_is_never_deleted() -> io::Result<()> {
    for (replaces, step) in [
        (false, Boundary::Ambiguous),
        (false, Boundary::Installed),
        (true, Boundary::Ambiguous),
        (true, Boundary::Backup),
        (true, Boundary::Installed),
    ] {
        let case = format!("{replaces} {step:?}");
        let (mut pair, request) = Pair::interrupted(replaces, step)?;
        let stage = pair.private(&format!("{request}.stage"));
        let published = if step == Boundary::Installed {
            pair.local.join("a")
        } else {
            stage.clone()
        };
        let mut program = fs::File::options().append(true).open(published)?;
        let next = pair.survey()?;
        program.write_all(b" and an edit")?;
        pair.catalog = listing(&[(2, "a", b"newest")])?;
        if step == Boundary::Installed {
            assert_eq!(next, [], "{case}");
            for _ in 0..2 {
                pair.survey()?;
                pair.profile.reads.wait_idle();
                assert_eq!(pair.survey()?, [], "{case}");
                pair = pair.reopen()?;
            }
            assert_eq!(fs::read(pair.local.join("a"))?, b"new and an edit");
            assert!(!stage.try_exists()?, "{case}");
            continue;
        }
        assert_eq!(next, [Next::Resume(request.clone())], "{case}");
        for _ in 0..2 {
            pair.survey()?;
            pair = pair.reopen()?;
        }
        pair.assert_dropped(&request, &case)?;
        assert_eq!(fs::read(&stage)?, b"new and an edit", "{case}");
    }
    Ok(())
}

#[test]
fn an_unrecorded_stage_is_deleted_only_while_it_is_empty() -> io::Result<()> {
    for (bytes, apart) in [(&b""[..], false), (b"", true), (b"mine", false)] {
        let mut pair = Pair::new(&[(2, "a", NEW)])?;
        OTHER_DEVICE.set(apart);
        let request = pair.request(2);
        OTHER_DEVICE.set(false);
        let request = request?;
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let crash = |at| match at {
            Boundary::Created => Err(io::Error::other("crash")),
            _ => Ok(()),
        };
        let now = SystemTime::now();
        let started = pair.profile.start_fetch(7, &request, now, read, crash);
        assert!(started.is_err());
        let op = pair.profile.operation(7, &request)?;
        assert_eq!(op.outcome, Outcome::Intent);
        let folder = pair.profile.private_folder(&op)?.expect("a folder");
        let present = |folder: &fs::File| {
            rustix::fs::statat(folder, op.stage(), rustix::fs::AtFlags::empty()).is_ok()
        };
        assert!(present(&folder));
        if !bytes.is_empty() {
            fs::write(pair.private(&op.stage()), bytes)?;
        }
        pair.survey_until(Boundary::CleanupPending)?;
        let mut pair = pair.reopen()?;
        assert_eq!(pair.survey()?, [Next::Download(2)]);
        assert_eq!(present(&folder), !bytes.is_empty());
        pair.assert_dropped(&request, "unrecorded")?;
    }
    Ok(())
}

#[test]
fn a_request_from_an_older_version_keeps_its_staged_file() -> io::Result<()> {
    for state in STATES {
        let (pair, request, stage) = Pair::stopped(state, false)?;
        let mut old = pair.profile.operation(7, &request)?;
        assert!(serde_json::to_string(&old)?.contains("unpublished"));
        old.unpublished = None;
        assert!(!serde_json::to_string(&old)?.contains("unpublished"));
        pair.profile.journal.save(&old, |_| Ok(()))?;
        let bytes = fs::read(&stage)?;
        let mut pair = pair.reopen()?;
        pair.catalog = listing(&[(2, "a", b"newest")])?;
        for _ in 0..2 {
            assert_eq!(pair.survey()?, [Next::Download(2)]);
            pair = pair.reopen()?;
        }
        pair.assert_dropped(&request, "old")?;
        assert_eq!(fs::read(&stage)?, bytes);
    }
    Ok(())
}

#[test]
fn a_stage_that_keeps_disappearing_is_held_after_three_downloads() -> io::Result<()> {
    for state in STATES {
        for apart in [false, true] {
            let case = format!("{state:?} apart: {apart}");
            let mut pair = Pair::new(&[(2, "a", NEW)])?;
            let mut request = pair.request_in(apart)?;
            let mut now = SystemTime::now();
            for attempt in 1..=3 {
                let began = SystemTime::now();
                fs::remove_file(pair.stop_request(&request, state, now)?)?;
                assert_eq!(pair.survey()?, [Next::Download(2)], "{case}");
                pair.assert_dropped(&request, &case)?;
                request = pair.request_in(apart)?;
                assert_eq!(pair.survey()?, [Next::Resume(request.clone())], "{case}");
                let retry = pair.profile.operation(7, &request)?.retry;
                let retry = retry.expect("a retry");
                assert_eq!(retry.attempts, attempt, "{case}");
                assert!(retry.after >= began + Duration::from_secs(1 << (attempt - 1)));
                assert_eq!(retry.automatic_after().is_none(), attempt == 3, "{case}");
                assert!(retry.cause().contains("disappeared"), "{case}");
                now = retry.after;
            }
            let mut pair = pair.reopen()?;
            let held = pair.attempt(Next::Resume(request), now).unwrap_err();
            assert!(held.to_string().contains("disappeared"), "{case}: {held}");
            let listed = std::mem::replace(&mut pair.catalog, listing(&[(2, "a", b"newest")])?);
            assert_eq!(pair.survey()?, [Next::Download(2)], "{case}");
            let newer = pair.request(2)?;
            assert_eq!(pair.profile.operation(7, &newer)?.retry, None, "{case}");
            pair.catalog = listed;
            pair.survey()?;

            let request = pair.request_in(apart)?;
            fs::remove_file(pair.stop_request(&request, state, now)?)?;
            pair.survey()?;
            pair.profile.retry_downloads(7, "films")?;
            let request = pair.request_in(apart)?;
            assert_eq!(pair.profile.operation(7, &request)?.retry, None, "{case}");
            assert_eq!(pair.settle()?, [""; 0], "{case}");
            pair.assert_complete(&case)?;
        }
    }
    Ok(())
}

#[test]
fn other_failures_never_reset_the_count_of_lost_files() -> io::Result<()> {
    let cut = || Retry::stream_error(io::ErrorKind::ConnectionReset.into());
    let failures: [(&str, &[&[u8]]); 3] = [
        ("cut", &[b"new"]),
        ("damaged", &[b"bad bytes"]),
        ("both", &[b"new", b" byteX"]),
    ];
    for (case, parts) in failures {
        for reset in [false, true] {
            let mut pair = Pair::new(&[(2, "a", NEW)])?;
            let mut request = pair.request(2)?;
            let mut now = SystemTime::now();
            for lost in 1..=3 {
                for part in parts {
                    let read = || Source::new(pair.catalog.clone(), Default::default());
                    let profile = &mut pair.profile;
                    let started = profile.start_fetch(7, &request, now, read, |_| Ok(()))?;
                    let Started::Fetch(fetch) = started else {
                        panic!("nothing to fetch");
                    };
                    let fetched = fetch.run(
                        || false,
                        |op, offset, stage| {
                            stage.write_all(part)?;
                            let end = offset + part.len() as u64;
                            if end == op.version().size {
                                Ok(())
                            } else {
                                Err(cut())
                            }
                        },
                    );
                    assert!(profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
                    let retry = profile.operation(7, &request)?.retry.expect("a retry");
                    assert!(!retry.cause().contains("disappeared"), "{case}");
                    now = retry.automatic_after().expect("another attempt");
                }
                let mut stopped = pair.reopen()?;
                let read = || Source::new(stopped.catalog.clone(), Default::default());
                let profile = &mut stopped.profile;
                let started = profile.start_fetch(7, &request, now, read, |_| Ok(()))?;
                let Started::Fetch(fetch) = started else {
                    panic!("nothing to fetch");
                };
                let rest = |_: &Operation, offset: u64, stage: &mut Stage<'_>| {
                    stage.write_all(&NEW[usize::try_from(offset).expect("an offset")..])
                };
                let fetched = fetch.run(|| false, rest);
                profile.finish_fetch(fetched, now, |_| Ok(()))?;
                if reset && lost == 3 {
                    profile.retry_downloads(7, "films")?;
                }
                fs::remove_file(stopped.private(&format!("{request}.stage")))?;
                assert_eq!(stopped.survey()?, [Next::Download(2)], "{case}");
                request = stopped.request(2)?;
                let retry = stopped.profile.operation(7, &request)?.retry;
                let retry = retry.expect("a retry");
                let count = if reset && lost == 3 { 1 } else { lost };
                assert_eq!(retry.attempts, count, "{case}");
                assert!(retry.cause().contains("disappeared"), "{case}");
                now = retry.after;
                pair = stopped;
            }
            let ended = pair.attempt(Next::Resume(request), now);
            assert_eq!(ended.is_ok(), reset, "{case}");
        }
    }
    Ok(())
}

#[test]
fn refusals_wait_a_minute_and_then_a_quarter_of_an_hour_across_restarts() -> io::Result<()> {
    let refused = || io::Error::from(Refusal::Missing);
    let cut = || Retry::stream_error(io::ErrorKind::ConnectionReset.into());
    for (refuses, waits) in [(true, [60, 900]), (false, [1, 2])] {
        let mut pair = Pair::new(&[(2, "a", NEW)])?;
        let request = pair.request(2)?;
        let mut now = SystemTime::now();
        for wait in waits.map(Some).into_iter().chain([None]) {
            let read = || Source::new(pair.catalog.clone(), Default::default());
            let profile = &mut pair.profile;
            let Started::Fetch(fetch) = profile.start_fetch(7, &request, now, read, |_| Ok(()))?
            else {
                panic!("nothing to fetch");
            };
            let fetched = fetch.run(
                || false,
                |_, _, _| Err(if refuses { refused() } else { cut() }),
            );
            assert!(profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
            for _ in 0..3 {
                pair = pair.reopen()?;
            }
            let retry = pair.profile.operation(7, &request)?.retry;
            let after = retry.expect("a retry").automatic_after();
            let Some(wait) = wait.map(Duration::from_secs) else {
                assert_eq!(after, None);
                break;
            };
            let after = after.expect("another attempt");
            assert!((now + wait..now + wait * 3 / 2).contains(&after));
            let early = after - Duration::from_millis(1);
            let read = || Source::new(pair.catalog.clone(), Default::default());
            let started = pair
                .profile
                .start_fetch(7, &request, early, read, |_| Ok(()));
            assert!(started.is_err());
            now = after;
        }
    }
    Ok(())
}

/// Try this request at its first possible moment. Some new bytes can arrive before the failure.
fn fails(pair: &mut Pair, request: &str, bytes: &[u8], end: io::Result<()>) -> io::Result<Retry> {
    let now = pair.ready(request)?;
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let profile = &mut pair.profile;
    let Started::Fetch(fetch) = profile.start_fetch(7, request, now, read, |_| Ok(()))? else {
        panic!("nothing to fetch");
    };
    let fetched = fetch.run(|| false, |_, _, stage| stage.write_all(bytes).and(end));
    assert!(profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
    Ok(profile.operation(7, request)?.retry.expect("a retry"))
}

#[test]
fn new_bytes_after_refusals_give_new_attempts() -> io::Result<()> {
    let refused = || Err(Refusal::Missing.into());
    let cut = || Err(Retry::stream_error(io::ErrorKind::ConnectionReset.into()));
    for (bytes, attempts) in [(&NEW[..3], [1, 2]), (b"", [3, 3])] {
        let mut pair = Pair::new(&[(2, "a", NEW)])?;
        let request = pair.request(2)?;
        assert_eq!(fails(&mut pair, &request, b"", refused())?.attempts, 1);
        assert_eq!(fails(&mut pair, &request, b"", refused())?.attempts, 2);
        let retry = fails(&mut pair, &request, bytes, cut())?;
        assert_eq!(retry.attempts, attempts[0]);
        assert!(retry.cause().contains("disconnected"));
        if retry.automatic_after().is_some() {
            let retry = fails(&mut pair, &request, b"", refused())?;
            assert_eq!(retry.attempts, attempts[1]);
            pair.complete(&request, NEW)?;
            pair.assert_complete("after refusals")?;
        }
    }
    Ok(())
}

#[test]
fn new_bytes_after_a_damaged_file_give_no_new_attempts() -> io::Result<()> {
    let mut pair = Pair::new(&[(2, "a", NEW)])?;
    let request = pair.request(2)?;
    let retry = fails(&mut pair, &request, b"bad bytes", Ok(()))?;
    assert_eq!(retry.attempts, 1);
    assert!(retry.cause().contains("Its bytes differ"));
    let cut = Retry::stream_error(io::ErrorKind::ConnectionReset.into());
    let retry = fails(&mut pair, &request, &NEW[..3], Err(cut))?;
    assert_eq!(retry.attempts, 2);
    Ok(())
}

/// Two files that each need 60 % of the free space, in one folder pair or in two.
fn crowded(apart: bool) -> io::Result<(Pair, [&'static str; 2])> {
    let mut pair = Pair::new(&[])?;
    let volume = rustix::fs::statvfs(&pair.local)?;
    let size = volume.f_bavail * volume.f_frsize / 10 * 6;
    let entry = |id, parent, name: &str, version: Option<Version>| Entry {
        id: FileId::new(id),
        parent: FileId::new(parent),
        name: name.into(),
        directory: version.is_none(),
        version,
    };
    let file = Some(Version { size, crc32: 1 });
    let (first, second) = if apart { (90, 91) } else { (0, 0) };
    let mut entries = Vec::new();
    if apart {
        entries.push(entry(first, 0, "Films", None));
        entries.push(entry(second, 0, "Shows", None));
    }
    entries.push(entry(2, first, "a", file));
    entries.push(entry(3, second, "b", file));
    let roots = [first, second].map(FileId::new);
    pair.catalog = Catalog::new(7, entries)?.with_complete_trees(&roots)?;
    if !apart {
        return Ok((pair, ["films"; 2]));
    }
    let shows = pair.local.with_file_name("shows");
    fs::create_dir(&shows)?;
    let films = pair.films().replace("remote = 0", "remote = 90");
    let shows =
        format!("[folders.7.pairs.shows]\nlocal = {shows:?}\nremote = 91\nmode = 'download'\n");
    pair.configure(&format!("{films}{shows}"))?;
    Ok((pair, ["films", "shows"]))
}

/// Start this request at its first possible moment. `None` without enough space.
fn fits(pair: &mut Pair, request: &str) -> io::Result<Option<Fetch>> {
    let now = pair.ready(request)?;
    let read = || Source::new(pair.catalog.clone(), Default::default());
    let profile = &mut pair.profile;
    match profile.start_fetch(7, request, now, read, |_| Ok(())) {
        Ok(Started::Fetch(fetch)) => Ok(Some(fetch)),
        Ok(Started::Settled(_)) => panic!("nothing to fetch"),
        Err(error) if error.kind() == io::ErrorKind::StorageFull => Ok(None),
        Err(error) => Err(error),
    }
}

/// Files that wait can hold back others only by the bytes that they already saved. Otherwise two
/// large files could block each other until the user frees space for both.
#[test]
fn only_a_running_download_reserves_space() -> io::Result<()> {
    let refused = || Err(Refusal::Missing.into());
    let cut = || Err(Retry::stream_error(io::ErrorKind::ConnectionReset.into()));
    for (apart, both, reopen) in [false, true]
        .into_iter()
        .flat_map(|apart| [(apart, false), (apart, true)])
        .flat_map(|(apart, both)| [(apart, both, false), (apart, both, true)])
    {
        let case = format!("{apart} {both} {reopen}");
        let (mut pair, names) = crowded(apart)?;
        let request = |pair: &mut Pair, index: usize| {
            let source = pair.source()?;
            let id = [2, 3][index];
            let profile = &mut pair.profile;
            let request = profile.request_download(&source, names[index], id, |_| Ok(()))?;
            Ok::<_, io::Error>(request.expect("a request"))
        };
        let first = request(&mut pair, 0)?;
        fails(&mut pair, &first, NEW, refused())?;
        let second = request(&mut pair, 1)?;
        let running = fits(&mut pair, &second)?.expect("space for the second file");
        assert!(fits(&mut pair, &first)?.is_none(), "{case}");
        let retry = |pair: &mut Pair| {
            let mut names = names.iter();
            names.try_for_each(|name| pair.profile.retry_downloads(7, name))
        };
        if !both {
            retry(&mut pair)?;
        }
        let end = |_: &Operation, _: u64, stage: &mut Stage<'_>| {
            stage
                .write_all(NEW)
                .and(if both { refused() } else { cut() })
        };
        let fetched = running.run(|| false, end);
        let now = SystemTime::now();
        assert!(pair.profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        if both {
            retry(&mut pair)?;
        }
        if reopen {
            pair = pair.reopen()?;
        }
        for (one, other) in [(&first, &second), (&second, &first)] {
            let running = fits(&mut pair, one)?;
            let running = running.unwrap_or_else(|| panic!("no space: {case}"));
            assert!(fits(&mut pair, other)?.is_none(), "{case}");
            let mut resumed = 0;
            let write = |_: &Operation, offset: u64, _: &mut Stage<'_>| {
                resumed = offset;
                cut()
            };
            drop(running.run(|| false, write));
            assert_eq!(resumed, NEW.len() as u64, "{case}");
        }
    }
    Ok(())
}

/// Files that do not fit get no request, so they do not pile up.
#[test]
fn a_file_without_space_gets_no_request() -> io::Result<()> {
    let (mut pair, _) = crowded(false)?;
    let first = pair.request(2)?;
    let running = fits(&mut pair, &first)?.expect("space");
    for _ in 0..3 {
        let error = pair.request(3).expect_err("no space");
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        let text = format!("Free up space on the drive with {}.", pair.local.display());
        assert_eq!(error.to_string(), text);
    }
    assert_eq!(pair.survey()?, [Next::Download(3)]);
    drop(running);
    Ok(())
}

#[test]
fn a_start_without_space_changes_nothing() -> io::Result<()> {
    let cut = Retry::stream_error(io::ErrorKind::ConnectionReset.into());
    let (mut pair, _) = crowded(false)?;
    let (first, second) = (pair.request(2)?, pair.request(3)?);
    fails(&mut pair, &second, NEW, Err(cut))?;
    for (blocked, running, saved) in [(&first, &second, None), (&second, &first, Some(NEW))] {
        let running = fits(&mut pair, running)?.expect("space for one file");
        let before = pair.profile.operation(7, blocked)?;
        assert_eq!(before.outcome == Outcome::Intent, saved.is_none());
        assert_eq!(before.retry.map(|retry| retry.attempts), saved.map(|_| 1));
        assert!(fits(&mut pair, blocked)?.is_none());
        assert_eq!(pair.profile.operation(7, blocked)?, before);
        let stage = pair.local.with_file_name("profile");
        let stage = stage.join(format!("{blocked}.stage"));
        assert_eq!(fs::read(stage).ok().as_deref(), saved);
        drop(running);
    }
    Ok(())
}

/// Each file needs 60 % of the free space, so both fit only while the first one misses 40 % of
/// the space or less.
#[test]
fn a_running_download_reserves_only_its_missing_bytes() -> io::Result<()> {
    for (part, both) in [(6, false), (2, true)] {
        let cut = Retry::stream_error(io::ErrorKind::ConnectionReset.into());
        let (mut pair, _) = crowded(false)?;
        let (first, second) = (pair.request(2)?, pair.request(3)?);
        fails(&mut pair, &first, NEW, Err(cut))?;
        let stage = pair.local.with_file_name("profile");
        let stage = stage.join(format!("{first}.stage"));
        let size = pair.profile.operation(7, &first)?.version().size;
        // A hole counts as saved bytes and uses no space.
        fs::OpenOptions::new()
            .write(true)
            .open(stage)?
            .set_len(size / part)?;
        let running = fits(&mut pair, &first)?.expect("space for the first file");
        assert_eq!(fits(&mut pair, &second)?.is_some(), both, "1/{part} saved");
        drop(running);
    }
    Ok(())
}

#[test]
fn a_wait_from_a_clock_that_was_ahead_is_limited() -> io::Result<()> {
    const YEARS: Duration = Duration::from_secs(5 * 365 * 24 * 3600);
    let mut pair = Pair::new(&[(2, "a", NEW)])?;
    let request = pair.request(2)?;
    let longest = Duration::from_secs(1350);
    for _ in 0..2 {
        let now = pair.ready(&request)? + YEARS;
        let read = || Source::new(pair.catalog.clone(), Default::default());
        let profile = &mut pair.profile;
        let Started::Fetch(fetch) = profile.start_fetch(7, &request, now, read, |_| Ok(()))? else {
            panic!("nothing to fetch");
        };
        let fetched = fetch.run(|| false, |_, _, _| Err(Refusal::Missing.into()));
        assert!(profile.finish_fetch(fetched, now, |_| Ok(())).is_err());
        let before = SystemTime::now();
        assert_eq!(pair.survey()?, []);
        let after = pair.ready(&request)?;
        assert!((before + longest..=SystemTime::now() + longest).contains(&after));
        assert_eq!(pair.survey()?, []);
        pair = pair.reopen()?;
        assert_eq!(pair.survey()?, []);
        assert_eq!(pair.ready(&request)?, after);
    }
    Ok(())
}

#[test]
fn a_file_that_disappears_during_an_update_uses_an_attempt() -> io::Result<()> {
    let clock = || SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000);
    let (mut pair, request) = Pair::interrupted(false, Boundary::Ambiguous)?;
    pair.profile = pair.profile.with_clock(clock);
    fs::remove_file(pair.private(&format!("{request}.stage")))?;
    assert_eq!(pair.survey()?, [Next::Download(2)]);
    let next = pair.request(2)?;
    let retry = pair.profile.operation(7, &next)?.retry;
    assert_eq!(retry.map(|retry| retry.attempts), Some(1));
    let after = retry.and_then(|retry| retry.automatic_after());
    let after = after.expect("another attempt").duration_since(clock());
    assert!(after.is_ok_and(|wait| (1000..1500).contains(&wait.as_millis())));
    Ok(())
}

#[test]
fn many_requests_are_dropped_and_cleaned_up_in_short_steps() -> io::Result<()> {
    const COUNT: usize = 30;
    let names: Vec<_> = (0..COUNT).map(|n| format!("{n:02}")).collect();
    let files = |bytes: &'static [u8]| -> io::Result<Catalog> {
        let files = names.iter().zip(2..);
        let files: Vec<_> = files.map(|(name, id)| (id, name.as_str(), bytes)).collect();
        listing(&files)
    };
    let mut pair = Pair::new(&[])?;
    pair.catalog = files(NEW)?;
    let mut stages = Vec::new();
    for id in (2..).take(COUNT) {
        let request = pair.request(id)?;
        let fetched = pair.fetch(&request, NEW)?;
        pair.profile
            .finish_fetch(fetched, SystemTime::now(), |_| Ok(()))?;
        stages.push(pair.private(&format!("{request}.stage")));
    }
    let left = || stages.iter().filter(|stage| stage.exists()).count();
    pair.catalog = files(b"newest")?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    let waiting = |pair: &Pair| pair.profile.journal.pending_requests().count();
    let mut survey = Survey {
        dropping: true,
        ..Survey::default()
    };
    while survey.dropping {
        let before = waiting(&pair);
        survey = pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
        let new = |next: &Next| matches!(next, Next::Download(_));
        assert!(survey.next.iter().all(new), "{:?}", survey.next);
        assert_eq!(survey.next.len(), COUNT - waiting(&pair));
        let dropped = before - waiting(&pair);
        assert!((1..=4).contains(&dropped), "{dropped} of {before}");
    }
    assert_eq!(waiting(&pair), 0);
    assert_eq!(survey.next.len(), COUNT);
    assert_eq!(left(), COUNT);
    let mut more = true;
    while more {
        let before = left();
        more = pair.profile.clean_stages(7, |_| Ok(()))?;
        assert!(before - left() <= 4, "{before} {}", left());
    }
    assert_eq!(left(), 0);
    assert_eq!(pair.leftovers(), 0);
    Ok(())
}

#[test]
fn a_stage_that_cannot_be_deleted_is_reported_once_and_tried_again() -> io::Result<()> {
    let (mut pair, request, stage) = Pair::stopped(State::Verified, false)?;
    let folder = pair.private("");
    let access = |mode| fs::set_permissions(&folder, PermissionsExt::from_mode(mode));
    pair.catalog = listing(&[(2, "a", b"newest")])?;
    let source = pair.source()?;
    let read = || Ok(source.clone());
    pair.profile.survey(7, "films", &source, read, |_| Ok(()))?;
    access(0o500)?;
    let mut reports = Vec::new();
    let before = REPORTS.get();
    for _ in 0..3 {
        pair.survey()?;
        reports.push(REPORTS.get() - before);
        assert_eq!(pair.leftovers(), 1);
    }
    access(0o700)?;
    assert!(stage.try_exists()?);
    assert_eq!(reports, [1; 3]);
    pair.survey()?;
    assert!(!stage.try_exists()?);
    pair.assert_dropped(&request, "retried")
}
