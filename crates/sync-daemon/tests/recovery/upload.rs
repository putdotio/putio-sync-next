use super::*;
use std::sync::Barrier;
use sync_client::PlanItem;
use sync_core::profile::Profile;
use sync_core::profile::upload::{Phase, Progress};
use sync_testkit::api::{APPEND, CREATE, OFFSET, VALIDATE};

#[path = "upload/in_flight.rs"]
mod in_flight;

fn configure(case: &Case, revision: u64, config: String) -> io::Result<()> {
    let preview = case.call(Command::Preview {
        account: 7,
        revision,
        config,
    })?;
    let token = preview.folders.unwrap().preview.unwrap().token;
    assert_eq!(case.call(Command::Apply { token })?.revision, revision + 1);
    Ok(())
}

fn enable_uploads(case: &Case, name: &str, config: String) -> io::Result<()> {
    assert_eq!(
        case.status(Command::RescanLocal {
            account: 7,
            revision: 2,
            name: name.into(),
        })?,
        Outcome::Committed
    );
    configure(case, 2, config)
}

pub(super) fn baseline(case: &Case) -> io::Result<Owner> {
    let owner = case.pair()?;
    let config = format!(
        "{INITIAL}[folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = 'two-way'\n",
        case.local
    );
    enable_uploads(case, "films", config)?;
    Ok(owner)
}

fn prepare_upload(request: &str) -> Command {
    Command::PrepareLocal {
        account: 7,
        revision: 3,
        name: "films".into(),
        remote: 2,
        request: request.into(),
    }
}

fn race(case: &Case, commands: [Command; 2]) -> [io::Result<Outcome>; 2] {
    let start = Barrier::new(2);
    thread::scope(|scope| {
        let clients = commands.map(|command| {
            scope.spawn(|| {
                start.wait();
                case.status(command)
            })
        });
        clients.map(|client| client.join().unwrap())
    })
}

fn claim(case: &Case, request: &str, phase: Phase, bounds: (u64, u64)) -> io::Result<()> {
    check_progress(case, request, phase, bounds)?;
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])
}

fn ambiguous_record(case: &Case, request: &str) -> io::Result<serde_json::Value> {
    let db = Connection::open_with_flags(
        case.root.join("runtime.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (id, data): (String, Vec<u8>) = db
        .prepare("SELECT id,data FROM operations WHERE ambiguous=1")
        .unwrap()
        .query_one([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    assert_eq!(id, request);
    Ok(serde_json::from_slice(&data)?)
}

fn check_progress(case: &Case, request: &str, phase: Phase, bounds: (u64, u64)) -> io::Result<()> {
    let mut record = ambiguous_record(case, request)?;
    let progress: Progress = serde_json::from_value(record["upload"].take())?;
    assert_eq!(progress.phase(), phase);
    assert_eq!(progress.bounds(), bounds);
    assert_eq!(
        record["outcome"]["Ambiguous"],
        serde_json::to_value(progress.source())?
    );
    Ok(())
}

fn set_clock(case: &Case, ms: u128) -> io::Result<()> {
    let next = case.root.join("next-clock");
    fs::write(&next, ms.to_string())?;
    fs::rename(next, case.root.join("clock-ms"))
}

fn wait_for_upload(case: &Case, request: &str) -> io::Result<()> {
    let signal = case.root.join(format!("upload-advanced-{request}"));
    wait(|| signal.try_exists())?;
    fs::remove_file(signal)
}

#[test]
fn creation_uses_the_remote_name_and_parent_once_across_restart() -> io::Result<()> {
    let case = Case::new()?;
    case.files(&[(2, "movie?.mp4", b"old")])?;
    let owner = baseline(&case)?;
    let local = case.local.join("movie_.mp4");
    assert_eq!(fs::read(&local)?, b"old");
    fs::write(&local, b"new")?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    case.call(Command::Stop)?;
    assert!(
        case.call(prepare_upload(SECOND))
            .unwrap_err()
            .to_string()
            .contains("Sync is stopped")
    );
    case.call(Command::Start)?;
    assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
    drop(owner);
    let owner = case.start()?;
    case.call(Command::Stop)?;
    fs::remove_file(case.root.join("replica.json"))?;
    assert!(
        case.call(prepare_upload(SECOND))
            .unwrap_err()
            .to_string()
            .contains("Sync is stopped")
    );
    case.files(&[(2, "movie?.mp4", b"old")])?;
    case.call(Command::Start)?;
    assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
    drop(owner);
    case.checkpoint(1, &[(2, "movie?.mp4", "movie_.mp4")])?;
    check_progress(&case, SECOND, Phase::Bound, (0, 0))?;
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE, CREATE, VALIDATE]);
    assert_eq!(
        record.upload_metadata.as_deref(),
        Some("name bW92aWU/Lm1wNA==,parent_id MQ==,no-torrent dHJ1ZQ==,overwrite ZmFsc2U=")
    );
    Ok(())
}

#[test]
fn losing_creation_reply_keeps_the_claim_without_a_session() -> io::Result<()> {
    let case = Case::new()?;
    let owner = baseline(&case)?;
    let local = case.local.join(MOVIE);
    fs::write(&local, b"new")?;
    let before = fs::read(case.root.join("replica.json"))?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    let fault = case.root.join("drop-create-reply");
    fs::write(&fault, b"")?;
    let error = case.call(prepare_upload(SECOND)).unwrap_err();
    assert!(
        error.to_string().contains("connection to put.io failed"),
        "{error}"
    );
    drop(owner);
    fs::remove_file(fault)?;
    for _ in 0..2 {
        let owner = case.start()?;
        let snapshot = case.call(op(SECOND, Step::Inspect))?;
        let pending = snapshot.operation.unwrap();
        assert_eq!(pending.outcome, Outcome::Ambiguous);
        assert!(pending.retry.is_none());
        assert!(snapshot.warning.unwrap().contains("Do not resubmit"));
        let error = case.call(op(SECOND, Step::Retry)).unwrap_err();
        assert!(error.to_string().contains("Inspect the upload"), "{error}");
        let replay = case.call(prepare_upload(SECOND))?;
        assert_eq!(replay.operation.unwrap().outcome, Outcome::Ambiguous);
        assert!(replay.warning.unwrap().contains("Do not resubmit"));
        assert!(case.call(prepare_upload(THIRD)).is_err());
        drop(owner);
        let profile = Profile::open(&case.root)?;
        assert!(profile.upload_wakeups(7)?.is_empty());
        assert!(ambiguous_record(&case, SECOND)?["upload"].is_null());
        assert!(profile.operation(7, SECOND)?.upload_schedule().is_none());
        assert!(profile.operation(7, THIRD).is_err());
        assert_eq!(fs::read(&local)?, b"new");
        assert_eq!(fs::read(case.root.join("replica.json"))?, before);
    }
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE, CREATE, VALIDATE, VALIDATE]);
    assert!(record.upload_metadata.is_some());
    assert!(record.uploaded.is_empty());
    Ok(())
}

#[test]
fn dropped_reply_arms_an_idle_timer_without_an_owner_restart() -> io::Result<()> {
    let case = Case::new()?;
    let owner = baseline(&case)?;
    fs::write(case.local.join(MOVIE), b"new")?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    set_clock(&case, 100000)?;
    assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
    case.hold("UploadTimer")?;
    let error = case.call(op(SECOND, Step::Retry)).unwrap_err();
    assert!(
        error.to_string().contains("connection to put.io failed"),
        "{error}"
    );
    case.paused("UploadTimer")?;
    claim(&case, SECOND, Phase::Bound, (0, 3))?;
    set_clock(&case, 102000)?;
    case.release()?;
    wait_for_upload(&case, SECOND)?;
    claim(&case, SECOND, Phase::ReceiptUnknown, (3, 3))?;
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(record.requests, [VALIDATE, CREATE, OFFSET, APPEND, OFFSET]);
    assert_eq!(record.uploaded, b"new");
    Ok(())
}

#[test]
fn idle_owner_wakes_after_restart_and_honors_cancellation() -> io::Result<()> {
    for cancel in [false, true] {
        let case = Case::new()?;
        let owner = baseline(&case)?;
        fs::write(case.local.join(MOVIE), b"new")?;
        fs::write(case.root.join("drop-upload-reply-2"), b"")?;
        set_clock(&case, 100000)?;
        assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
        case.crash(owner, "UploadReplyLost", op(SECOND, Step::Retry))?;
        let profile = Profile::open(&case.root)?;
        let deadline = std::time::UNIX_EPOCH + Duration::from_secs(102);
        profile
            .deadlines()
            .record_api(deadline, SystemTime::now())?;
        assert_eq!(profile.upload_wakeups(7)?, [(SECOND.to_owned(), deadline)]);
        assert!(profile.upload_wakeups(8)?.is_empty());
        drop(profile);
        set_clock(&case, 101900)?;
        let owner = case.start()?;
        claim(&case, SECOND, Phase::Bound, (0, 3))?;
        if cancel {
            assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Ambiguous);
            drop(owner);
            set_clock(&case, 102000)?;
            let owner = case.start()?;
            let warning = case.call(op(SECOND, Step::Inspect))?.warning.unwrap();
            assert!(warning.contains("retries cancelled"));
            claim(&case, SECOND, Phase::Bound, (0, 3))?;
            drop(owner);
        } else {
            set_clock(&case, 102000)?;
            wait_for_upload(&case, SECOND)?;
            claim(&case, SECOND, Phase::ReceiptUnknown, (3, 3))?;
            drop(owner);
        }
        assert!(Profile::open(&case.root)?.upload_wakeups(7)?.is_empty());
        let record = case._fixture.finish()?;
        let last = if cancel { VALIDATE } else { OFFSET };
        assert_eq!(
            record.requests,
            [VALIDATE, CREATE, OFFSET, APPEND, VALIDATE, last]
        );
        assert_eq!(record.uploaded, b"new");
    }
    Ok(())
}

#[test]
fn failed_retry_reservation_sends_nothing_and_cancel_survives_owner_death() -> io::Result<()> {
    let case = Case::new()?;
    let owner = baseline(&case)?;
    fs::write(case.local.join(MOVIE), b"new")?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER interrupt BEFORE UPDATE ON operations WHEN OLD.ambiguous=1
         BEGIN SELECT RAISE(ABORT, 'fixture interruption'); END;",
    )
    .unwrap();
    let failure = case.call(op(SECOND, Step::Retry)).unwrap_err();
    assert!(
        failure.to_string().contains("fixture interruption"),
        "{failure}"
    );
    assert!(
        case.call(op(SECOND, Step::Inspect))?
            .operation
            .unwrap()
            .retry
            .is_none()
    );
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    drop(db);
    fs::write(case.root.join("clock-ms"), "100000")?;
    case.crash(owner, "UploadReplyLost", op(SECOND, Step::Retry))?;
    let owner = case.start()?;
    assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Ambiguous);
    drop(owner);
    let owner = case.start()?;
    let inspected = case.call(op(SECOND, Step::Inspect))?;
    assert!(inspected.warning.unwrap().contains("retries cancelled"));
    assert!(inspected.operation.unwrap().retry.is_none());
    assert!(case.call(op(SECOND, Step::Retry)).is_err());
    assert!(case.call(prepare_upload(THIRD)).is_err());
    claim(&case, SECOND, Phase::Bound, (0, 3))?;
    fs::write(case.root.join("clock-ms"), "900000")?;
    assert_eq!(case.status(op(SECOND, Step::Retry))?, Outcome::Ambiguous);
    claim(&case, SECOND, Phase::ReceiptUnknown, (3, 3))?;
    drop(owner);
    let record = case._fixture.finish()?;
    assert_eq!(
        record.requests,
        [VALIDATE, CREATE, OFFSET, APPEND, VALIDATE, VALIDATE, OFFSET]
    );
    assert_eq!(record.uploaded, b"new");
    Ok(())
}

#[test]
fn missing_session_after_a_lost_reply_stays_in_review_across_restart() -> io::Result<()> {
    let case = Case::new()?;
    let owner = baseline(&case)?;
    let local = case.local.join(MOVIE);
    fs::write(&local, b"new")?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    fs::write(case.root.join("expire-completed-upload"), b"")?;
    assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
    fs::write(case.root.join("clock-ms"), "100000")?;
    case.crash(owner, "UploadReplyLost", op(SECOND, Step::Retry))?;
    claim(&case, SECOND, Phase::Bound, (0, 3))?;
    let restarted = case.start()?;
    assert!(case.call(op(SECOND, Step::Retry)).is_err());
    assert!(case.call(Command::Stop)?.stopped);
    set_clock(&case, 102000)?;
    assert!(case.call(Command::Snapshot)?.stopped);
    claim(&case, SECOND, Phase::Bound, (0, 3))?;
    assert!(!case.call(Command::Start)?.stopped);
    wait_for_upload(&case, SECOND)?;
    let retry = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(retry.operation.unwrap().outcome, Outcome::Ambiguous);
    let warning = retry.warning.unwrap();
    assert!(warning.contains("Do not resubmit"));
    assert!(!warning.contains("fixture-1"));
    assert!(!warning.contains(SECOND));
    claim(&case, SECOND, Phase::Review, (0, 3))?;
    drop(restarted);
    let last = case.start()?;
    let inspected = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(inspected.operation.unwrap().outcome, Outcome::Ambiguous);
    assert_eq!(inspected.warning, Some(warning));
    let refusal = case.call(op(SECOND, Step::Retry)).unwrap_err();
    assert!(refusal.to_string().contains("Inspect the upload"));
    case.files(&[(2, MOVIE, b"new")])?;
    assert_eq!(case.status(prepare_upload(SECOND))?, Outcome::Ambiguous);
    assert!(case.call(prepare_upload(THIRD)).is_err());
    claim(&case, SECOND, Phase::Review, (0, 3))?;
    assert_eq!(fs::read(local)?, b"new");
    drop(last);
    let record = case._fixture.finish()?;
    assert_eq!(
        record.requests,
        [VALIDATE, CREATE, OFFSET, APPEND, VALIDATE, OFFSET, VALIDATE]
    );
    assert_eq!(record.uploaded, b"new");
    Ok(())
}

#[test]
fn two_clients_share_one_upload_across_a_lost_patch_and_owner_restart() -> io::Result<()> {
    let case = Case::new()?;
    let owner = baseline(&case)?;
    let local = case.local.join(MOVIE);
    fs::write(&local, b"new")?;
    let upload = [PlanItem {
        path: MOVIE.into(),
        remote: Some(2),
        action: Action::Upload,
    }];
    assert_eq!(case.plan()?, upload);
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    let (winner, loser, refusal) =
        match race(&case, [prepare_upload(SECOND), prepare_upload(THIRD)]) {
            [Ok(Outcome::Ambiguous), Err(error)] => (SECOND, THIRD, error),
            [Err(error), Ok(Outcome::Ambiguous)] => (THIRD, SECOND, error),
            other => panic!("expected a single upload reservation, got {other:?}"),
        };
    let reserved = format!("File already reserved. Inspect request {winner} before retrying.");
    assert_eq!(refusal.to_string(), reserved);
    fs::write(case.root.join("clock-ms"), "100000")?;
    case.crash(owner, "UploadReplyLost", op(winner, Step::Retry))?;
    claim(&case, winner, Phase::Bound, (0, 3))?;

    let restarted = case.start()?;
    let retry = case
        .call(op(winner, Step::Inspect))?
        .operation
        .unwrap()
        .retry
        .unwrap();
    assert_eq!(retry.attempts, 1);
    let ms = retry
        .after
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    assert!((101000..101500).contains(&ms));
    set_clock(&case, ms - 1)?;
    assert!(case.call(op(winner, Step::Retry)).is_err());
    set_clock(&case, ms)?;
    wait_for_upload(&case, winner)?;
    assert_eq!(case.status(op(winner, Step::Inspect))?, Outcome::Ambiguous);
    assert_eq!(case.status(prepare_upload(winner))?, Outcome::Ambiguous);
    let [competing, resumed] = race(&case, [prepare_upload(loser), op(winner, Step::Retry)]);
    assert_eq!(competing.unwrap_err().to_string(), reserved);
    assert!(
        resumed
            .unwrap_err()
            .to_string()
            .contains("Inspect the upload")
    );
    assert!(case.call(op(loser, Step::Inspect)).is_err());
    claim(&case, winner, Phase::ReceiptUnknown, (3, 3))?;
    let warning = case.call(op(winner, Step::Inspect))?.warning.unwrap();
    assert!(warning.contains("could not confirm"));
    assert!(warning.contains("Do not resubmit"));

    fs::write(&local, b"later")?;
    case.files(&[(2, MOVIE, b"bad")])?;
    assert_eq!(case.status(prepare_upload(winner))?, Outcome::Ambiguous);
    claim(&case, winner, Phase::ReceiptUnknown, (3, 3))?;
    case.files(&[(2, MOVIE, b"new")])?;
    for reply in race(&case, [prepare_upload(winner), prepare_upload(winner)]) {
        assert_eq!(reply?, Outcome::Recovered);
    }
    drop(restarted);
    case.checkpoint(2, &[(2, MOVIE, MOVIE)])?;
    let last = case.start()?;
    assert_eq!(case.status(op(winner, Step::Inspect))?, Outcome::Recovered);
    let warning = case.call(op(winner, Step::Inspect))?.warning.unwrap();
    assert!(warning.contains("upload session reference"));
    assert!(warning.contains("Do not resubmit"));
    assert!(!warning.contains("https:"));
    assert_eq!(fs::read(local)?, b"later");
    assert_eq!(case.plan()?, upload);
    drop(last);
    let record = case._fixture.finish()?;
    assert_eq!(
        record.requests,
        [VALIDATE, CREATE, OFFSET, APPEND, VALIDATE, OFFSET, VALIDATE]
    );
    assert_eq!(record.uploaded, b"new");
    Ok(())
}
