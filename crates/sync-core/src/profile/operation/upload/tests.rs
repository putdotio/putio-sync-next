use super::*;
use crate::planner::Verified;
use serde_json::{Value, json};

const LOCATION: &str = "fixture-session";
const BYTES: &[u8] = b"abcd";

#[test]
fn late_transfer_reports_cannot_cross_stop_or_replace_a_saved_file() -> io::Result<()> {
    transfer_readback(2)
}

#[test]
fn late_transfer_reports_cannot_rebind_a_stopped_or_changed_upload() -> io::Result<()> {
    transfer_readback(42)
}

fn transfer_readback(id: u64) -> io::Result<()> {
    use super::super::Change;
    use crate::folders::{Catalog, Entry, FileId};
    use std::fs;

    const SECOND: &str = "1123456789abcdef0123456789abcdef";
    let dir = tempfile::tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("profile");
    let local = base.join("films");
    fs::create_dir(&root)?;
    fs::create_dir(&local)?;
    fs::write(root.join("config.toml"), "download_limit_kib = 100\n")?;
    let catalog = |id| {
        Catalog::new(
            7,
            vec![Entry {
                id: FileId::new(id),
                parent: FileId::ROOT,
                name: "film.bin".into(),
                directory: false,
                version: None,
            }],
        )?
        .with_complete_trees(&[FileId::ROOT])
    };
    let original = catalog(2)?;
    let mut profile = Profile::open(&root)?;
    let config = |mode: &str| {
        format!(
            "download_limit_kib = 100\n[folders.7.pairs.films]\nlocal = {local:?}\nremote = 0\nmode = '{mode}'\n"
        )
    };
    let token = profile
        .preview(&original, 1, config("download"))?
        .token
        .clone();
    profile.apply(&original, &token, |_| Ok(()))?;
    let old = || Source::new(original.clone(), [(2, b"old".to_vec())].into());
    let download = profile
        .rescan_local(7, 2, "films", SystemTime::now(), old, |_| Ok(()))?
        .unwrap();
    let Outcome::Committed(previous) = download.outcome else {
        panic!("expected a committed download");
    };
    let token = profile
        .preview(&original, 2, config("two-way"))?
        .token
        .clone();
    profile.apply(&original, &token, |_| Ok(()))?;
    fs::write(local.join("film.bin"), b"new")?;
    let session = || Upload::restore("https://upload.put.io/files/fixture", 3).unwrap();
    profile.begin_upload(&old()?, 3, "films", 2, SECOND, |_| Ok(session()))?;
    profile.resume_upload(
        &old()?,
        SECOND,
        &session(),
        3,
        |_| Ok(0),
        |_, _, _| {
            Ok(Acknowledgment {
                offset: 3,
                receipt: Some(Completion::Transfer(55)),
            })
        },
    )?;
    let prior = profile.operation(7, SECOND)?;
    assert_eq!(prior.change, Change::RemoteUpdate(previous));
    let new = Source::new(catalog(id)?, [(id, b"new".to_vec())].into())?;
    let poll = profile.poll(&new.catalog, "films")?;
    profile.stop(true)?;
    let stopped = profile.runtime()?;
    let error = profile.record_transfer_failure(prior.clone()).unwrap_err();
    assert!(error.to_string().contains("Sync stopped"), "{error}");
    let error = profile
        .save_file_receipt(prior.clone(), id, &new, &poll)
        .unwrap_err();
    assert!(error.to_string().contains("Sync stopped"), "{error}");
    assert_eq!(profile.runtime()?, stopped);
    profile.stop(false)?;
    let completed = || Transfer {
        id: 55,
        file: Some(FileId::new(id)),
        status: TransferStatus::Completed,
    };
    let target = profile
        .upload_readback(&new.catalog, 3, "films", 2, SECOND, |_| Ok(completed()))?
        .unwrap();
    profile.confirm_transfer(SECOND, target, completed(), &new)?;
    let saved = profile.runtime()?;
    assert!(profile.operation(7, SECOND)?.upload_cleanup_pending());
    let error = profile.record_transfer_failure(prior).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Upload changed during readback"),
        "{error}"
    );
    drop(profile);
    let mut profile = Profile::open(&root)?;
    assert_eq!(profile.runtime()?, saved);
    let op = profile.operation(7, SECOND)?;
    assert_eq!(op.confirmed_file(), Some(id));
    assert!(op.upload_cleanup_pending());
    let mut pending = op.clone();
    pending.upload.as_mut().unwrap().0.cleanup_pending = false;
    let mut recovered = pending.clone();
    let Outcome::Ambiguous(file) = pending.outcome else {
        panic!("expected an ambiguous upload");
    };
    if id == 2 {
        recovered.upload = None;
    } else {
        let Change::RemoteUpdate(previous) = pending.change else {
            panic!("expected a remote update");
        };
        recovered.change = Change::Rebind { from: 2, previous };
        recovered.mapping.id = id;
    }
    recovered.outcome = Outcome::Recovered(file);
    let baseline = profile.poll(&new.catalog, "films")?.baseline;
    let revision = baseline.revision;
    let error = profile
        .journal
        .finish_readback(&pending, &recovered, baseline)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Upload changed during readback"),
        "{error}"
    );
    assert_eq!(profile.runtime()?, saved);
    assert_eq!(profile.operation(7, SECOND)?, op);
    profile.retire_upload_location(7, SECOND, |_| Ok(()))?;
    assert_eq!(profile.operation(7, SECOND)?, pending);
    let baseline = profile.poll(&new.catalog, "films")?.baseline;
    assert_eq!(baseline.revision, revision);
    profile.stop(true)?;
    let stopped = profile.runtime()?;
    let error = profile
        .journal
        .finish_readback(&pending, &recovered, baseline)
        .unwrap_err();
    assert!(error.to_string().contains("Sync stopped"), "{error}");
    drop(profile);
    let mut profile = Profile::open(&root)?;
    assert_eq!(profile.runtime()?, stopped);
    assert_eq!(profile.operation(7, SECOND)?, pending);
    let baseline = profile.poll(&new.catalog, "films")?.baseline;
    assert_eq!(baseline.revision, revision);
    assert_eq!(baseline.names.get(2), Some(&pending.mapping));
    if id != 2 {
        assert!(baseline.names.get(id).is_none());
        assert!(!baseline.files.contains_key(&id));
    }
    profile.stop(false)?;
    assert!(matches!(
        profile.remote_update(&new, 3, "films", 2, SECOND)?,
        RemoteDecision::Recovered
    ));
    drop(profile);
    let profile = Profile::open(&root)?;
    assert_eq!(profile.operation(7, SECOND)?, recovered);
    let baseline = profile.poll(&new.catalog, "films")?.baseline;
    assert_eq!(baseline.revision, revision + 1);
    assert_eq!(baseline.names.get(id), Some(&recovered.mapping));
    assert_eq!(baseline.files.get(&id), Some(&file));
    if id != 2 {
        assert!(baseline.names.get(2).is_none());
        assert!(!baseline.files.contains_key(&2));
    }
    Ok(())
}

fn source() -> Receipt {
    Receipt {
        identity: 7,
        content: Verified::of(BYTES),
    }
}

fn current() -> Current {
    Current::new(source(), Some(LOCATION), false)
}

struct Journal(Vec<u8>);

impl Journal {
    fn bind() -> io::Result<Self> {
        Ok(Self(serde_json::to_vec(&Progress::bind(current())?)?))
    }

    fn load(&self) -> io::Result<Progress> {
        Ok(serde_json::from_slice(&self.0)?)
    }

    fn save(&mut self, progress: Progress) -> io::Result<()> {
        self.0 = serde_json::to_vec(&progress)?;
        Ok(())
    }

    fn head(&mut self, offset: u64) -> io::Result<Option<Patch>> {
        self.load()?
            .resume(current(), 2, || Ok(offset), |progress| self.save(progress))
    }
}

#[test]
fn held_probe_keeps_the_window_for_a_late_commit_without_authorizing_a_patch() -> io::Result<()> {
    for (seen, delayed) in [(0, 1), (0, 2), (1, 2)] {
        let mut journal = Journal::bind()?;
        let first = journal.head(0)?.unwrap();
        let lost = first.send(current(), |range| {
            assert_eq!(range, 0..2);
            Err(io::ErrorKind::TimedOut.into())
        });
        assert_eq!(lost.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let result = journal
            .load()?
            .probed(None, Some(seen), |p| journal.save(p));
        assert_eq!(journal.load()?.bounds(), (seen, 2));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted));
        let resumed = journal.head(delayed)?.unwrap();
        assert_eq!(resumed.intent.bounds(), (delayed, delayed + 2));
    }
    Ok(())
}

#[test]
fn lost_partial_reply() -> io::Result<()> {
    let stopped = Current::new(source(), Some(LOCATION), true);
    let progress = Progress::bind(stopped)?;
    let mut journal = Journal(serde_json::to_vec(&progress)?);
    let mut remote = Vec::new();
    let trace = |action, params: Value, journal: &Journal, remote: &[u8]| -> io::Result<()> {
        let progress = journal.load()?;
        let (lower, upper) = progress.bounds();
        let phase = match progress.phase() {
            Phase::Bound => "bound",
            Phase::Confirmed(_) => "confirmed",
            other => panic!("Unexpected phase: {other:?}"),
        };
        let mut event = json!({"action": action, "state": {
            "lower": lower, "upper": upper, "remote": remote.len(), "phase": phase,
            "stopped": action == "Bind"
        }});
        if !params.is_null() {
            event["params"] = params;
        }
        println!("{event}");
        Ok(())
    };
    trace("Bind", Value::Null, &journal, &remote)?;
    let first = journal.head(0)?.unwrap();
    trace("Head", json!([0]), &journal, &remote)?;
    let lost = first.send(current(), |range| {
        assert_eq!(range, 0..2);
        assert_eq!(journal.load()?.bounds(), (0, 2));
        remote.push(BYTES[0]);
        Err(io::ErrorKind::ConnectionReset.into())
    });
    assert_eq!(lost.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
    trace("Patch", json!([1, false]), &journal, &remote)?;
    trace("Restart", Value::Null, &journal, &remote)?;
    for expected in [1..3, 3..4] {
        let offset = remote.len() as u64;
        let patch = journal.head(offset)?.unwrap();
        trace("Head", json!([offset]), &journal, &remote)?;
        let next = patch.send(current(), |range| {
            assert_eq!(range, expected);
            assert_eq!(journal.load()?.bounds(), (range.start, range.end));
            remote.extend_from_slice(&BYTES[range.start as usize..range.end as usize]);
            Ok(Acknowledgment {
                offset: remote.len() as u64,
                receipt: (remote == BYTES).then_some(Completion::File(9)),
            })
        })?;
        journal.save(next)?;
        trace(
            "Patch",
            json!([remote.len() as u64 - offset, true]),
            &journal,
            &remote,
        )?;
    }
    assert_eq!(remote, BYTES);
    assert_eq!(
        journal.load()?.phase(),
        Phase::Confirmed(Completion::File(9))
    );
    Ok(())
}

#[test]
fn no_dispatch_on_failed_write() -> io::Result<()> {
    let mut journal = Journal::bind()?;
    for committed in [false, true] {
        let result = journal.load()?.resume(
            current(),
            2,
            || Ok(0),
            |progress| {
                if committed {
                    journal.save(progress)?;
                }
                Err(io::ErrorKind::StorageFull.into())
            },
        );
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::StorageFull));
        assert_eq!(
            journal.load()?.bounds(),
            if committed { (0, 2) } else { (0, 0) }
        );
    }
    Ok(())
}

fn sdk_error(kind: ErrorKind, status: u16, code: ApiCode) -> io::Error {
    io::Error::other(putio_sdk::Error {
        kind,
        status: Some(status),
        code: Some(code),
        rate_limit: None,
        cause: None,
    })
}

#[test]
fn unrelated_head_errors_leave_the_attempt_resumable() -> io::Result<()> {
    let mut journal = Journal::bind()?;
    journal.head(0)?;
    for error in [
        io::ErrorKind::NotFound.into(),
        io::Error::other("404 UploadMissing"),
        sdk_error(ErrorKind::Api, 404, ApiCode::FileLost),
        sdk_error(ErrorKind::Api, 503, ApiCode::UploadMissing),
        sdk_error(ErrorKind::Transport, 410, ApiCode::UploadMissing),
        io::Error::other(sdk_error(ErrorKind::Api, 404, ApiCode::FileLost)),
    ] {
        let kind = error.kind();
        let result = journal
            .load()?
            .resume(current(), 2, || Err(error), |_| panic!());
        assert!(matches!(result, Err(e) if e.kind() == kind));
    }
    assert!(journal.head(0)?.is_some());
    Ok(())
}

#[test]
fn wrapped_missing_sessions_stop_before_another_probe() -> io::Result<()> {
    for status in [404, 410] {
        let missing =
            || io::Error::other(sdk_error(ErrorKind::Api, status, ApiCode::UploadMissing));
        for on_patch in [false, true] {
            let mut journal = Journal::bind()?;
            let patch = journal.head(0)?.unwrap();
            if on_patch {
                journal.save(patch.send(current(), |_| Err(missing()))?)?;
            } else {
                let retry = journal.load()?.resume(
                    current(),
                    2,
                    || Err(missing()),
                    |review| journal.save(review),
                )?;
                assert!(retry.is_none());
            }
            let saved = journal.load()?;
            assert_eq!(saved.phase(), Phase::Review);
            assert_eq!(saved.bounds(), (0, 2));
            assert!(journal.head(0).is_err());
        }
    }
    Ok(())
}

#[test]
fn missing_session_propagates_uncertain_review_writes() -> io::Result<()> {
    for (committed, expected) in [(false, Phase::Bound), (true, Phase::Review)] {
        let mut journal = Journal::bind()?;
        journal.head(0)?;
        let result = journal.load()?.resume(
            current(),
            2,
            || Err(sdk_error(ErrorKind::Api, 410, ApiCode::UploadMissing)),
            |review| {
                assert_eq!(review.phase(), Phase::Review);
                if committed {
                    journal.save(review)?;
                }
                Err(io::ErrorKind::StorageFull.into())
            },
        );
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::StorageFull));
        let saved = journal.load()?;
        assert_eq!(saved.bounds(), (0, 2));
        assert_eq!(saved.phase(), expected);
    }
    Ok(())
}

#[test]
fn missing_session_on_patch_does_not_acknowledge_the_attempt() -> io::Result<()> {
    let mut journal = Journal::bind()?;
    let patch = journal.head(0)?.unwrap();
    journal.save(patch.send(current(), |_| {
        Err(sdk_error(ErrorKind::Api, 404, ApiCode::UploadMissing))
    })?)?;
    let saved = journal.load()?;
    assert_eq!(saved.phase(), Phase::Review);
    assert_eq!(saved.bounds(), (0, 2));
    assert!(journal.head(0).is_err());
    Ok(())
}

#[test]
fn rechecks_source_session_and_stop_before_each_effect() -> io::Result<()> {
    let mut journal = Journal::bind()?;
    let mut edited = source();
    edited.content = Verified::of(b"abce");
    let replaced = Receipt {
        identity: 8,
        ..source()
    };
    for (file, location, stopped) in [
        (edited, Some(LOCATION), false),
        (replaced, Some(LOCATION), false),
        (source(), None, false),
        (source(), Some(""), false),
        (source(), Some("another-session"), false),
        (source(), Some(LOCATION), true),
    ] {
        let changed = || Current::new(file, location, stopped);
        assert!(
            journal
                .load()?
                .resume(changed(), 2, || panic!(), |_| panic!())
                .is_err()
        );
        let patch = journal.head(0)?.unwrap();
        assert!(patch.send(changed(), |_| panic!()).is_err());
    }
    Ok(())
}

#[test]
fn regressed_and_impossible_offsets_require_review() -> io::Result<()> {
    for offset in [0, 3, 4, u64::MAX] {
        let mut journal = Journal::bind()?;
        let patch = journal.head(0)?.unwrap();
        journal.save(patch.send(current(), |_| {
            Ok(Acknowledgment {
                offset: 2,
                receipt: None,
            })
        })?)?;
        assert!(journal.head(offset)?.is_none());
        let review = journal.load()?;
        assert_eq!(review.phase(), Phase::Review);
        assert_eq!(review.bounds(), (2, 2));
        assert!(
            review
                .resume(current(), 2, || panic!(), |_| panic!())
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn full_offset_needs_independent_receipt_evidence() -> io::Result<()> {
    for lost in [false, true] {
        let mut journal = Journal::bind()?;
        let patch = journal
            .load()?
            .resume(current(), 4, || Ok(0), |p| journal.save(p))?
            .unwrap();
        if lost {
            assert!(
                patch
                    .send(current(), |_| Err(io::ErrorKind::TimedOut.into()))
                    .is_err()
            );
            assert!(journal.head(4)?.is_none());
        } else {
            journal.save(patch.send(current(), |_| {
                Ok(Acknowledgment {
                    offset: 4,
                    receipt: None,
                })
            })?)?;
        }
        assert_eq!(journal.load()?.phase(), Phase::ReceiptUnknown);
        assert!(journal.head(0).is_err());
    }
    Ok(())
}

#[test]
fn inconsistent_patch_replies_cannot_advance_the_interval() -> io::Result<()> {
    for (offset, receipt) in [(1, None), (3, None), (2, Some(Completion::Transfer(1)))] {
        let mut journal = Journal::bind()?;
        let patch = journal.head(0)?.unwrap();
        journal.save(patch.send(current(), |_| Ok(Acknowledgment { offset, receipt }))?)?;
        assert_eq!(journal.load()?.phase(), Phase::Review);
        assert_eq!(journal.load()?.bounds(), (0, 2));
        assert!(journal.head(2).is_err());
    }
    Ok(())
}

#[test]
fn empty_source_never_produces_a_patch() -> io::Result<()> {
    let mut empty = source();
    empty.content = Verified::of(b"");
    let observe = || Current::new(empty, Some(LOCATION), false);
    let mut journal = Journal(serde_json::to_vec(&Progress::bind(observe())?)?);
    let patch = journal
        .load()?
        .resume(observe(), 2, || Ok(0), |p| journal.save(p))?;
    assert!(patch.is_none());
    assert_eq!(journal.load()?.phase(), Phase::ReceiptUnknown);
    Ok(())
}

#[test]
fn decoding_rejects_corrupt_intervals_and_invalid_receipts() -> io::Result<()> {
    let journal = Journal::bind()?;
    let progress = journal.load()?;
    assert_eq!(progress.source(), source());
    assert!(!format!("{progress:?}").contains(LOCATION));
    assert!(!String::from_utf8_lossy(&journal.0).contains(LOCATION));
    let record = serde_json::to_value(progress)?;
    assert!(record.get("schedule").is_none());
    for failures in [0, 4, 255] {
        let mut bad = record.clone();
        bad["schedule"] =
            json!({"Waiting": {"failures": failures, "after": SystemTime::UNIX_EPOCH}});
        assert!(serde_json::from_value::<Progress>(bad).is_err());
    }
    for schedule in [
        Schedule::Cancelled { after: None },
        Schedule::Exhausted,
        Schedule::Inspect,
    ] {
        let mut saved = record.clone();
        saved["schedule"] = json!(schedule);
        let held: Progress = serde_json::from_value(saved.clone())?;
        assert!(
            held.resume(current(), 2, || panic!("unexpected HEAD"), |_| panic!())
                .is_err()
        );
        saved["phase"] = json!("Review");
        assert!(serde_json::from_value::<Progress>(saved).is_err());
    }
    for (lower, upper, size, phase) in [
        (2, 1, 4, json!("Bound")),
        (0, 5, 4, json!("Bound")),
        (0, MAX_CHUNK + 1, MAX_CHUNK + 1, json!("Bound")),
        (0, 0, u64::MAX, json!("Bound")),
        (4, 4, 4, json!("Bound")),
        (0, 4, 4, json!("ReceiptUnknown")),
        (2, 2, 4, json!({"Confirmed":{"File":1}})),
        (4, 4, 4, json!({"Confirmed":{"Transfer":0}})),
    ] {
        let mut bad = record.clone();
        bad["lower"] = json!(lower);
        bad["upper"] = json!(upper);
        bad["source"]["content"]["version"]["size"] = json!(size);
        bad["phase"] = phase;
        assert!(serde_json::from_value::<Progress>(bad).is_err());
    }
    for chunk in [0, MAX_CHUNK + 1] {
        assert!(
            journal
                .load()?
                .resume(current(), chunk, || panic!(), |_| panic!())
                .is_err()
        );
    }
    Ok(())
}
