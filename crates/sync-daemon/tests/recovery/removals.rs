use super::*;
use sync_core::folders::{Catalog, Entry, FileId};
use sync_core::profile::{Profile, Source};

fn rescan(revision: u64) -> Command {
    Command::RescanLocal {
        account: 7,
        revision,
        name: "films".into(),
    }
}

/// The first rescan after a crash finishes the interrupted download. It records a file that was
/// already in its place before it looks for work, so it then has none.
fn finished(
    case: &Case,
    phase: &str,
    result: &sync_client::Snapshot,
    request: &str,
) -> io::Result<()> {
    let wanted = if phase == "Installed" {
        assert_eq!(result.operation, None);
        Outcome::Recovered
    } else {
        let op = result.operation.as_ref().expect(phase);
        assert_eq!(op.request, request);
        Outcome::Committed
    };
    assert_eq!(case.status(op(request, Step::Inspect))?, wanted, "{phase}");
    Ok(())
}

#[test]
fn streamed_rescan_reopens_the_same_file_and_requests_only_the_suffix() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    use sync_testkit::api::{RANGE, VALIDATE};
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    fs::write(case.root.join("range-download"), b"")?;
    let fault = case.root.join("interrupt-range");
    fs::write(&fault, b"")?;
    assert!(
        case.call(rescan(2))
            .unwrap_err()
            .to_string()
            .contains("interrupted range")
    );
    let snapshot = case.call(Command::Snapshot)?;
    let request = snapshot.operation.unwrap().request;
    let stage = case.root.join(format!("{request}.stage"));
    let inode = stage.metadata()?.ino();
    assert_eq!(fs::read(&stage)?, &bytes[..3]);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    drop(owner);
    fs::remove_file(fault)?;
    let owner = case.start()?;
    fs::write(&stage, b"bad")?;
    assert!(case.call(rescan(2)).is_err());
    assert_eq!(fs::read(&stage)?, b"bad");
    assert_eq!(case.call(Command::Snapshot)?.cursor, snapshot.cursor);
    fs::write(&stage, &bytes[..3])?;
    let result = case.call(rescan(2))?;
    let committed = result.operation.unwrap();
    assert_eq!(committed.request, request);
    assert_eq!(committed.outcome, Outcome::Committed);
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
    assert_eq!(fs::read(case.local.join(MOVIE))?, bytes);
    assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
    assert!(case.plan()?.is_empty());
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(
        record.requests,
        [VALIDATE, RANGE, VALIDATE, RANGE, VALIDATE]
    );
    assert_eq!(record.range_starts, [0, 3]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn complete_startup_stream_only_needs_the_api_deadline() -> io::Result<()> {
    use std::time::UNIX_EPOCH;
    let case = Case::new()?;
    let owner = case.pair()?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    for marker in ["range-download", "resume-downloads"] {
        fs::write(case.root.join(marker), b"")?;
    }
    case.crash(owner, "StageWritten", rescan(2))?;
    let request = {
        let profile = Profile::open(&case.root)?;
        let limits = profile.deadlines();
        limits.record_api(UNIX_EPOCH + Duration::from_secs(100), SystemTime::now())?;
        limits.record_media(UNIX_EPOCH + Duration::from_secs(200), SystemTime::now())?;
        profile.latest(7)?.unwrap().id
    };
    let stage = case.root.join(format!("{request}.stage"));
    let inode = stage.metadata()?.ino();
    let target = case.local.join(MOVIE);
    let clock = case.root.join("clock-ms");
    fs::write(&clock, "99999")?;
    let owner = case.start()?;
    assert_eq!(
        case.call(Command::Snapshot)?.operation.unwrap().outcome,
        Outcome::Allocated
    );
    assert!(case.call(rescan(2)).is_err());
    assert!(!target.try_exists()?);
    assert_eq!(fs::read(stage)?, bytes);
    let next = case.root.join("next-clock");
    fs::write(&next, "100000")?;
    fs::rename(next, clock)?;
    wait(|| target.try_exists())?;
    let operation = case.call(Command::Snapshot)?.operation.unwrap();
    assert_eq!(operation.request, request);
    assert_eq!(operation.outcome, Outcome::Committed);
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(target)?, bytes);
    drop(owner);
    assert_eq!(case._fixture.finish()?.range_starts, [0]);
    Ok(())
}

#[test]
fn dropped_range_replies_share_the_source_budget_and_resume_the_same_prefix() -> io::Result<()> {
    interrupted_replies("drop-range-reply")
}

#[test]
fn truncated_range_never_stages_a_mismatched_prefix() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(2, MOVIE, b"mismatch")])?;
    for marker in ["range-download", "truncate-range"] {
        fs::write(case.root.join(marker), [])?;
    }
    let error = case.call(rescan(2)).unwrap_err();
    assert_eq!(
        error.to_string(),
        io::Error::from(io::ErrorKind::InvalidData).to_string()
    );
    let operation = case.call(Command::Snapshot)?.operation.unwrap();
    assert!(operation.retry.is_none());
    let request = operation.request;
    assert!(fs::read(case.root.join(format!("{request}.stage")))?.is_empty());
    assert!(!case.local.join(MOVIE).try_exists()?);
    drop(owner);
    assert_eq!(case._fixture.finish()?.range_starts, [0]);
    Ok(())
}

#[test]
fn truncated_range_bodies_keep_only_verified_bytes() -> io::Result<()> {
    interrupted_replies("truncate-range")
}

fn interrupted_replies(marker: &str) -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), [])?;
    }
    let clock = case.root.join("clock-ms");
    fs::write(&clock, "100000")?;
    assert!(
        case.call(rescan(2))
            .unwrap_err()
            .to_string()
            .contains("interrupted range")
    );
    let request = case.call(Command::Snapshot)?.operation.unwrap().request;
    let stage = case.root.join(format!("{request}.stage"));
    let inode = stage.metadata()?.ino();
    let target = case.local.join(MOVIE);
    drop(owner);
    fs::remove_file(case.root.join("interrupt-range"))?;
    let lost = case.root.join(marker);
    let timeout = case.root.join("source-timeout");
    let inspect = || -> io::Result<_> {
        Ok(case
            .call(op(&request, Step::Inspect))?
            .operation
            .unwrap()
            .retry)
    };
    let mut due = 100000;
    let grows = marker == "truncate-range";
    let lengths = if grows { [5, 5, 6] } else { [3; 3] };
    let last = if grows { 1 } else { 3 };
    for (step, attempt, fault) in [(0, 1, &lost), (1, 2, &timeout), (2, last, &lost)] {
        fs::write(fault, [])?;
        fs::write(&clock, due.to_string())?;
        let owner = case.start()?;
        let retry = inspect()?.expect("missing retry after interruption");
        assert_eq!(retry.attempts, attempt);
        if fault == &lost {
            assert!(retry.message.contains("disconnected"));
        }
        let previous = due;
        due = retry
            .after
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let backoff = 1000_u128 << (attempt - 1);
        assert!((backoff..backoff + backoff / 2).contains(&(due - previous)));
        let saved = lengths[step];
        assert_eq!(fs::read(&stage)?, &bytes[..saved]);
        assert!(!target.try_exists()?);
        drop(owner);
        fs::remove_file(fault)?;
        fs::write(&clock, (due - 1).to_string())?;
        let _owner = case.start()?;
        assert_eq!(inspect()?, Some(retry));
    }
    fs::write(clock, due.to_string())?;
    let owner = case.start()?;
    if !grows {
        assert_eq!(inspect()?.unwrap().attempts, 3);
        assert_eq!(case.status(op(&request, Step::Retry))?, Outcome::Allocated);
    }
    wait(|| target.try_exists())?;
    assert_eq!(
        case.status(op(&request, Step::Inspect))?,
        Outcome::Committed
    );
    assert!(inspect()?.is_none());
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(target)?, bytes);
    drop(owner);
    let record = case._fixture.finish()?;
    if marker == "truncate-range" {
        assert_eq!(record.range_starts, [0, 3, 5, 6]);
    } else {
        assert_eq!(record.range_starts, [0, 3, 3, 3]);
    }
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn timed_out_stream_retries_the_source_after_restart() -> io::Result<()> {
    retry_stream(1, None, None)?;
    retry_stream(1, Some(120), None)?;
    retry_stream(3, None, None)
}

#[test]
fn media_wait_preserves_the_source_retry_budget() -> io::Result<()> {
    retry_stream(1, Some(120), Some(130))?;
    retry_stream(3, Some(120), Some(130))
}

fn retry_stream(attempts: u8, api_reset: Option<u64>, media_reset: Option<u64>) -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), [])?;
    }
    let clock = case.root.join("clock-ms");
    fs::write(&clock, "100000")?;
    assert!(
        case.call(rescan(2))
            .unwrap_err()
            .to_string()
            .contains("interrupted range")
    );
    let request = case.call(Command::Snapshot)?.operation.unwrap().request;
    let stage = case.root.join(format!("{request}.stage"));
    let inode = stage.metadata()?.ino();
    drop(owner);
    fs::remove_file(case.root.join("interrupt-range"))?;
    let fault = case.root.join("source-timeout");
    fs::write(&fault, [])?;
    let owner = case.start()?;
    let inspect = || -> io::Result<_> {
        Ok(case
            .call(op(&request, Step::Inspect))?
            .operation
            .unwrap()
            .retry)
    };
    let mut saved = inspect()?.expect("source timeout must schedule a retry");
    assert_eq!(saved.attempts, 1);
    let mut due = saved
        .after
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    assert!((101000..101500).contains(&due));
    drop(owner);
    for attempt in 2..=attempts {
        let backoff = 1000_u128 << (attempt - 1);
        fs::write(&clock, due.to_string())?;
        let owner = case.start()?;
        saved = inspect()?.unwrap();
        assert_eq!(saved.attempts, attempt);
        let previous = due;
        due = saved
            .after
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert!((backoff..backoff + backoff / 2).contains(&(due - previous)));
        drop(owner);
    }
    if let Some(reset) = api_reset {
        Profile::open(&case.root)?.deadlines().record_api(
            std::time::UNIX_EPOCH + Duration::from_secs(reset),
            SystemTime::now(),
        )?;
        due = u128::from(reset) * 1000;
    }
    if let Some(reset) = media_reset {
        Profile::open(&case.root)?.deadlines().record_media(
            std::time::UNIX_EPOCH + Duration::from_secs(reset),
            SystemTime::now(),
        )?;
        due = due.max(u128::from(reset) * 1000);
    } else {
        fs::remove_file(&fault)?;
    }
    fs::write(&clock, (due - 50).to_string())?;
    let owner = case.start()?;
    assert_eq!(inspect()?.as_ref(), Some(&saved));
    let retry_during_wait = attempts == 3 && media_reset.is_some();
    if retry_during_wait {
        assert_eq!(case.status(op(&request, Step::Retry))?, Outcome::Allocated);
        assert!(inspect()?.is_none());
    }
    if media_reset.is_some() {
        fs::remove_file(fault)?;
    }
    if attempts == 3 && !retry_during_wait {
        assert!(case.call(op(&request, Step::Retry)).is_err());
        assert_eq!(inspect()?.as_ref(), Some(&saved));
    }
    let target = case.local.join(MOVIE);
    assert!(!target.try_exists()?);
    assert_eq!(fs::read(stage)?, &bytes[..3]);
    let next = case.root.join("next-clock");
    fs::write(&next, due.to_string())?;
    fs::rename(next, &clock)?;
    if attempts == 3 && !retry_during_wait {
        assert_eq!(inspect()?, Some(saved));
        assert!(!target.try_exists()?);
        assert_eq!(case.status(op(&request, Step::Retry))?, Outcome::Allocated);
    }
    wait(|| target.try_exists())?;
    assert_eq!(
        case.status(op(&request, Step::Inspect))?,
        Outcome::Committed
    );
    assert!(inspect()?.is_none());
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(target)?, bytes);
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0, 3]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn stop_and_cancel_disarm_waiting_downloads() -> io::Result<()> {
    use sync_testkit::api::RangeLimit;
    for cancel in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let bytes = 42u64.to_be_bytes();
        case.files(&[(2, MOVIE, &bytes)])?;
        for marker in ["range-download", "resume-downloads", "interrupt-range"] {
            fs::write(case.root.join(marker), b"")?;
        }
        let clock = case.root.join("clock-ms");
        fs::write(&clock, "159900")?;
        case._fixture
            .limit_next_range(RangeLimit::Last { reset: 160 });
        assert!(
            case.call(rescan(2))
                .unwrap_err()
                .to_string()
                .contains("interrupted range")
        );
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        fs::remove_file(case.root.join("interrupt-range"))?;
        let control = if cancel {
            op(&request, Step::Cancel)
        } else {
            Command::Stop
        };
        let saved = case.call(control)?;
        assert_eq!(saved.stopped, !cancel);
        let next = case.root.join("next-clock");
        fs::write(&next, "160000")?;
        fs::rename(next, clock)?;
        for _ in 0..2 {
            let snapshot = case.call(Command::Snapshot)?;
            assert_eq!(snapshot.cursor, saved.cursor);
            assert_eq!(
                snapshot.operation.unwrap().outcome,
                if cancel {
                    Outcome::Cancelled
                } else {
                    Outcome::Allocated
                }
            );
        }
        drop(owner);
        let owner = case.start()?;
        assert_eq!(case.call(Command::Snapshot)?.cursor, saved.cursor);
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert_eq!(
            fs::read(case.root.join(format!("{request}.stage")))?,
            &bytes[..3]
        );
        drop(owner);
        let record = case._fixture.finish()?;
        assert_eq!(record.range_starts, [0]);
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn idle_download_wakes_at_the_saved_deadline_without_ipc() -> io::Result<()> {
    use std::time::UNIX_EPOCH;
    use sync_testkit::api::RangeLimit;
    for media in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let bytes = 42u64.to_be_bytes();
        case.files(&[(2, MOVIE, &bytes)])?;
        for marker in ["range-download", "resume-downloads", "interrupt-range"] {
            fs::write(case.root.join(marker), b"")?;
        }
        let clock = case.root.join("clock-ms");
        fs::write(&clock, "100000")?;
        case._fixture
            .limit_next_range(RangeLimit::Last { reset: 160 });
        assert!(
            case.call(rescan(2))
                .unwrap_err()
                .to_string()
                .contains("interrupted range")
        );
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        let stage = case.root.join(format!("{request}.stage"));
        let inode = stage.metadata()?.ino();
        drop(owner);
        fs::remove_file(case.root.join("interrupt-range"))?;
        let due = if media {
            Profile::open(&case.root)?
                .deadlines()
                .record_media(UNIX_EPOCH + Duration::from_secs(200), SystemTime::now())?;
            200000
        } else {
            160000
        };
        fs::write(&clock, (due - 100).to_string())?;
        let owner = case.start()?;
        let target = case.local.join(MOVIE);
        assert!(!target.try_exists()?);
        assert_eq!(fs::read(&stage)?, &bytes[..3]);
        let next = case.root.join("next-clock");
        fs::write(&next, due.to_string())?;
        fs::rename(next, clock)?;
        wait(|| target.try_exists())?;
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Committed
        );
        assert_eq!(target.metadata()?.ino(), inode);
        assert_eq!(fs::read(target)?, bytes);
        drop(owner);
        let record = case._fixture.finish()?;
        assert_eq!(record.range_starts, [0, 3]);
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn range_limit_survives_startup_and_blocks_manual_rescan() -> io::Result<()> {
    range_limit(false)?;
    range_limit(true)
}

fn range_limit(last_allowed: bool) -> io::Result<()> {
    use std::time::UNIX_EPOCH;
    use sync_testkit::api::RangeLimit;
    let case = Case::new()?;
    let owner = case.pair()?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), b"")?;
    }
    let clock = case.root.join("clock-ms");
    fs::write(&clock, "100000")?;
    if last_allowed {
        case._fixture
            .limit_next_range(RangeLimit::Last { reset: 160 });
    }
    assert!(
        case.call(rescan(2))
            .unwrap_err()
            .to_string()
            .contains("interrupted range")
    );
    let interrupted = case.call(Command::Snapshot)?;
    let request = interrupted.operation.unwrap().request;
    let stage = case.root.join(format!("{request}.stage"));
    let inode = stage.metadata()?.ino();
    drop(owner);
    fs::remove_file(case.root.join("interrupt-range"))?;
    if !last_allowed {
        case._fixture.limit_next_range(RangeLimit::Reject);
    }
    let owner = case.start()?;
    assert_eq!(case.call(Command::Snapshot)?.cursor, interrupted.cursor);
    drop(owner);
    {
        let limits = Profile::open(&case.root)?.deadlines();
        assert_eq!(
            limits.api(SystemTime::now())?,
            Some(UNIX_EPOCH + Duration::from_secs(160))
        );
        assert_eq!(limits.media(SystemTime::now())?, None);
    }
    fs::write(&clock, "159999")?;
    let owner = case.start()?;
    let error = case.call(rescan(2)).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&io::Error::from(io::ErrorKind::WouldBlock).to_string()),
        "{error}"
    );
    assert_eq!(case.call(Command::Snapshot)?.cursor, interrupted.cursor);
    assert!(case.call(Command::Stop)?.stopped);
    let started = case.call(Command::Start)?;
    assert!(!started.stopped);
    assert_eq!(case.call(Command::Snapshot)?.cursor, started.cursor);
    assert_eq!(fs::read(&stage)?, &bytes[..3]);
    assert!(!case.local.join(MOVIE).try_exists()?);
    assert_eq!(case.call(Command::Start)?.cursor, started.cursor);
    assert_eq!(case.call(Command::Snapshot)?.cursor, started.cursor);
    let next = case.root.join("next-clock");
    fs::write(&next, "160000")?;
    fs::rename(next, clock)?;
    wait(|| case.local.join(MOVIE).try_exists())?;
    let operation = case.call(Command::Snapshot)?.operation.unwrap();
    assert_eq!(operation.request, request);
    assert_eq!(operation.outcome, Outcome::Committed);
    let target = case.local.join(MOVIE);
    assert_eq!(fs::read(&target)?, bytes);
    assert_eq!(target.metadata()?.ino(), inode);
    assert!(case.plan()?.is_empty());
    drop(owner);
    let record = case._fixture.finish()?;
    let expected: &[usize] = if last_allowed { &[0, 3] } else { &[0, 3, 3] };
    assert_eq!(record.range_starts, expected);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn startup_rechecks_stream_version_and_durable_deadlines() -> io::Result<()> {
    use std::time::UNIX_EPOCH;
    use sync_testkit::api::{RANGE, VALIDATE};
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), b"")?;
    }
    let error = case.call(rescan(2)).unwrap_err();
    assert!(error.to_string().contains("interrupted range"), "{error}");
    let interrupted = case.call(Command::Snapshot)?;
    let request = interrupted.operation.unwrap().request;
    drop(owner);
    fs::remove_file(case.root.join("interrupt-range"))?;
    let stage = case.root.join(format!("{request}.stage"));
    let target = case.local.join(MOVIE);
    {
        let profile = Profile::open(&case.root)?;
        assert!(profile.interrupted_streams(8)?.is_empty());
        assert_eq!(
            profile.interrupted_streams(7)?,
            std::slice::from_ref(&request)
        );
        profile
            .deadlines()
            .record_api(UNIX_EPOCH + Duration::from_secs(100), SystemTime::now())?;
    }
    for now in [99_000, 100_000, 200_000] {
        fs::write(case.root.join("clock-ms"), now.to_string())?;
        if now == 100_000 {
            Profile::open(&case.root)?
                .deadlines()
                .record_media(UNIX_EPOCH + Duration::from_secs(200), SystemTime::now())?;
        } else if now == 200_000 {
            case.files(&[(2, MOVIE, &41u64.to_be_bytes())])?;
        }
        let owner = case.start()?;
        let snapshot = case.call(Command::Snapshot)?;
        assert_eq!(snapshot.cursor, interrupted.cursor);
        assert_eq!(snapshot.operation.unwrap().outcome, Outcome::Allocated);
        assert_eq!(fs::read(&stage)?, &bytes[..3]);
        assert_eq!(fs::read(&target)?, b"old");
        drop(owner);
    }
    case.files(&[(2, MOVIE, &bytes)])?;
    let owner = case.start()?;
    let operation = case.call(Command::Snapshot)?.operation.unwrap();
    assert_eq!(operation.request, request);
    assert_eq!(operation.outcome, Outcome::Committed);
    assert_eq!(fs::read(&target)?, bytes);
    assert!(case.plan()?.is_empty());
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(
        record.requests,
        [
            VALIDATE, RANGE, VALIDATE, VALIDATE, VALIDATE, VALIDATE, RANGE
        ]
    );
    assert_eq!(record.range_starts, [0, 3]);
    Ok(())
}

#[test]
fn start_resumes_only_an_uncancelled_automatic_stream_after_restart() -> io::Result<()> {
    use sync_testkit::api::{RANGE, VALIDATE};
    for cancel in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let bytes = 42u64.to_be_bytes();
        case.files(&[(2, MOVIE, &bytes)])?;
        fs::write(case.root.join("range-download"), b"")?;
        fs::write(case.root.join("resume-downloads"), b"")?;
        drop(owner);
        let owner = case.start()?;
        let target = case.local.join(MOVIE);
        assert!(!target.try_exists()?);
        assert!(case.call(Command::Snapshot)?.operation.is_none());
        let fault = case.root.join("interrupt-range");
        fs::write(&fault, b"")?;
        let error = case.call(rescan(2)).unwrap_err();
        assert!(error.to_string().contains("interrupted range"), "{error}");
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        let stage = case.root.join(format!("{request}.stage"));
        let inode = stage.metadata()?.ino();
        assert_eq!(fs::read(&stage)?, &bytes[..3]);
        fs::remove_file(fault)?;
        if cancel {
            assert_eq!(case.status(op(&request, Step::Cancel))?, Outcome::Cancelled);
        }
        case.call(Command::Stop)?;
        drop(owner);
        let owner = case.start()?;
        assert!(case.call(Command::Snapshot)?.stopped);
        assert!(!target.try_exists()?);
        assert_eq!(fs::read(&stage)?, &bytes[..3]);
        assert!(!case.call(Command::Start)?.stopped);
        let snapshot = case.call(Command::Snapshot)?;
        let operation = snapshot.operation.unwrap();
        assert_eq!(operation.request, request);
        if cancel {
            assert_eq!(operation.outcome, Outcome::Cancelled);
            assert!(!target.try_exists()?);
            assert_eq!(fs::read(&stage)?, &bytes[..3]);
        } else {
            assert_eq!(operation.outcome, Outcome::Committed);
            assert_eq!(fs::read(&target)?, bytes);
            assert_eq!(target.metadata()?.ino(), inode);
            assert!(case.plan()?.is_empty());
        }
        drop(owner);
        let owner = case.start()?;
        assert_eq!(case.call(Command::Snapshot)?.cursor, snapshot.cursor);
        drop(owner);
        let record = case._fixture.finish()?;
        let mut expected = vec![VALIDATE, VALIDATE, RANGE, VALIDATE];
        if !cancel {
            expected.push(RANGE);
        }
        expected.push(VALIDATE);
        assert_eq!(record.requests, expected);
        assert_eq!(
            record.range_starts,
            if cancel { vec![0] } else { vec![0, 3] }
        );
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn optional_sibling_hash_does_not_stale_a_download() -> io::Result<()> {
    for bytes in [b"old", b"new"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        case.files(&[(2, MOVIE, b"old"), (4, "other", b"next")])?;
        let sibling = case.local.join(MOVIE);
        fs::write(&sibling, bytes)?;
        let inode = sibling.metadata()?.ino();
        case.crash(owner, "Intent", rescan(2))?;
        let _owner = case.start()?;
        let pending = case.call(Command::Snapshot)?.operation.unwrap();
        let finished = case.call(rescan(2))?.operation.unwrap();
        assert_eq!(finished.request, pending.request);
        assert_eq!(finished.outcome, Outcome::Committed);
        assert_eq!(fs::read(case.local.join("other"))?, b"next");
        assert_eq!(sibling.metadata()?.ino(), inode);
        assert_eq!(fs::read(sibling)?, bytes);
    }
    Ok(())
}

#[test]
fn verified_first_match_survives_rescan_without_claiming_the_local_file() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let target = case.local.join(MOVIE);
    fs::write(&target, b"old")?;
    let inode = target.metadata()?.ino();
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert!(case.settled_plan()?.is_empty());
    let result = case.call(rescan(2))?;
    assert_eq!(result.cursor, cursor);
    assert!(result.operation.is_none());
    drop(owner);
    let _owner = case.start()?;
    assert!(case.settled_plan()?.is_empty());
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(&target)?, b"old");
    case.files(&[(2, MOVIE, b"new")])?;
    assert!(!case.settled_plan()?.is_empty());
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(fs::read(target)?, b"old");
    Ok(())
}

#[test]
fn first_rescan_downloads_once_and_respects_existing_requests() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(2, MOVIE, b"old"), (3, "other", b"new")])?;
    case.verify(FIRST, 2)?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert!(!case.local.join("other").try_exists()?);
    assert_eq!(case.status(op(FIRST, Step::Cancel))?, Outcome::Cancelled);
    let result = case.call(rescan(2))?;
    assert_eq!(
        result.operation.expect("first download").outcome,
        Outcome::Committed
    );
    let other = case.local.join("other");
    assert_eq!(fs::read(&other)?, b"new");
    let inode = other.metadata()?.ino();
    assert!(!case.local.join(MOVIE).try_exists()?);
    let cursor = case.call(Command::Snapshot)?.cursor;
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(other.metadata()?.ino(), inode);
    assert!(!case.local.join(MOVIE).try_exists()?);
    drop(owner);
    case.checkpoint(1, &[(3, "other", "other")])?;
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [sync_testkit::api::VALIDATE; 3]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn cancelled_and_removed_downloads_do_not_hide_new_content() -> io::Result<()> {
    check_new_content(Replacement::Manual)?;
    check_new_content(Replacement::Automatic)
}

fn check_new_content(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (owner, request) = verified_for_cancel(&case, mode)?;
    assert_eq!(case.status(op(&request, Step::Cancel))?, Outcome::Cancelled);
    drop(owner);
    let _owner = case.start()?;
    case.files(&[(2, MOVIE, b"new")])?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    let path = case.local.join(MOVIE);
    assert_eq!(fs::read(&path)?, b"new");
    fs::remove_file(&path)?;
    assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
    case.files(&[(3, MOVIE, b"abc")])?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    assert_eq!(fs::read(&path)?, b"abc");
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn deleting_the_previous_copy_during_refresh_downloads_the_new_version() -> io::Result<()> {
    for phase in ["Verified", "BeforeBackup"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let first = first_download(&case)?;
        case.files(&[(2, MOVIE, b"new")])?;
        case.crash(owner, phase, rescan(2))?;
        let path = case.local.join(MOVIE);
        fs::remove_file(&path)?;
        let owner = case.start()?;
        let snapshot = case.call(Command::Snapshot)?;
        let request = snapshot.operation.unwrap().request;
        assert_ne!(request, first);
        assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Cancelled
        );
        assert!(!path.try_exists()?);
        drop(owner);
        let _owner = case.start()?;
        let result = case.call(rescan(2))?;
        assert_eq!(result.operation.unwrap().outcome, Outcome::Committed);
        assert_eq!(fs::read(&path)?, b"new");
        assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}

#[test]
fn rescan_refreshes_only_unchanged_local_copies() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    let path = case.local.join(MOVIE);
    case.files(&[(2, MOVIE, b"new")])?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    assert_eq!(fs::read(&path)?, b"new");
    assert!(case.plan()?.is_empty());
    drop(owner);
    let _owner = case.start()?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    fs::write(&path, b"mine")?;
    case.files(&[(2, MOVIE, b"xyz")])?;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(fs::read(&path)?, b"mine");
    Ok(())
}

#[test]
fn rescan_waits_for_interrupted_rollback_to_finish() -> io::Result<()> {
    for phase in [
        "RollingBack",
        "BeforeRetract",
        "Retracted",
        "BeforeRestore",
        "Restored",
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let first = first_download(&case)?;
        case.files(&[(2, MOVIE, b"new")])?;
        case.crash(owner, "Installed", rescan(2))?;
        let owner = case.start()?;
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        assert_ne!(request, first);
        case.crash(owner, phase, op(&request, Step::Rollback))?;
        let owner = case.start()?;
        let snapshot = case.call(op(&request, Step::Inspect))?;
        assert_eq!(snapshot.operation.unwrap().outcome, Outcome::RollingBack);
        let path = case.local.join(MOVIE);
        let stage = case.root.join(format!("{request}.stage"));
        let backup = case.root.join(format!("{request}.previous"));
        let check = || -> io::Result<()> {
            match phase {
                "RollingBack" | "BeforeRetract" => {
                    assert_eq!(fs::read(&path)?, b"new");
                    assert_eq!(fs::read(&backup)?, b"old");
                    assert!(!stage.try_exists()?);
                }
                "Restored" => {
                    assert_eq!(fs::read(&path)?, b"old");
                    assert_eq!(fs::read(&stage)?, b"new");
                    assert!(!backup.try_exists()?);
                }
                _ => {
                    assert!(!path.try_exists()?);
                    assert_eq!(fs::read(&stage)?, b"new");
                    assert_eq!(fs::read(&backup)?, b"old");
                }
            }
            Ok(())
        };
        check()?;
        let scan = case.call(rescan(2))?;
        assert_eq!(scan.cursor, snapshot.cursor, "{phase}");
        assert!(scan.operation.is_none());
        check()?;
        let rolled = case.call(op(&request, Step::Rollback))?;
        assert_eq!(rolled.operation.unwrap().outcome, Outcome::RolledBack);
        drop(owner);
        let _owner = case.start()?;
        assert_eq!(case.call(rescan(2))?.cursor, rolled.cursor);
        assert_eq!(fs::read(&path)?, b"old");
        assert_eq!(fs::read(&stage)?, b"new");
        assert!(!backup.try_exists()?);
    }
    Ok(())
}

#[test]
fn streamed_refresh_reuses_complete_bytes_after_owner_death() -> io::Result<()> {
    for phase in ["StageWritten", "Backup", "Installed"] {
        recover_refresh(phase, false)?;
    }
    Ok(())
}

#[test]
fn startup_preserves_local_edits_during_streamed_refresh() -> io::Result<()> {
    use sync_testkit::api::{RANGE, VALIDATE};
    for phase in ["Verified", "Backup", "Installed"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        first_download(&case)?;
        let bytes = 42u64.to_be_bytes();
        case.files(&[(2, MOVIE, &bytes)])?;
        fs::write(case.root.join("range-download"), b"")?;
        case.crash(owner, phase, rescan(2))?;
        let profile = Profile::open(&case.root)?;
        let request = profile.latest(7)?.unwrap().id;
        let cursor = profile.runtime()?.0;
        drop(profile);
        let target = case.local.join(MOVIE);
        let edited: &[u8] = if phase == "Installed" {
            b"new edit"
        } else {
            b"own"
        };
        fs::write(&target, edited)?;
        fs::write(case.root.join("resume-downloads"), b"")?;
        let owner = case.start()?;
        let snapshot = case.call(Command::Snapshot)?;
        assert_eq!(snapshot.cursor, cursor, "{phase}");
        assert_eq!(snapshot.operation.unwrap().request, request);
        case.settled_plan()?;
        case.call(rescan(2))?;
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Cancelled
        );
        assert_eq!(fs::read(target)?, edited);
        let stage = case.root.join(format!("{request}.stage"));
        match phase {
            "Verified" => assert!(!stage.try_exists()?),
            "Backup" => assert_eq!(fs::read(stage)?, bytes),
            _ => (),
        }
        if phase != "Verified" {
            assert_eq!(
                fs::read(case.root.join(format!("{request}.previous")))?,
                b"old"
            );
        }
        drop(owner);
        let record = case._fixture.finish()?;
        assert_eq!(record.requests, [VALIDATE, RANGE, VALIDATE]);
        assert_eq!(record.range_starts, [0]);
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn startup_finishes_streamed_refresh_without_a_rescan() -> io::Result<()> {
    for phase in [
        "StageWritten",
        "Staged",
        "Verified",
        "Ambiguous",
        "Backup",
        "Installed",
    ] {
        recover_refresh(phase, true)?;
    }
    Ok(())
}

fn recover_refresh(phase: &str, startup: bool) -> io::Result<()> {
    use sync_testkit::api::{RANGE, VALIDATE};
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[(2, MOVIE, &bytes)])?;
    fs::write(case.root.join("range-download"), b"")?;
    case.crash(owner, phase, rescan(2))?;
    let target = case.local.join(MOVIE);
    let request = Profile::open(&case.root)?.latest(7)?.unwrap().id;
    assert_ne!(request, first);
    let stage = case.root.join(format!("{request}.stage"));
    let backup = case.root.join(format!("{request}.previous"));
    let payload = if phase == "Installed" {
        &target
    } else {
        &stage
    };
    let inode = payload.metadata()?.ino();
    assert_eq!(fs::read(payload)?, bytes);
    if !matches!(phase, "Backup" | "Installed") {
        assert_eq!(fs::read(&target)?, b"old");
        assert!(!backup.try_exists()?);
    } else {
        assert_eq!(fs::read(&backup)?, b"old");
    }
    if startup {
        fs::write(case.root.join("resume-downloads"), b"")?;
    }
    let owner = case.start()?;
    let result = case.call(if startup {
        Command::Snapshot
    } else {
        rescan(2)
    })?;
    if startup {
        let op = result.operation.as_ref().unwrap();
        assert_eq!(op.request, request);
        let expected = if matches!(phase, "Ambiguous" | "Backup" | "Installed") {
            Outcome::Recovered
        } else {
            Outcome::Committed
        };
        assert_eq!(op.outcome, expected, "{phase}");
    } else {
        finished(&case, phase, &result, &request)?;
    }
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
    assert_eq!(fs::read(&backup)?, b"old");
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(&target)?, bytes);
    assert!(!stage.try_exists()?);
    assert!(case.plan()?.is_empty());
    drop(owner);
    case.checkpoint_with_bytes(2, &[(2, MOVIE, MOVIE)], &bytes)?;
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE, RANGE, VALIDATE, VALIDATE]);
    assert_eq!(record.range_starts, [0]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn rescan_refresh_recovers_the_same_replacement() -> io::Result<()> {
    for phase in ["Intent", "StageWritten", "Backup", "Installed"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let first = first_download(&case)?;
        case.files(&[(2, MOVIE, b"new")])?;
        case.crash(owner, phase, rescan(2))?;
        let _owner = case.start()?;
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        assert_ne!(request, first);
        let result = case.call(rescan(2))?;
        finished(&case, phase, &result, &request)?;
        assert_eq!(
            fs::read(case.root.join(format!("{request}.previous")))?,
            b"old"
        );
        assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
        assert!(case.plan()?.is_empty());
        assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
    }
    Ok(())
}

#[test]
fn rescan_rechecks_both_versions_before_replacing() -> io::Result<()> {
    for local_edit in [true, false] {
        let case = Case::new()?;
        let owner = case.pair()?;
        first_download(&case)?;
        case.files(&[(2, MOVIE, b"new")])?;
        case.crash(owner, "BeforeBackup", rescan(2))?;
        let path = case.local.join(MOVIE);
        if local_edit {
            fs::write(&path, b"own")?;
        } else {
            case.files(&[(2, MOVIE, b"xyz")])?;
        }
        let _owner = case.start()?;
        let snapshot = case.call(Command::Snapshot)?;
        let request = snapshot.operation.unwrap().request;
        case.settled_plan()?;
        case.call(rescan(2))?;
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Cancelled
        );
        assert_eq!(fs::read(&path)?, if local_edit { b"own" } else { b"xyz" });
        assert_eq!(
            fs::read(case.root.join(format!("{request}.stage")))?,
            b"new"
        );
        assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
    }
    Ok(())
}

#[test]
fn an_edit_during_a_refresh_releases_the_pair_and_survives() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    case.files(&[(2, MOVIE, b"new")])?;
    case.crash(owner, "BeforeBackup", rescan(2))?;
    let path = case.local.join(MOVIE);
    fs::write(&path, b"own")?;
    let _owner = case.start()?;
    let request = case.call(Command::Snapshot)?.operation.unwrap().request;
    case.files(&[(2, MOVIE, b"new"), (4, "other", b"next")])?;
    case.settled_plan()?;
    let result = case.call(rescan(2))?;
    assert_eq!(result.operation.unwrap().remote, 4);
    assert_eq!(fs::read(case.local.join("other"))?, b"next");
    assert_eq!(fs::read(&path)?, b"own");
    assert_eq!(
        fs::read(case.root.join(format!("{request}.stage")))?,
        b"new"
    );
    assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
    Ok(())
}

#[test]
fn interrupted_refresh_can_be_cancelled_or_rolled_back_across_restart() -> io::Result<()> {
    for phase in ["Verified", "Backup", "Installed"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let first = first_download(&case)?;
        case.files(&[(2, MOVIE, b"new")])?;
        case.crash(owner, phase, rescan(2))?;
        let owner = case.start()?;
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        assert_ne!(request, first);
        let (step, outcome) = if phase == "Verified" {
            assert!(case.call(op(&request, Step::Rollback)).is_err());
            (Step::Cancel, Outcome::Cancelled)
        } else {
            assert!(case.call(op(&request, Step::Cancel)).is_err());
            (Step::Rollback, Outcome::RolledBack)
        };
        let result = case.call(op(&request, step))?;
        assert_eq!(result.operation.unwrap().outcome, outcome);
        drop(owner);
        let _owner = case.start()?;
        assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
        let stage = case.root.join(format!("{request}.stage"));
        if phase == "Verified" {
            assert!(!stage.try_exists()?);
        } else {
            assert_eq!(fs::read(stage)?, b"new");
        }
        assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
        let path = case.local.join(MOVIE);
        assert_eq!(fs::read(&path)?, b"old");
        case.files(&[(2, MOVIE, b"xyz")])?;
        case.settled_plan()?;
        assert_eq!(case.status(rescan(2))?, Outcome::Committed);
        assert_eq!(fs::read(&path)?, b"xyz");
        fs::remove_file(&path)?;
        assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
        let cursor = case.call(Command::Snapshot)?.cursor;
        assert_eq!(case.call(rescan(2))?.cursor, cursor);
        assert!(!path.try_exists()?);
    }
    Ok(())
}

#[test]
fn rescan_respects_pending_and_cancelled_replacements() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    case.files(&[(2, MOVIE, b"new")])?;
    case.verify(SECOND, 2)?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Cancelled);
    drop(owner);
    let _owner = case.start()?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    let plan = case.listed()?;
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].action, Action::CancelledUpdate);
    assert_eq!(plan[0].remote, Some(2));
    case.files(&[(2, MOVIE, b"xyz")])?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"xyz");
    Ok(())
}

fn verify_saved(case: &Case, request: &str, bytes: &[u8]) -> io::Result<()> {
    assert_eq!(case.status(op(request, Step::Inspect))?, Outcome::Intent);
    assert_eq!(case.status(op(request, Step::Stage))?, Outcome::Staged);
    assert_eq!(case.status(op(request, Step::Verify))?, Outcome::Verified);
    assert_eq!(fs::read(case.root.join(format!("{request}.stage")))?, bytes);
    Ok(())
}

fn verified_overlap(case: &Case, owner: Owner, ambiguous: bool) -> io::Result<(String, u64)> {
    let first = crash_download(case, owner, "Intent")?;
    let owner = case.start()?;
    verify_saved(case, &first, b"old")?;
    let phase = ambiguous.then_some("Ambiguous");
    if let Some(phase) = phase {
        case.crash(owner, phase, commit(&first))?;
    } else {
        drop(owner);
    }
    let cursor = saved_overlap(case, &first, SaveOrder::AutomaticFirst, false, phase)?;
    Ok((first, cursor))
}

#[derive(Clone, Copy, Debug)]
enum SaveOrder {
    AutomaticFirst,
    AfterVerification,
}

const SIBLINGS: &[(&str, u64, &str, &[u8])] =
    &[(SECOND, 4, "other", b"next"), (THIRD, 6, "third", b"last")];

fn save_siblings(
    db: &Connection,
    first: &str,
    mut record: serde_json::Value,
    siblings: &[(&str, u64, &str, &[u8])],
) -> io::Result<()> {
    assert_eq!(record["id"], first);
    assert_eq!(record["download"], "Rescan");
    assert_eq!(record["mapping"]["id"], 2);
    assert_eq!(record["change"], "Create");
    db.execute(
        "CREATE TEMP TABLE saved AS SELECT * FROM operations WHERE id=?1",
        [first],
    )
    .unwrap();
    record["download"] = "Explicit".into();
    record["outcome"] = "Intent".into();
    let fields = record.as_object_mut().unwrap();
    fields.remove("streamed");
    fields.remove("unpublished");
    for &(request, id, name, bytes) in siblings {
        record["id"] = request.into();
        record["mapping"] = serde_json::json!({"id": id, "remote": name, "local": name});
        record["content"] = serde_json::to_value(sync_core::planner::Version::of(bytes))?;
        assert_eq!(
            db.execute(
                "INSERT INTO operations (id,scope,data,ambiguous,reserved,account,updated)
                 SELECT ?1,scope,?2,0,?3,account,cursor+1 FROM saved, runtime",
                rusqlite::params![request, serde_json::to_vec(&record)?, bytes.len()],
            )
            .unwrap(),
            1
        );
        db.execute("UPDATE runtime SET cursor=cursor+1", [])
            .unwrap();
    }
    Ok(())
}

// Keep the automatic data unchanged while the daemon advances the historical manual intents.
fn saved_overlap(
    case: &Case,
    first: &str,
    order: SaveOrder,
    third: bool,
    interrupt: Option<&str>,
) -> io::Result<u64> {
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let data = |request: &str| -> Vec<u8> {
        db.query_row(
            "SELECT data FROM operations WHERE id=?1",
            [request],
            |row| row.get(0),
        )
        .unwrap()
    };
    let original = data(first);
    let siblings = &SIBLINGS[..if third { 2 } else { 1 }];
    save_siblings(&db, first, serde_json::from_slice(&original)?, siblings)?;
    assert_eq!(
        db.execute("DELETE FROM operations WHERE id=?1", [first])
            .unwrap(),
        1
    );
    let owner = case.start()?;
    for &(request, _, _, bytes) in siblings {
        verify_saved(case, request, bytes)?;
    }
    drop(owner);
    if matches!(order, SaveOrder::AfterVerification) {
        db.execute_batch(
            "UPDATE runtime SET cursor=cursor+1;
             UPDATE saved SET updated=(SELECT cursor FROM runtime);",
        )
        .unwrap();
    }
    if let Some(phase) = interrupt {
        case.crash(case.start()?, phase, commit(SECOND))?;
    }
    assert_eq!(
        db.execute("INSERT INTO operations SELECT * FROM saved", [])
            .unwrap(),
        1
    );
    assert_eq!(data(first), original);
    let ids = db
        .prepare("SELECT id FROM operations ORDER BY updated")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    match (order, third) {
        (SaveOrder::AutomaticFirst, false) => assert_eq!(ids, [first, SECOND]),
        (SaveOrder::AutomaticFirst, true) => assert_eq!(ids, [first, THIRD, SECOND]),
        (SaveOrder::AfterVerification, false) => assert_eq!(ids, [SECOND, first]),
        (SaveOrder::AfterVerification, true) => assert_eq!(ids, [THIRD, first, SECOND]),
    }
    for &(request, _, _, _) in siblings {
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data(request))?["download"],
            "Explicit"
        );
    }
    Ok(db
        .query_row("SELECT cursor FROM runtime", [], |row| row.get(0))
        .unwrap())
}

#[test]
fn startup_skips_an_allocated_stream_with_another_pending_request() -> io::Result<()> {
    release_stream(Release::Disabled)?;
    release_stream(Release::Cancel)
}

#[test]
fn rollback_wakes_a_stream_only_after_the_last_competitor_leaves() -> io::Result<()> {
    release_stream(Release::Rollback(None))
}

#[test]
fn interrupted_rollback_keeps_the_waiting_stream_blocked_until_completion() -> io::Result<()> {
    for phase in [
        "RollingBack",
        "BeforeRetract",
        "RetractChecked",
        "Retracted",
    ] {
        release_stream(Release::Rollback(Some(phase)))
            .map_err(|error| io::Error::new(error.kind(), format!("{phase}: {error}")))?;
    }
    Ok(())
}

#[test]
fn startup_wakes_the_waiting_stream_after_rollback_was_saved_without_a_reply() -> io::Result<()> {
    release_stream(Release::Rollback(Some("RolledBack")))
}

#[derive(Clone, Copy)]
enum Release {
    Disabled,
    Cancel,
    Rollback(Option<&'static str>),
}

fn release_stream(release: Release) -> io::Result<()> {
    for order in [SaveOrder::AutomaticFirst, SaveOrder::AfterVerification] {
        release_stream_in_order(release, order)
            .map_err(|error| io::Error::new(error.kind(), format!("{order:?}: {error}")))?;
    }
    Ok(())
}

fn release_stream_in_order(release: Release, order: SaveOrder) -> io::Result<()> {
    use std::io::Write;
    let resume = !matches!(release, Release::Disabled);
    let case = Case::new()?;
    let owner = case.pair()?;
    let bytes = 42u64.to_be_bytes();
    case.files(&[
        (2, MOVIE, &bytes),
        (4, "other", b"next"),
        (6, "third", b"last"),
    ])?;
    let request = crash_download(&case, owner, "Intent")?;
    let first = request.as_str();
    assert_eq!(
        case.latest_download()?.outcome,
        sync_core::profile::Outcome::Intent
    );
    let result = Profile::open(&case.root)?.stage_with(
        7,
        first,
        std::time::SystemTime::now(),
        || upload_listing(&case, true),
        |_, _, stage| {
            stage.write_all(&bytes[..3])?;
            Err(io::ErrorKind::Interrupted.into())
        },
        |_| Ok(()),
    );
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
    let phase = match release {
        Release::Rollback(Some(_)) => Some("Installed"),
        Release::Rollback(None) => Some("Ambiguous"),
        _ => None,
    };
    let stage = case.root.join(format!("{first}.stage"));
    let inode = stage.metadata()?.ino();
    assert_eq!(fs::read(&stage)?, &bytes[..3]);
    saved_overlap(&case, first, order, phase.is_some(), phase)?;
    assert!(
        Profile::open(&case.root)?
            .interrupted_streams(7)?
            .is_empty()
    );
    assert_eq!(stage.metadata()?.ino(), inode);
    fs::write(case.root.join("range-download"), [])?;
    if resume {
        fs::write(case.root.join("resume-downloads"), [])?;
    }
    let mut owner = case.start()?;
    assert_eq!(case.status(op(first, Step::Inspect))?, Outcome::Allocated);
    assert_eq!(fs::read(&stage)?, &bytes[..3]);
    if let Release::Rollback(interrupt) = release {
        assert_eq!(case.status(op(THIRD, Step::Cancel))?, Outcome::Cancelled);
        if interrupt == Some("RolledBack") {
            case.crash(owner, "RolledBack", op(SECOND, Step::Rollback))?;
            assert_eq!(Profile::open(&case.root)?.interrupted_streams(7)?, [first]);
            assert_eq!(stage.metadata()?.ino(), inode);
            assert_eq!(fs::read(&stage)?, &bytes[..3]);
            assert!(!case.local.join(MOVIE).try_exists()?);
            owner = case.start()?;
            assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::RolledBack);
        } else {
            if let Some(phase) = interrupt {
                case.crash(owner, phase, op(SECOND, Step::Rollback))?;
                assert!(
                    Profile::open(&case.root)?
                        .interrupted_streams(7)?
                        .is_empty()
                );
                owner = case.start()?;
                assert_eq!(
                    case.status(op(SECOND, Step::Inspect))?,
                    Outcome::RollingBack
                );
                let target = case.local.join("other");
                let retained = case.root.join(format!("{SECOND}.stage"));
                let (present, absent) = if phase == "Retracted" {
                    (retained, target)
                } else {
                    (target, retained)
                };
                assert_eq!(fs::read(present)?, b"next");
                assert!(!absent.try_exists()?);
                assert_eq!(stage.metadata()?.ino(), inode);
            }
            assert_eq!(case.status(op(first, Step::Inspect))?, Outcome::Allocated);
            assert_eq!(fs::read(&stage)?, &bytes[..3]);
            assert!(!case.local.join(MOVIE).try_exists()?);
            assert_eq!(
                case.status(op(SECOND, Step::Rollback))?,
                Outcome::RolledBack
            );
        }
        assert_eq!(
            fs::read(case.root.join(format!("{SECOND}.stage")))?,
            b"next"
        );
        assert!(!case.local.join("third").try_exists()?);
    } else {
        assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Cancelled);
    }
    if resume {
        let path = case.local.join(MOVIE);
        wait(|| path.try_exists())?;
        assert_eq!(case.status(op(first, Step::Inspect))?, Outcome::Committed);
        if matches!(release, Release::Rollback(Some("RolledBack"))) {
            let saved = case.call(op(SECOND, Step::Inspect))?;
            let replay = case.call(op(SECOND, Step::Rollback))?;
            assert_eq!(replay.cursor, saved.cursor);
            assert_eq!(replay.operation, saved.operation);
            assert_eq!(
                fs::read(case.root.join(format!("{SECOND}.stage")))?,
                b"next"
            );
        }
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(path.metadata()?.ino(), inode);
        assert!(!case.local.join("other").try_exists()?);
    }
    drop(owner);
    let pending = Profile::open(&case.root)?.interrupted_streams(7)?;
    let record = case._fixture.finish()?;
    if resume {
        assert!(pending.is_empty());
        assert_eq!(record.range_starts, [3]);
    } else {
        assert_eq!(pending, [first]);
        assert!(record.range_starts.is_empty());
    }
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn overlapping_interrupted_commits_can_recover_by_rollback() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(2, MOVIE, b"old"), (4, "other", b"next")])?;
    let (first, cursor) = verified_overlap(&case, owner, true)?;
    let owner = case.start()?;
    assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
    for request in [first.as_str(), SECOND] {
        let error = case.call(commit(request)).unwrap_err();
        assert!(error.to_string().contains("rollback"), "{error}");
        assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
    }
    assert_eq!(
        case.status(op(SECOND, Step::Rollback))?,
        Outcome::RolledBack
    );
    drop(owner);
    let _owner = case.start()?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert!(!case.local.join("other").try_exists()?);
    assert_eq!(
        fs::read(case.root.join(format!("{SECOND}.stage")))?,
        b"next"
    );
    Ok(())
}

#[test]
fn existing_overlap_requires_resolution_before_direct_commit() -> io::Result<()> {
    for remote in [2, 4] {
        let case = Case::new()?;
        let owner = case.pair()?;
        case.files(&[(2, MOVIE, b"old"), (4, "other", b"next")])?;
        let (first, cursor) = verified_overlap(&case, owner, false)?;
        let (winner, cancelled) = if remote == 2 {
            (first.as_str(), SECOND)
        } else {
            (SECOND, first.as_str())
        };
        let owner = case.start()?;
        assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
        let error = case.call(commit(winner)).unwrap_err();
        assert!(error.to_string().contains(cancelled), "{error}");
        assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert!(!case.local.join("other").try_exists()?);
        assert_eq!(
            case.status(op(cancelled, Step::Cancel))?,
            Outcome::Cancelled
        );
        drop(owner);
        let _owner = case.start()?;
        assert_eq!(case.status(prepare(winner, remote))?, Outcome::Verified);
        assert_eq!(case.status(commit(winner))?, Outcome::Committed);
        let (name, bytes): (_, &[u8]) = if remote == 2 {
            (MOVIE, b"old")
        } else {
            ("other", b"next")
        };
        assert_eq!(fs::read(case.local.join(name))?, bytes);
    }
    Ok(())
}

#[test]
fn existing_overlap_waits_for_manual_cancellation_before_resuming() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(2, MOVIE, b"old"), (4, "other", b"next")])?;
    let (first, cursor) = verified_overlap(&case, owner, false)?;
    let owner = case.start()?;
    assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(case.status(op(&first, Step::Inspect))?, Outcome::Verified);
    assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Cancelled);
    drop(owner);
    let _owner = case.start()?;
    let finished = case.call(rescan(2))?.operation.unwrap();
    assert_eq!(finished.request, first);
    assert_eq!(finished.outcome, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert!(!case.local.join("other").try_exists()?);
    Ok(())
}

#[test]
fn interrupted_rescan_cannot_invalidate_a_later_manual_download() -> io::Result<()> {
    for (phase, outcome) in [
        ("Intent", Outcome::Intent),
        ("Allocated", Outcome::Allocated),
        ("Verified", Outcome::Verified),
    ] {
        manual_after_rescan(phase, outcome)?;
    }
    Ok(())
}

fn manual_after_rescan(phase: &str, outcome: Outcome) -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(2, MOVIE, b"old"), (4, "other", b"next")])?;
    let request = crash_download(&case, owner, phase)?;
    let _owner = case.start()?;
    let snapshot = case.call(Command::Snapshot)?;
    let pending = snapshot.operation.unwrap();
    assert_eq!(pending.request, request);
    assert_eq!(pending.outcome, outcome);
    assert_eq!(case.status(prepare(&pending.request, 2))?, outcome);
    let error = case.call(prepare(SECOND, 4)).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Request {request} is pending in this folder pair. \
             Inspect the request before continuing. Cancel it if you no longer need it."
        )
    );
    assert_eq!(case.call(Command::Snapshot)?.cursor, snapshot.cursor);
    assert!(!case.root.join(format!("{SECOND}.stage")).try_exists()?);
    assert_eq!(
        case.status(op(&pending.request, Step::Cancel))?,
        Outcome::Cancelled
    );
    case.verify(SECOND, 4)?;
    case.call(rescan(2))?;
    assert_eq!(case.status(commit(SECOND))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join("other"))?, b"next");
    assert!(!case.local.join(MOVIE).try_exists()?);
    Ok(())
}

#[test]
fn a_download_with_the_inode_of_a_deleted_file_keeps_both_known() -> io::Result<()> {
    reused_stage_inode(false)?;
    reused_stage_inode(true)
}

fn reused_stage_inode(installed: bool) -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    case.files(&[(2, MOVIE, b"old"), (4, "other", b"next")])?;
    let second = crash_download(&case, owner, "Verified")?;
    let stage = case.root.join(format!("{second}.stage"));
    let inode = stage.metadata()?.ino();
    fs::remove_file(case.local.join(MOVIE))?;
    if installed {
        case.crash(case.start()?, "Installed", commit(&second))?;
    }
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let data: Vec<u8> = db
        .query_row("SELECT data FROM operations WHERE id=?1", [&first], |row| {
            row.get(0)
        })
        .unwrap();
    let files: Vec<u8> = db
        .query_row("SELECT files FROM directories", [], |row| row.get(0))
        .unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&data)?;
    let mut files: serde_json::Value = serde_json::from_slice(&files)?;
    let original = &mut record["outcome"]["Committed"];
    assert_eq!(*original, files["2"]);
    original["identity"] = inode.into();
    files["2"] = original.clone();
    db.execute(
        "UPDATE operations SET data=?1 WHERE id=?2",
        rusqlite::params![serde_json::to_vec(&record)?, first],
    )
    .unwrap();
    db.execute(
        "UPDATE directories SET files=?1",
        [serde_json::to_vec(&files)?],
    )
    .unwrap();
    drop(db);
    let owner = case.start()?;
    let done = if installed {
        Outcome::Recovered
    } else {
        Outcome::Committed
    };
    assert_eq!(case.status(commit(&second))?, done);
    let target = case.local.join("other");
    assert_eq!(fs::read(&target)?, b"next");
    assert_eq!(target.metadata()?.ino(), inode);
    assert!(!stage.try_exists()?);
    drop(owner);
    let _owner = case.start()?;
    assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
    assert!(!case.local.join(MOVIE).try_exists()?);
    assert_eq!(case.deleted()?, [Path::new(MOVIE)]);
    case.files(&[(2, MOVIE, b"newer"), (4, "other", b"next")])?;
    let newer = case.call(rescan(2))?.operation.expect("new version");
    assert_eq!(newer.outcome, Outcome::Committed);
    assert_eq!(newer.remote, 2);
    assert_ne!(newer.request, first);
    assert_ne!(newer.request, second);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"newer");
    assert_eq!(fs::read(target)?, b"next");
    assert!(case.plan()?.is_empty());
    Ok(())
}

fn verified_sibling(case: &Case, owner: Owner, first: &str, version: &[u8]) -> io::Result<Owner> {
    use sha2::{Digest, Sha256};
    use sync_core::planner::{Kind, Local, Remote, Verified, Version};

    drop(owner);
    let (request, id, name, bytes) = SIBLINGS[0];
    let files = [(2, MOVIE, version), (id, name, bytes)];
    case.files(&files)?;
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let (data, baseline): (Vec<u8>, u64) = db
        .query_row(
            "SELECT data,revision FROM operations JOIN directories USING(scope) WHERE id=?1",
            [first],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&data)?;
    // Explicit requests pin the baseline and both directory listings at preparation.
    let remote = files.map(|(id, name, bytes)| Remote {
        id,
        name: name.into(),
        kind: Kind::File(Some(Version::of(bytes))),
    });
    let local = case.local.join(MOVIE);
    let mut entries = Vec::new();
    if local.try_exists()? {
        entries.push(Local {
            name: MOVIE.into(),
            identity: Some(local.metadata()?.ino()),
            kind: Kind::File(Some(Verified::of(&fs::read(local)?))),
        });
    }
    record["baseline"] = baseline.into();
    let remote = std::collections::BTreeMap::from([(1, remote)]);
    let digest = |bytes: Vec<u8>| serde_json::to_value(Sha256::digest(bytes).as_slice());
    record["local"] = digest(serde_json::to_vec(&entries)?)?;
    record["remote"] = digest(serde_json::to_vec(&remote)?)?;
    save_siblings(&db, first, record, &SIBLINGS[..1])?;
    let owner = case.start()?;
    verify_saved(case, request, bytes)?;
    Ok(owner)
}

#[test]
fn removal_and_redownload_wait_for_an_unrelated_verified_request() -> io::Result<()> {
    for remembered in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let first = first_download(&case)?;
        let target = case.local.join(MOVIE);
        let original = fs::File::open(&target)?;
        fs::remove_file(&target)?;
        let version = if remembered {
            assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
            b"new"
        } else {
            b"old"
        };
        let owner = verified_sibling(&case, owner, &first, version)?;
        assert_ne!(
            original.metadata()?.ino(),
            case.root.join(format!("{SECOND}.stage")).metadata()?.ino()
        );
        drop(original);
        let cursor = case.call(Command::Snapshot)?.cursor;
        drop(owner);
        let _owner = case.start()?;
        assert_eq!(case.call(rescan(2))?.cursor, cursor);
        assert!(!target.try_exists()?);
        assert_eq!(case.status(commit(SECOND))?, Outcome::Committed);
        if remembered {
            assert_eq!(case.status(rescan(2))?, Outcome::Committed);
            assert_eq!(fs::read(target)?, b"new");
        } else {
            assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
            assert!(!target.try_exists()?);
        }
        assert_eq!(fs::read(case.local.join("other"))?, b"next");
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}

#[test]
fn rescan_does_not_stale_an_unrelated_verified_request() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    let _owner = verified_sibling(&case, owner, &first, b"new")?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert_eq!(case.status(commit(SECOND))?, Outcome::Committed);
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
    assert_eq!(fs::read(case.local.join("other"))?, b"next");
    Ok(())
}

#[test]
fn first_rescan_recovers_the_original_request_after_restart() -> io::Result<()> {
    for phase in ["Intent", "StageWritten", "Installed"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        case.crash(owner, phase, rescan(2))?;
        let owner = case.start()?;
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        if phase == "Installed" {
            assert!(
                !case.plan()?.is_empty(),
                "An installed file still needs its receipt."
            );
        }
        let result = case.call(rescan(2))?;
        finished(&case, phase, &result, &request)?;
        assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
        assert!(case.settled_plan()?.is_empty());
        drop(owner);
        let owner = case.start()?;
        assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
        assert!(case.settled_plan()?.is_empty());
        drop(owner);
        case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
        assert_eq!(
            case._fixture.finish()?.requests,
            [sync_testkit::api::VALIDATE; 3]
        );
    }
    Ok(())
}

fn interrupted_pairs() -> io::Result<Case> {
    let case = Case::new()?;
    let music = case.local.with_file_name("music");
    fs::create_dir(&music)?;
    let film = 42u64.to_be_bytes();
    let track = 42u64.to_le_bytes();
    case.files(&[(2, MOVIE, &film), (4, "Music/track.flac", &track)])?;
    let owner = case.start()?;
    let preview = case.call(Command::Preview {
        account: 7,
        revision: 1,
        config: format!(
            "{INITIAL}[folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'download'\n\
             [folders.7.pairs.music]\nlocal = {music:?}\nremote = 3\nmode = 'download'\n",
            case.local
        ),
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    case.call(Command::Apply { token })?;
    for marker in ["range-download", "resume-downloads", "interrupt-range"] {
        fs::write(case.root.join(marker), b"")?;
    }
    for pair in ["films", "music"] {
        let error = case
            .call(Command::RescanLocal {
                account: 7,
                revision: 2,
                name: pair.into(),
            })
            .unwrap_err();
        assert!(error.to_string().contains("interrupted range"), "{error}");
    }
    drop(owner);
    fs::remove_file(case.root.join("interrupt-range"))?;
    Ok(case)
}

#[test]
fn explicit_retry_wakes_only_the_exhausted_stream() -> io::Result<()> {
    let case = interrupted_pairs()?;
    let profile = Profile::open(&case.root)?;
    let mut requests = profile.interrupted_streams(7)?;
    assert_eq!(requests.len(), 2);
    if profile.operation(7, &requests[0])?.mapping.id == 4 {
        requests.reverse();
    }
    drop(profile);
    let film = &requests[0];
    let track = &requests[1];
    let clock = case.root.join("clock-ms");
    let fault = case.root.join("source-timeout");
    fs::write(&fault, [])?;
    for (attempt, time) in [(1, "10000"), (2, "20000"), (3, "30000")] {
        fs::write(&clock, time)?;
        let _owner = case.start()?;
        for id in &requests {
            let op = case.call(op(id, Step::Inspect))?.operation.unwrap();
            assert_eq!(op.retry.unwrap().attempts, attempt);
        }
    }
    fs::remove_file(fault)?;
    fs::write(&clock, "40000")?;
    let owner = case.start()?;
    assert_eq!(case.status(op(film, Step::Retry))?, Outcome::Allocated);
    wait(|| case.local.join(MOVIE).try_exists())?;
    assert_eq!(case.status(op(film, Step::Inspect))?, Outcome::Committed);
    let music = case.local.with_file_name("music").join("track.flac");
    assert_eq!(case.status(op(track, Step::Inspect))?, Outcome::Allocated);
    assert!(!music.try_exists()?);
    assert_eq!(case.status(op(track, Step::Retry))?, Outcome::Allocated);
    wait(|| music.try_exists())?;
    assert_eq!(case.status(op(track, Step::Inspect))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, 42u64.to_be_bytes());
    assert_eq!(fs::read(music)?, 42u64.to_le_bytes());
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0, 0, 3, 3]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn last_range_response_defers_the_other_pair_until_reset() -> io::Result<()> {
    use sync_testkit::api::{MUSIC_RANGE, RANGE, RangeLimit};
    let case = interrupted_pairs()?;
    let profile = Profile::open(&case.root)?;
    let requests = profile.interrupted_streams(7)?;
    assert_eq!(requests.len(), 2);
    let mut targets = [
        (case.local.join(MOVIE), RANGE, 42u64.to_be_bytes()),
        (
            case.local.with_file_name("music").join("track.flac"),
            MUSIC_RANGE,
            42u64.to_le_bytes(),
        ),
    ];
    if profile.operation(7, &requests[0])?.mapping.id == 4 {
        targets.reverse();
    }
    drop(profile);
    let [
        (first, first_route, first_bytes),
        (second, second_route, second_bytes),
    ] = targets;
    let stage = case.root.join(format!("{}.stage", requests[1]));
    let inode = stage.metadata()?.ino();
    let clock = case.root.join("clock-ms");
    fs::write(&clock, "159900")?;
    case._fixture
        .limit_next_range(RangeLimit::Last { reset: 160 });
    let owner = case.start()?;
    assert_eq!(
        case.status(op(&requests[0], Step::Inspect))?,
        Outcome::Committed
    );
    assert_eq!(fs::read(first)?, first_bytes);
    assert_eq!(
        case.status(op(&requests[1], Step::Inspect))?,
        Outcome::Allocated
    );
    assert!(!second.try_exists()?);
    assert_eq!(fs::read(stage)?, &second_bytes[..3]);
    let next = case.root.join("next-clock");
    fs::write(&next, "160000")?;
    fs::rename(next, clock)?;
    wait(|| second.try_exists())?;
    assert_eq!(
        case.status(op(&requests[1], Step::Inspect))?,
        Outcome::Committed
    );
    assert_eq!(second.metadata()?.ino(), inode);
    assert_eq!(fs::read(second)?, second_bytes);
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0, 0, 3, 3]);
    let routes: Vec<_> = record
        .requests
        .iter()
        .map(String::as_str)
        .filter(|r| [RANGE, MUSIC_RANGE].contains(r))
        .collect();
    assert_eq!(routes, [RANGE, MUSIC_RANGE, first_route, second_route]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn changed_film_length_does_not_block_music_recovery() -> io::Result<()> {
    use sync_testkit::api::{MUSIC_RANGE, RANGE};
    let case = interrupted_pairs()?;
    let film = 42u64.to_be_bytes();
    let track = 42u64.to_le_bytes();
    let profile = Profile::open(&case.root)?;
    let mut requests = profile.interrupted_streams(7)?;
    assert_eq!(requests.len(), 2);
    if profile.operation(7, &requests[0])?.mapping.id == 4 {
        requests.reverse();
    }
    drop(profile);
    let partial = case.root.join(format!("{}.stage", requests[0]));
    let inode = partial.metadata()?.ino();
    case.files(&[
        (2, MOVIE, b"changed length"),
        (4, "Music/track.flac", &track),
    ])?;
    let owner = case.start()?;
    assert_eq!(
        case.status(op(&requests[1], Step::Inspect))?,
        Outcome::Committed
    );
    assert_eq!(
        fs::read(case.local.with_file_name("music").join("track.flac"))?,
        track
    );
    assert_eq!(
        case.status(op(&requests[0], Step::Inspect))?,
        Outcome::Allocated
    );
    assert!(!case.local.join(MOVIE).try_exists()?);
    assert_eq!(fs::read(&partial)?, &film[..3]);
    drop(owner);
    case.files(&[(2, MOVIE, &film), (4, "Music/track.flac", &track)])?;
    let owner = case.start()?;
    assert_eq!(
        case.status(op(&requests[0], Step::Inspect))?,
        Outcome::Committed
    );
    assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
    assert_eq!(fs::read(case.local.join(MOVIE))?, film);
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0, 0, 3, 3]);
    let routes: Vec<_> = record
        .requests
        .iter()
        .map(String::as_str)
        .filter(|r| [RANGE, MUSIC_RANGE].contains(r))
        .collect();
    assert_eq!(routes, [RANGE, MUSIC_RANGE, MUSIC_RANGE, RANGE]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn folder_lost_during_resume_wakes_the_same_staged_download() -> io::Result<()> {
    resume_after_folder_loss(false)?;
    resume_after_folder_loss(true)
}

fn resume_after_folder_loss(nested: bool) -> io::Result<()> {
    use Outcome::{Ambiguous, Committed, Recovered, Staged};
    #[derive(Debug)]
    enum Timing {
        Later,
        BeforeRetryScheduled,
        ClockFault,
    }
    for (phase, expected, finished, timing) in [
        ("Staged", Staged, Committed, Timing::Later),
        ("BeforeInstall", Ambiguous, Recovered, Timing::Later),
        ("Staged", Staged, Committed, Timing::ClockFault),
        ("BeforeInstall", Ambiguous, Recovered, Timing::ClockFault),
        ("Staged", Staged, Committed, Timing::BeforeRetryScheduled),
        (
            "BeforeInstall",
            Ambiguous,
            Recovered,
            Timing::BeforeRetryScheduled,
        ),
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let bytes = 42u64.to_be_bytes();
        let early = matches!(timing, Timing::BeforeRetryScheduled);
        let (folder, movie) = if nested {
            let folder = case.local.join("Extras");
            fs::create_dir(&folder)?;
            (folder, "Extras/movie.mp4")
        } else {
            (case.local.clone(), MOVIE)
        };
        case.files(&[(2, movie, &bytes)])?;
        for marker in ["range-download", "resume-downloads", "interrupt-range"] {
            fs::write(case.root.join(marker), [])?;
        }
        assert!(
            case.call(rescan(2))
                .unwrap_err()
                .to_string()
                .contains("interrupted range")
        );
        let request = case.call(Command::Snapshot)?.operation.unwrap().request;
        drop(owner);
        fs::remove_file(case.root.join("interrupt-range"))?;
        let stage = case.root.join(format!("{request}.stage"));
        let inode = stage.metadata()?.ino();
        let clock = case.root.join("clock-ms");
        let advance = |value: &str| {
            let temp = case.root.join("next-clock");
            fs::write(&temp, value)?;
            fs::rename(temp, &clock)
        };
        advance("100000")?;
        case.hold(phase)?;
        let owner = case.spawn()?;
        case.paused(phase)?;
        let away = case.local.with_file_name("away");
        fs::rename(&folder, &away)?;
        let context = format!("{movie} at {phase} ({timing:?})");
        let restore = || -> io::Result<()> {
            assert!(away.is_dir(), "{context}");
            assert!(!away.join(MOVIE).try_exists()?, "{context}");
            assert!(!folder.try_exists()?, "{context}");
            if nested {
                assert!(!case.local.join(MOVIE).try_exists()?, "{context}");
            }
            fs::rename(&away, &folder)
        };
        let clock_fault = matches!(timing, Timing::ClockFault);
        advance(if clock_fault { "invalid" } else { "120000" })?;
        if early {
            case.hold("ResumeFailed")?;
            case.paused("ResumeFailed")?;
            restore()?;
        }
        case.release()?;
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            expected,
            "{phase}"
        );
        assert_eq!(fs::read(&stage)?, bytes);
        if clock_fault {
            advance("120000")?;
            case.call(Command::Snapshot)?;
            assert_eq!(case.status(op(&request, Step::Inspect))?, expected);
        }
        if !early {
            restore()?;
        }
        let file = case.local.join(movie);
        advance("149900")?;
        case.call(Command::Snapshot)?;
        assert_eq!(case.status(op(&request, Step::Inspect))?, expected);
        assert!(!file.try_exists()?);
        advance("150000")?;
        wait(|| file.try_exists())
            .map_err(|e| io::Error::other(format!("{phase}: {e} ({movie}, {timing:?})")))?;
        assert_eq!(case.status(op(&request, Step::Inspect))?, finished);
        assert_eq!(file.metadata()?.ino(), inode);
        assert_eq!(fs::read(file)?, bytes);
        if nested {
            assert!(!case.local.join(MOVIE).try_exists()?, "{context}");
        }
        drop(owner);
        let record = case._fixture.finish()?;
        assert_eq!(record.range_starts, [0, 3]);
        assert!(record.uploaded.is_empty());
    }
    Ok(())
}

#[test]
fn restored_drive_resumes_without_restart_or_reads_into_a_substitute() -> io::Result<()> {
    reconnect(Return::Ready)
}

#[test]
fn restored_drive_waits_for_the_other_pairs_quota() -> io::Result<()> {
    reconnect(Return::Limited)
}

#[test]
fn restored_drive_respects_stop_and_cancel_across_restart() -> io::Result<()> {
    reconnect(Return::Stopped)?;
    reconnect(Return::Cancelled)
}

enum Return {
    Ready,
    Limited,
    Stopped,
    Cancelled,
}

fn reconnect(state: Return) -> io::Result<()> {
    let case = interrupted_pairs()?;
    let profile = Profile::open(&case.root)?;
    let requests = profile.interrupted_streams(7)?;
    let request = requests
        .iter()
        .find(|id| profile.operation(7, id).unwrap().mapping.id == 2)
        .unwrap();
    drop(profile);
    let stage = case.root.join(format!("{request}.stage"));
    let inode = stage.metadata()?.ino();
    let film = 42u64.to_be_bytes();
    let music = case.local.with_file_name("music").join("track.flac");
    let away = case.local.with_file_name("away");
    let advance = |ms: u64| {
        let temp = case.root.join("next-clock");
        fs::write(&temp, ms.to_string())?;
        fs::rename(temp, case.root.join("clock-ms"))
    };
    advance(100_000)?;
    fs::rename(&case.local, &away)?;
    let limited = matches!(state, Return::Limited);
    if limited {
        case._fixture
            .limit_next_range(sync_testkit::api::RangeLimit::Last { reset: 190 });
    }
    let owner = case.start()?;
    assert_eq!(fs::read(music)?, 42u64.to_le_bytes());
    assert!(!case.local.try_exists()?);
    fs::create_dir(&case.local)?;
    advance(130_000)?;
    case.call(Command::Snapshot)?;
    assert_eq!(case.status(op(request, Step::Inspect))?, Outcome::Allocated);
    assert_eq!(fs::read(&stage)?, &film[..3]);
    fs::remove_dir(&case.local)?;
    let control = match state {
        Return::Stopped => Some(Command::Stop),
        Return::Cancelled => Some(op(request, Step::Cancel)),
        _ => None,
    };
    let saved = control.map(|command| case.call(command)).transpose()?;
    fs::rename(away, &case.local)?;
    let file = case.local.join(MOVIE);
    if let Some(saved) = saved {
        let stopped = matches!(state, Return::Stopped);
        assert_eq!(saved.stopped, stopped);
        advance(160_000)?;
        case.call(Command::Snapshot)?;
        assert_eq!(case.call(Command::Snapshot)?.cursor, saved.cursor);
        assert!(!file.try_exists()?);
        drop(owner);
        let owner = case.start()?;
        assert_eq!(case.call(Command::Snapshot)?.cursor, saved.cursor);
        assert_eq!(fs::read(&stage)?, &film[..3]);
        assert_eq!(stage.metadata()?.ino(), inode);
        assert!(!file.try_exists()?);
        if stopped {
            assert!(!case.call(Command::Start)?.stopped);
            wait(|| file.try_exists())?;
            assert_eq!(case.status(op(request, Step::Inspect))?, Outcome::Committed);
            assert_eq!(file.metadata()?.ino(), inode);
            assert_eq!(fs::read(file)?, film);
        } else {
            assert_eq!(case.status(op(request, Step::Inspect))?, Outcome::Cancelled);
        }
        drop(owner);
        let record = case._fixture.finish()?;
        let expected: &[usize] = if stopped { &[0, 0, 3, 3] } else { &[0, 0, 3] };
        assert_eq!(record.range_starts, expected);
        assert!(record.uploaded.is_empty());
        return Ok(());
    }
    let due = if limited { 190_000 } else { 160_000 };
    advance(due - 100)?;
    case.call(Command::Snapshot)?;
    assert_eq!(case.status(op(request, Step::Inspect))?, Outcome::Allocated);
    assert!(!file.try_exists()?);
    advance(due)?;
    wait(|| file.try_exists())?;
    assert_eq!(case.status(op(request, Step::Inspect))?, Outcome::Committed);
    assert_eq!(file.metadata()?.ino(), inode);
    assert_eq!(fs::read(file)?, film);
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.range_starts, [0, 0, 3, 3]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn startup_resumes_the_other_stream_when_the_first_drive_is_missing() -> io::Result<()> {
    use sync_testkit::api::{MUSIC_RANGE, RANGE, Record};
    let check = |phase: &str, record: Record, expected: &[(&str, usize)]| {
        let routes = record
            .requests
            .iter()
            .map(String::as_str)
            .filter(|route| [RANGE, MUSIC_RANGE].contains(route))
            .collect::<Vec<_>>();
        assert_eq!(
            routes.len(),
            record.range_starts.len(),
            "{phase}: {routes:?}"
        );
        let reads = routes
            .into_iter()
            .zip(record.range_starts)
            .collect::<Vec<_>>();
        assert_eq!(reads, expected, "{phase}");
        assert!(record.uploaded.is_empty(), "{phase}");
    };
    let case = interrupted_pairs()?;
    let fresh_server = || -> io::Result<Fixture> {
        let fixture = Fixture::start(42)?;
        fs::write(case.root.join("endpoint"), &fixture.address)?;
        fs::write(case.root.join("credential"), &fixture.token)?;
        Ok(fixture)
    };
    let music = case.local.with_file_name("music");
    let away = case.local.with_file_name("away");
    let film = 42u64.to_be_bytes();
    let track = 42u64.to_le_bytes();
    let profile = Profile::open(&case.root)?;
    let requests = profile.interrupted_streams(7)?;
    assert_eq!(requests.len(), 2);
    let mut pairs = [
        (&case.local, MOVIE, film, RANGE),
        (&music, "track.flac", track, MUSIC_RANGE),
    ];
    if profile.operation(7, &requests[0])?.mapping.id == 4 {
        pairs.reverse();
    }
    drop(profile);
    let [
        (missing, leaf, original, first),
        (available, name, other, second),
    ] = pairs;
    let stage = case.root.join(format!("{}.stage", requests[0]));
    let inode = stage.metadata()?.ino();
    fs::rename(missing, &away)?;
    let absent = fresh_server()?;
    let owner = case.start()?;
    assert_eq!(
        case.status(op(&requests[1], Step::Inspect))?,
        Outcome::Committed
    );
    assert_eq!(fs::read(available.join(name))?, other);
    assert!(!missing.try_exists()?);
    assert_eq!(fs::read(&stage)?, &original[..3]);
    drop(owner);
    check("drive absent", absent.finish()?, &[(second, 3)]);
    fs::rename(away, missing)?;
    let restored = fresh_server()?;
    let owner = case.start()?;
    assert_eq!(
        case.status(op(&requests[0], Step::Inspect))?,
        Outcome::Committed
    );
    assert_eq!(fs::read(missing.join(leaf))?, original);
    assert_eq!(missing.join(leaf).metadata()?.ino(), inode);
    assert_eq!(fs::read(available.join(name))?, other);
    drop(owner);
    check("drive restored", restored.finish()?, &[(first, 3)]);
    check(
        "initial prefixes",
        case._fixture.finish()?,
        &[(RANGE, 0), (MUSIC_RANGE, 0)],
    );
    Ok(())
}

#[test]
fn missing_pair_keeps_its_stage_while_another_pair_finishes_after_restart() -> io::Result<()> {
    let case = Case::new()?;
    let music = case.local.with_file_name("music");
    let away = case.local.with_file_name("away");
    fs::create_dir(&music)?;
    case.files(&[(2, MOVIE, b"film"), (4, "Music/track.flac", b"music")])?;
    let replica = fs::read(case.root.join("replica.json"))?;
    let owner = case.start()?;
    let preview = case.call(Command::Preview {
        account: 7,
        revision: 1,
        config: format!(
            "{INITIAL}[folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'download'\n\
             [folders.7.pairs.music]\nlocal = {music:?}\nremote = 3\nmode = 'download'\n",
            case.local
        ),
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    assert_eq!(case.call(Command::Apply { token })?.revision, 2);
    let film = crash_download(&case, owner, "Staged")?;
    let stage = case.root.join(format!("{film}.stage"));
    let inode = stage.metadata()?.ino();
    fs::rename(&case.local, &away)?;
    let owner = case.start()?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    for command in [op(&film, Step::Verify), rescan(2)] {
        let error = case.call(command).unwrap_err();
        assert!(
            error.to_string().contains("Reconnect the original folder"),
            "{error}"
        );
    }
    assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
    let song = case
        .call(Command::RescanLocal {
            account: 7,
            revision: 2,
            name: "music".into(),
        })?
        .operation
        .expect("music download");
    assert_eq!(song.remote, 4);
    assert_eq!(song.outcome, Outcome::Committed);
    let track = music.join("track.flac");
    assert_eq!(fs::read(&track)?, b"music");
    assert!(!case.local.try_exists()?);
    assert_eq!(case.status(op(&film, Step::Inspect))?, Outcome::Staged);
    assert_eq!(fs::read(&stage)?, b"film");
    drop(owner);
    fs::rename(&away, &case.local)?;
    let owner = case.start()?;
    let resumed = case.call(rescan(2))?.operation.expect("film download");
    assert_eq!(resumed.request, film);
    assert_eq!(resumed.outcome, Outcome::Committed);
    let cursor = case.call(Command::Snapshot)?.cursor;
    drop(owner);
    let owner = case.start()?;
    for name in ["films", "music"] {
        let snapshot = case.call(Command::RescanLocal {
            account: 7,
            revision: 2,
            name: name.into(),
        })?;
        assert!(snapshot.operation.is_none());
        assert_eq!(snapshot.cursor, cursor);
        let snapshot = case.call(Command::Plan {
            account: 7,
            name: name.into(),
        })?;
        assert!(snapshot.folders.unwrap().plan.unwrap().items.is_empty());
    }
    drop(owner);
    assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"film");
    assert_eq!(fs::read(track)?, b"music");
    assert_eq!(fs::read(case.root.join("replica.json"))?, replica);
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [sync_testkit::api::VALIDATE; 4]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn removed_download_follows_the_file_and_only_new_bytes_return() -> io::Result<()> {
    removed_download(b"old", b"\0\xff\x80", false)
}

#[test]
fn streamed_rescan_requests_only_the_new_version_after_a_removal() -> io::Result<()> {
    removed_download(&41u64.to_be_bytes(), &42u64.to_be_bytes(), true)
}

fn removed_download(old: &[u8], new: &[u8], streamed: bool) -> io::Result<()> {
    use sync_testkit::api::{RANGE, VALIDATE};
    assert_eq!(old.len(), new.len());
    let case = Case::new()?;
    let owner = case.pair()?;
    case.files(&[(2, MOVIE, old)])?;
    first_download(&case)?;
    let original = case.local.join(MOVIE);
    assert_eq!(fs::read(&original)?, old);
    fs::remove_file(&original)?;
    let marker = case.root.join("range-download");
    if streamed {
        fs::write(&marker, b"")?;
    }
    let before = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.deleted()?, [Path::new(MOVIE)]);
    assert_eq!(case.call(Command::Snapshot)?.cursor, before);
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.deleted()?, [Path::new(MOVIE)]);
    let event = case.call(rescan(2))?;
    assert_eq!(event.operation.unwrap().outcome, Outcome::RemovedLocally);
    let mut removed = event.cursor;
    assert_eq!(removed, before + 1);
    assert!(case.plan()?.is_empty());
    assert_eq!(case.deleted()?, [Path::new(MOVIE)]);
    assert_eq!(case.call(rescan(2))?.cursor, removed);
    drop(owner);
    let owner = case.start()?;
    fs::create_dir(case.local.join("Extras"))?;
    let renamed = "renamed.mp4";
    let moved = "Extras/renamed.mp4";
    let remote = case.root.join("replica.json");
    if !streamed {
        for id in [3, 2] {
            case.files(&[(id, MOVIE, old)])?;
            assert!(case.plan()?.is_empty());
            removed += 1;
            assert_eq!(case.call(rescan(2))?.cursor, removed);
        }
    }
    for name in [MOVIE, renamed, moved] {
        case.files(&[(2, name, old)])?;
        let replica = fs::read(&remote)?;
        assert!(case.plan()?.is_empty(), "{name}");
        assert_eq!(case.call(rescan(2))?.cursor, removed);
        assert!(case.call(prepare(SECOND, 2)).is_err());
        assert!(!case.local.join(name).try_exists()?);
        assert_eq!(fs::read(&remote)?, replica);
    }
    case.files(&[(2, moved, new)])?;
    let replica = fs::read(&remote)?;
    assert_eq!(
        case.plan()?,
        [sync_client::PlanItem {
            path: moved.into(),
            remote: Some(2),
            action: Action::Download,
        }]
    );
    let target = case.local.join(moved);
    assert!(!target.try_exists()?);
    let (a, b) = thread::scope(|scope| {
        let first = scope.spawn(|| case.call(rescan(2)));
        let second = scope.spawn(|| case.call(rescan(2)));
        (first.join().unwrap(), second.join().unwrap())
    });
    let (a, b) = (a?, b?);
    assert_eq!(a.cursor, b.cursor);
    assert_ne!(a.operation.is_some(), b.operation.is_some());
    let applied = a.operation.or(b.operation).unwrap();
    assert_eq!(applied.outcome, Outcome::Committed);
    assert_eq!(applied.local, moved);
    let installed = target.metadata()?.ino();
    drop(owner);
    let owner = case.start()?;
    assert!(case.plan()?.is_empty());
    assert_eq!(case.call(rescan(2))?.cursor, a.cursor);
    assert_eq!(target.metadata()?.ino(), installed);
    assert_eq!(fs::read(&target)?, new);
    assert!(!original.try_exists()? && !case.local.join(renamed).try_exists()?);
    assert_eq!(fs::read(&remote)?, replica);
    drop(owner);
    let db = Connection::open_with_flags(
        case.root.join("runtime.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let count: u64 = db
        .query_row("SELECT count(*) FROM operations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, if streamed { 3 } else { 5 });
    let record = case._fixture.finish()?;
    assert!(record.uploaded.is_empty());
    if streamed {
        assert_eq!(
            record.requests,
            [VALIDATE, VALIDATE, VALIDATE, RANGE, VALIDATE]
        );
        assert_eq!(record.range_starts, [0]);
    } else {
        assert_eq!(record.requests, [VALIDATE; 4]);
    }
    Ok(())
}

#[test]
fn a_download_into_a_new_folder_does_not_hide_a_removal() -> io::Result<()> {
    let case = Case::new()?;
    let _owner = case.pair()?;
    let other = "b.mp4";
    let moved = "Extras/movie.mp4";
    let first = first_download(&case)?;
    case.files(&[(2, MOVIE, b"old"), (3, other, b"other")])?;
    let second = case.call(rescan(2))?.operation.expect("second download");
    assert_eq!(second.outcome, Outcome::Committed);
    assert_eq!(second.remote, 3);
    assert_ne!(second.request, first);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert_eq!(fs::read(case.local.join(other))?, b"other");
    assert!(case.plan()?.is_empty());
    fs::remove_file(case.local.join(MOVIE))?;
    assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
    case.files(&[(2, moved, b"new"), (3, other, b"other")])?;
    fs::remove_file(case.local.join(other))?;
    let download = sync_client::PlanItem {
        path: moved.into(),
        remote: Some(2),
        action: Action::Download,
    };
    assert!(case.plan()?.contains(&download));
    assert_eq!(case.deleted()?, [Path::new(other)]);
    let result = case.call(rescan(2))?;
    assert_eq!(result.operation.unwrap().local, moved);
    assert_eq!(fs::read(case.local.join(moved))?, b"new");
    assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
    assert!(!case.local.join(other).try_exists()?);
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn only_a_complete_current_scan_on_the_bound_root_can_remember_absence() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    let movie = case.local.join(MOVIE);
    let moved = case.local.join("sub/moved");
    fs::create_dir(case.local.join("sub"))?;
    fs::rename(&movie, &moved)?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    let config = case.root.join("config.toml");
    let text = fs::read_to_string(&config)?;
    let empty = case.root.join("empty");
    fs::create_dir(&empty)?;
    let local = case.local.to_str().expect("a path");
    let elsewhere = text.replace(local, empty.to_str().expect("a path"));
    assert_ne!(elsewhere, text);
    for edit in [Some(elsewhere), Some(format!("{text}exclude = [\n")), None] {
        match &edit {
            Some(edit) => fs::write(&config, edit)?,
            None => fs::remove_file(&config)?,
        }
        assert_eq!(case.call(rescan(2))?.cursor, cursor, "{edit:?}");
    }
    fs::write(&config, &text)?;
    fs::remove_dir(empty)?;
    let saved = case.root.join("saved");
    fs::rename(&moved, &saved)?;
    fs::write(&movie, b"replacement")?;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(fs::read(&movie)?, b"replacement");
    fs::remove_file(&movie)?;
    fs::remove_file(&saved)?;
    let away = case.root.join("away");
    fs::rename(&case.local, &away)?;
    assert!(case.call(rescan(2)).is_err());
    assert!(!case.local.try_exists()?);
    fs::create_dir(&case.local)?;
    fs::copy(
        away.join(".putio-sync-root"),
        case.local.join(".putio-sync-root"),
    )?;
    assert!(case.call(rescan(2)).is_err());
    fs::rename(&case.local, case.root.join("substitute"))?;
    fs::rename(away, &case.local)?;
    assert!(case.call(rescan(1)).is_err());
    assert!(
        case.call(Command::RescanLocal {
            account: 8,
            revision: 2,
            name: "films".into()
        })
        .is_err()
    );
    case.files(&[])?;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    case.files(&[(2, MOVIE, b"old")])?;
    let deep = case.local.join("too-deep");
    fs::create_dir_all(deep.join("a/".repeat(64)))?;
    assert!(case.call(rescan(2)).is_err());
    fs::remove_dir_all(deep)?;
    let timeout = case.root.join("source-timeout");
    fs::write(&timeout, [])?;
    assert!(case.call(rescan(2)).is_err());
    fs::remove_file(timeout)?;
    assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
    drop(owner);
    let mut profile = Profile::open(&case.root)?;
    for complete in [false, true] {
        let source = || {
            let catalog = Catalog::new(
                7,
                [
                    Entry {
                        id: FileId::new(1),
                        parent: FileId::ROOT,
                        name: "Films".into(),
                        directory: true,
                        version: None,
                    },
                    Entry {
                        id: FileId::new(2),
                        parent: FileId::new(1),
                        name: MOVIE.into(),
                        directory: false,
                        version: None,
                    },
                ],
            )?;
            if complete {
                Source::new(
                    catalog.with_complete_trees(&[FileId::new(1)])?,
                    Default::default(),
                )
            } else {
                Source::new(catalog, [(2, b"old".to_vec())].into())
            }
        };
        let result =
            profile.rescan_local(7, 2, "films", std::time::SystemTime::now(), source, |_| {
                Ok(())
            });
        if complete {
            assert!(result?.is_none());
        } else {
            assert!(result.is_err());
        }
        assert_eq!(profile.runtime()?.0, cursor);
    }
    drop(profile);
    let _restart = case.start()?;
    assert_eq!(case.deleted()?, [Path::new(MOVIE)]);
    assert_eq!(case.call(rescan(2))?.cursor, cursor + 1);
    for name in [MOVIE, "MOVIE.MP4"] {
        case.files(&[(3, name, b"old")])?;
        assert_eq!(case.call(rescan(2))?.cursor, cursor + 2);
        assert!(case.plan()?.is_empty());
        assert!(!movie.try_exists()? && !case.local.join("movie-3.mp4").try_exists()?);
    }
    Ok(())
}

fn configure(case: &Case, revision: u64, name: &str, mode: &str, extra: &str) -> io::Result<u64> {
    let config = format!(
        "{INITIAL}[folders.7.pairs.{name}]\nlocal = {:?}\nremote = 1\nmode = '{mode}'\n{extra}",
        case.local
    );
    let snapshot = case.call(Command::Preview {
        account: 7,
        revision,
        config,
    })?;
    let token = snapshot.folders.unwrap().preview.unwrap().token;
    Ok(case.call(Command::Apply { token })?.revision)
}

#[test]
fn exclusions_modes_and_pair_identity_do_not_share_removals() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    fs::remove_file(case.local.join(MOVIE))?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    let revision = configure(&case, 2, "films", "download", "exclude = ['*.mp4']\n")?;
    assert!(case.plan()?.is_empty());
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    let revision = configure(&case, revision, "films", "two-way", "")?;
    assert!(case.call(rescan(revision)).is_err());
    assert_eq!(case.plan()?[0].action, Action::ReviewMissingLocal);
    let revision = configure(&case, revision, "films", "download", "")?;
    assert_eq!(case.call(rescan(revision))?.cursor, cursor + 1);
    drop(owner);
    let _restart = case.start()?;
    assert!(case.plan()?.is_empty());
    let revision = configure(&case, revision, "films", "two-way", "")?;
    assert_eq!(case.plan()?[0].action, Action::Download);
    configure(&case, revision, "elsewhere", "download", "")?;
    let plan = case.call(Command::Plan {
        account: 7,
        name: "elsewhere".into(),
    })?;
    assert_eq!(
        plan.folders.unwrap().plan.unwrap().items[0].action,
        Action::Download
    );
    Ok(())
}

#[test]
fn two_way_receipts_cannot_authorize_a_removal_after_switching_modes() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    fs::remove_file(case.local.join(MOVIE))?;
    let revision = configure(&case, 2, "films", "download", "")?;
    drop(owner);
    let _owner = case.start()?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    assert_eq!(case.plan()?[0].action, Action::ReviewMissingLocal);
    Ok(())
}

#[test]
fn a_legacy_receipt_without_mode_evidence_stays_read_only() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    drop(owner);
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let record: Vec<u8> = db
        .query_row("SELECT data FROM operations", [], |row| row.get(0))
        .unwrap();
    let mut record: serde_json::Value = serde_json::from_slice(&record)?;
    let fields = record.as_object_mut().unwrap();
    fields.remove("download").unwrap();
    fields.remove("subfolder").unwrap();
    db.execute(
        "UPDATE operations SET data=?1",
        [serde_json::to_vec(&record)?],
    )
    .unwrap();
    drop(db);
    let _owner = case.start()?;
    assert!(case.plan()?.is_empty());
    fs::remove_file(case.local.join(MOVIE))?;
    assert_eq!(case.call(rescan(2))?.cursor, cursor);
    assert_eq!(case.plan()?[0].action, Action::ReviewMissingLocal);
    Ok(())
}

#[test]
fn nested_exclusion_preserves_both_edits_across_restart_and_rescan() -> io::Result<()> {
    use sync_testkit::api::VALIDATE;

    let case = Case::new()?;
    let owner = case.pair()?;
    let movie = "Extras/movie.mp4";
    fs::create_dir(case.local.join("Extras"))?;
    case.files(&[(2, movie, b"old")])?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    let target = case.local.join(movie);
    let inode = target.metadata()?.ino();
    let cursor = case.call(Command::Snapshot)?.cursor;
    let revision = configure(&case, 2, "films", "download", "exclude = ['Extras/**']\n")?;
    drop(owner);
    assert_eq!(fs::read(&target)?, b"old");
    fs::write(&target, b"one")?;
    case.files(&[(2, movie, b"two")])?;
    let replica = case.root.join("replica.json");
    let remote = fs::read(&replica)?;
    let unchanged = || -> io::Result<()> {
        assert_eq!(target.metadata()?.ino(), inode);
        assert_eq!(fs::read(&target)?, b"one");
        assert_eq!(fs::read(&replica)?, remote);
        Ok(())
    };
    let owner = case.start()?;
    assert!(case.plan()?.is_empty());
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    unchanged()?;
    let revision = configure(&case, revision, "films", "download", "")?;
    let conflict = [sync_client::PlanItem {
        path: movie.into(),
        remote: Some(2),
        action: Action::Conflict,
    }];
    assert_eq!(case.settled_plan()?, conflict);
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    unchanged()?;
    drop(owner);
    let owner = case.start()?;
    assert_eq!(case.settled_plan()?, conflict);
    unchanged()?;
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE; 3]);
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn nested_exclusion_or_a_replaced_parent_cannot_confirm_absence() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let folder = case.local.join("Extras");
    let movie = "Extras/movie.mp4";
    fs::create_dir(&folder)?;
    case.files(&[(2, movie, b"old")])?;
    first_download(&case)?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    fs::remove_file(case.local.join(movie))?;
    let revision = configure(&case, 2, "films", "download", "exclude = ['Extras/**']\n")?;
    drop(owner);
    let _owner = case.start()?;
    assert!(case.plan()?.is_empty());
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    let revision = configure(&case, revision, "films", "download", "")?;
    let saved = case.root.join("original");
    fs::rename(&folder, &saved)?;
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    assert!(!folder.try_exists()?);
    fs::create_dir(&folder)?;
    assert_eq!(case.call(rescan(revision))?.cursor, cursor);
    fs::remove_dir(&folder)?;
    fs::rename(saved, &folder)?;
    assert_eq!(case.status(rescan(revision))?, Outcome::RemovedLocally);
    case.files(&[(2, MOVIE, b"old")])?;
    assert!(case.plan()?.is_empty());
    case.files(&[(2, MOVIE, b"new")])?;
    assert_eq!(case.status(rescan(revision))?, Outcome::Committed);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn moving_a_nested_parent_before_install_keeps_the_stage_private() -> io::Result<()> {
    for (phase, replacing, substitute) in [
        ("BeforeBackup", true, Substitute::Copy),
        ("BeforeBackup", true, Substitute::Original),
        ("BeforeInstall", false, Substitute::Empty),
        ("BeforeInstall", true, Substitute::Empty),
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let parent = case.local.join("Extras");
        let away = case.local.with_file_name("away");
        fs::create_dir(&parent)?;
        let nested = "Extras/movie.mp4";
        if replacing {
            case.files(&[(2, nested, b"old")])?;
            assert_eq!(case.status(rescan(2))?, Outcome::Committed);
        }
        case.files(&[(2, nested, b"new")])?;
        let old = replacing
            .then(|| parent.join(MOVIE).metadata().map(|m| m.ino()))
            .transpose()?;
        case.hold(phase)?;
        thread::scope(|scope| -> io::Result<()> {
            let result = scope.spawn(|| case.call(rescan(2)));
            case.paused(phase)?;
            fs::rename(&parent, &away)?;
            fs::create_dir(&parent)?;
            substitute.populate(&away, &parent)?;
            case.release()?;
            assert!(result.join().unwrap().is_err());
            Ok(())
        })?;
        let operation = case.call(Command::Snapshot)?.operation.unwrap();
        assert_eq!(operation.outcome, Outcome::Ambiguous);
        let request = operation.request;
        if phase == "BeforeBackup" {
            assert!(!case.root.join(format!("{request}.previous")).try_exists()?);
        }
        substitute.check(&away, &parent, old)?;
        let stage = case.root.join(format!("{request}.stage"));
        let inode = stage.metadata()?.ino();
        assert_eq!(fs::read(&stage)?, b"new");
        drop(owner);
        fs::rename(&parent, case.root.join("substitute"))?;
        fs::rename(away, &parent)?;
        let _owner = case.start()?;
        case.settled_plan()?;
        let saved = case.call(rescan(2))?.operation.unwrap();
        assert_eq!(saved.request, request);
        assert_eq!(saved.outcome, Outcome::Committed);
        assert_eq!(parent.join(MOVIE).metadata()?.ino(), inode);
        assert_eq!(fs::read(parent.join(MOVIE))?, b"new");
    }
    Ok(())
}

#[test]
fn nested_refresh_waits_for_the_original_parent_after_backup() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let parent = case.local.join("Extras");
    let nested = "Extras/movie.mp4";
    fs::create_dir(&parent)?;
    case.files(&[(2, nested, b"old")])?;
    assert_eq!(case.status(rescan(2))?, Outcome::Committed);
    case.files(&[(2, nested, b"new")])?;
    case.crash(owner, "Backup", rescan(2))?;
    let original = case.root.join("original");
    fs::rename(&parent, &original)?;
    let owner = case.start()?;
    let before = case.call(Command::Snapshot)?;
    let request = before.operation.unwrap().request;
    let backup = case.root.join(format!("{request}.previous"));
    let stage = case.root.join(format!("{request}.stage"));
    for replaced in [false, true] {
        if replaced {
            fs::create_dir(&parent)?;
        }
        assert!(case.call(rescan(2)).is_err());
        assert_eq!(case.call(Command::Snapshot)?.cursor, before.cursor);
        assert_eq!(fs::read(&backup)?, b"old");
        assert_eq!(fs::read(&stage)?, b"new");
        assert_eq!(parent.try_exists()?, replaced);
        assert!(!parent.join(MOVIE).try_exists()?);
        assert!(!original.join(MOVIE).try_exists()?);
    }
    fs::rename(&parent, case.root.join("replacement"))?;
    fs::rename(original, &parent)?;
    let result = case.call(rescan(2))?;
    let op = result.operation.unwrap();
    assert_eq!(op.request, request);
    assert_eq!(op.outcome, Outcome::Committed);
    drop(owner);
    let _owner = case.start()?;
    assert_eq!(case.call(rescan(2))?.cursor, result.cursor);
    assert_eq!(fs::read(parent.join(MOVIE))?, b"new");
    assert_eq!(fs::read(backup)?, b"old");
    assert!(!stage.try_exists()?);
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn interrupted_nested_download_leaves_a_moved_folder_alone() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    fs::remove_file(case.local.join(MOVIE))?;
    assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
    let parent = case.local.join("Extras");
    let moved = "Extras/movie.mp4";
    fs::create_dir(&parent)?;
    case.files(&[(2, moved, b"new")])?;
    case.crash(owner, "Installed", rescan(2))?;
    let original = case.root.join("original");
    fs::rename(&parent, &original)?;
    fs::create_dir(&parent)?;
    fs::write(parent.join(MOVIE), b"editor")?;
    let _owner = case.start()?;
    let request = case.call(Command::Snapshot)?.operation.unwrap().request;
    case.call(rescan(2))?;
    assert_eq!(
        case.status(op(&request, Step::Inspect))?,
        Outcome::Cancelled
    );
    assert_eq!(fs::read(parent.join(MOVIE))?, b"editor");
    assert_eq!(fs::read(original.join(MOVIE))?, b"new");
    Ok(())
}

#[test]
fn interrupted_create_and_private_backup_are_never_local_removals() -> io::Result<()> {
    check_interrupted_create(Replacement::Manual)?;
    check_interrupted_create(Replacement::Automatic)
}

fn check_interrupted_create(mode: Replacement) -> io::Result<()> {
    for replace in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        if replace {
            first_download(&case)?;
            case.files(&[(2, MOVIE, b"new")])?;
        }
        let phase = if replace { "Backup" } else { "Installed" };
        let request = match mode {
            Replacement::Manual => {
                case.verify(SECOND, 2)?;
                case.crash(owner, phase, commit(SECOND))?;
                SECOND.to_owned()
            }
            Replacement::Automatic => crash_download(&case, owner, phase)?,
        };
        let path = case.local.join(MOVIE);
        let stage = case.root.join(format!("{request}.stage"));
        let backup = case.root.join(format!("{request}.previous"));
        if replace {
            assert!(!path.try_exists()?);
            assert_eq!(fs::read(&stage)?, b"new");
            assert_eq!(fs::read(&backup)?, b"old");
        } else {
            assert_eq!(fs::read(&path)?, b"old");
            assert!(!stage.try_exists()?);
            assert!(!backup.try_exists()?);
            fs::remove_file(&path)?;
        }
        case.files(&[(2, MOVIE, b"old")])?;
        if !replace && matches!(mode, Replacement::Automatic) {
            fs::write(case.root.join("clock-ms"), "100000")?;
        }
        let _restart = case.start()?;
        let cursor = case.call(Command::Snapshot)?.cursor;
        let scan = case.call(rescan(2));
        match mode {
            Replacement::Manual => {
                assert_eq!(scan?.cursor, cursor);
                assert_eq!(
                    case.status(op(&request, Step::Inspect))?,
                    Outcome::Ambiguous
                );
                assert_eq!(
                    case.status(op(&request, Step::Rollback))?,
                    Outcome::RolledBack
                );
                if !replace {
                    // A rollback is a request by the user, like a cancel. It records no removal.
                    assert_eq!(case.plan()?, []);
                    assert_eq!(case.deleted()?, [PathBuf::from(MOVIE)]);
                    let before = case.call(Command::Snapshot)?;
                    assert_eq!(case.call(rescan(2))?.cursor, before.cursor);
                    let latest = before.operation.map(|op| op.outcome);
                    assert_eq!(latest, Some(Outcome::RolledBack));
                    case.call(Command::RestoreDeleted {
                        account: 7,
                        name: "films".into(),
                        remote: 2,
                    })?;
                }
            }
            Replacement::Automatic => {
                if replace {
                    assert!(scan?.operation.is_none());
                } else {
                    assert_refusal(scan, "Its unfinished file disappeared or changed.");
                    let pending = case.call(Command::Snapshot)?.operation.unwrap();
                    assert_ne!(pending.request, request);
                    let due = pending.retry.unwrap().after;
                    let millis = due
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis();
                    fs::write(case.root.join("clock-ms"), (millis + 1).to_string())?;
                }
                assert_eq!(
                    case.status(op(&request, Step::Inspect))?,
                    Outcome::Cancelled
                );
                assert_refusal(
                    case.call(op(&request, Step::Rollback)),
                    "Only interrupted local commits can roll back.",
                );
            }
        }
        assert!(!backup.try_exists()?);
        if replace {
            assert_eq!(fs::read(&stage)?, b"new");
            assert_eq!(fs::read(&path)?, b"old");
            assert!(case.settled_plan()?.is_empty());
            assert!(case.deleted()?.is_empty());
        } else {
            assert!(!path.try_exists()?);
            assert!(case.deleted()?.is_empty());
            assert_eq!(case.plan()?[0].action, Action::Download);
            assert_eq!(case.status(rescan(2))?, Outcome::Committed);
            assert_eq!(fs::read(&path)?, b"old");
        }
    }
    Ok(())
}

#[test]
fn removal_rechecks_late_edits_and_survives_a_lost_reply() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let first = first_download(&case)?;
    let target = case.local.join(MOVIE);
    fs::remove_file(&target)?;
    let cursor = case.call(Command::Snapshot)?.cursor;
    for (phase, local) in [
        ("ConfirmingRemoval", false),
        ("ConfirmingRemoval", true),
        ("Recording", false),
        ("Recording", true),
    ] {
        case.hold(phase)?;
        thread::scope(|scope| -> io::Result<()> {
            let reply = scope.spawn(|| case.call(rescan(2)));
            case.paused(phase)?;
            if local {
                fs::write(&target, b"edit")?;
            } else {
                case.files(&[(2, MOVIE, b"new")])?;
            }
            case.release()?;
            assert_eq!(reply.join().unwrap().is_err(), !local);
            Ok(())
        })?;
        assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
        if local {
            assert_eq!(fs::read(&target)?, b"edit");
            fs::remove_file(&target)?;
        } else {
            case.files(&[(2, MOVIE, b"old")])?;
        }
    }
    case.crash(owner, "Recording", rescan(2))?;
    let owner = case.start()?;
    assert_eq!(case.deleted()?, [Path::new(MOVIE)]);
    assert_eq!(case.call(Command::Snapshot)?.cursor, cursor);
    case.crash(owner, "Removed", rescan(2))?;
    let _owner = case.start()?;
    assert!(case.plan()?.is_empty());
    assert_eq!(case.call(rescan(2))?.cursor, cursor + 1);
    assert!(!target.try_exists()?);
    assert_eq!(case.status(commit(&first))?, Outcome::Committed);
    Ok(())
}

#[test]
fn changed_version_is_exclusive_and_a_lost_commit_does_not_download_again() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    let target = case.local.join(MOVIE);
    fs::remove_file(&target)?;
    let removed = case.call(rescan(2))?.cursor;
    case.files(&[(2, MOVIE, b"new")])?;
    fs::write(&target, b"edit")?;
    assert_eq!(case.call(rescan(2))?.cursor, removed);
    assert_eq!(fs::read(&target)?, b"edit");
    fs::rename(&target, case.local.join("preserved"))?;
    case.crash(owner, "Committed", rescan(2))?;
    let inode = target.metadata()?.ino();
    let _owner = case.start()?;
    let snapshot = case.call(Command::Snapshot)?;
    assert_eq!(snapshot.operation.unwrap().outcome, Outcome::Committed);
    assert_eq!(case.call(rescan(2))?.cursor, snapshot.cursor);
    assert_eq!(target.metadata()?.ino(), inode);
    assert_eq!(fs::read(&target)?, b"new");
    assert!(case.plan()?.is_empty());
    fs::remove_file(&target)?;
    assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
    assert!(case.plan()?.is_empty());
    assert_eq!(fs::read(case.local.join("preserved"))?, b"edit");
    Ok(())
}

#[test]
fn rescan_resumes_only_its_own_interrupted_download() -> io::Result<()> {
    for phase in [
        "Intent",
        "Allocated",
        "StageWritten",
        "Staged",
        "Verified",
        "Ambiguous",
        "Publishing",
        "BeforeInstall",
        "Installed",
        "Recording",
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        first_download(&case)?;
        let target = case.local.join(MOVIE);
        fs::remove_file(&target)?;
        assert_eq!(case.status(rescan(2))?, Outcome::RemovedLocally);
        case.files(&[(2, MOVIE, b"new")])?;
        case.verify(SECOND, 2)?;
        let cursor = case.call(Command::Snapshot)?.cursor;
        assert_eq!(case.call(rescan(2))?.cursor, cursor);
        assert!(!target.try_exists()?);
        assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Cancelled);
        assert_eq!(case.call(rescan(2))?.operation, None);
        case.files(&[(2, MOVIE, b"newer")])?;
        case.crash(owner, phase, rescan(2))?;
        let owner = case.start()?;
        let pending = case.call(Command::Snapshot)?.operation.unwrap();
        let stage = case.root.join(format!("{}.stage", pending.request));
        let original = if target.try_exists()? {
            &target
        } else {
            &stage
        };
        let inode = if phase == "Intent" {
            assert!(!original.try_exists()?);
            None
        } else {
            Some(original.metadata()?.ino())
        };
        let finished = case.call(rescan(2))?;
        // The journal has no record of these two, although the file is in its place.
        let arrived = matches!(phase, "Installed" | "Recording");
        assert_eq!(finished.operation.is_none(), arrived, "{phase}");
        let outcome = case.status(op(&pending.request, Step::Inspect))?;
        assert_eq!(
            outcome == Outcome::Recovered,
            arrived,
            "{phase}: {outcome:?}"
        );
        assert!(matches!(outcome, Outcome::Committed | Outcome::Recovered));
        assert!(!stage.try_exists()?);
        if let Some(inode) = inode {
            assert_eq!(target.metadata()?.ino(), inode);
        }
        drop(owner);
        let _restart = case.start()?;
        assert_eq!(fs::read(&target)?, b"newer");
        assert_eq!(case.call(rescan(2))?.cursor, finished.cursor);
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}

#[test]
fn a_missing_removal_record_cannot_silently_restore_a_download() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    first_download(&case)?;
    fs::remove_file(case.local.join(MOVIE))?;
    let removed = case.call(rescan(2))?.operation.unwrap();
    drop(owner);
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    assert_eq!(
        db.execute("DELETE FROM operations WHERE id=?1", [removed.request])
            .unwrap(),
        1
    );
    drop(db);
    let mut next = case.spawn()?;
    wait(|| Ok(next.0.try_wait()?.is_some() || case.call(Command::Snapshot).is_ok()))?;
    assert!(next.0.try_wait()?.is_some_and(|exit| !exit.success()));
    assert!(!case.local.join(MOVIE).try_exists()?);
    Ok(())
}
