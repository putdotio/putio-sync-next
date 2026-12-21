use super::*;
use std::sync::Barrier;
use sync_client::PlanItem;
use sync_core::profile::upload::{Phase, Progress};
use sync_testkit::api::{APPEND, CREATE, OFFSET, VALIDATE};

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
    let mut record: serde_json::Value = serde_json::from_slice(&data)?;
    let progress: Progress = serde_json::from_value(record["upload"].take())?;
    assert_eq!(progress.phase(), phase);
    assert_eq!(progress.bounds(), bounds);
    assert_eq!(
        record["outcome"]["Ambiguous"],
        serde_json::to_value(progress.source())?
    );
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])
}

#[test]
fn missing_session_after_a_lost_reply_stays_in_review_across_restart() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    let local = case.local.join(MOVIE);
    fs::write(&local, b"new")?;
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    fs::write(case.root.join("expire-completed-upload"), b"")?;
    assert_eq!(case.status(prepare(SECOND, 2))?, Outcome::Ambiguous);
    case.crash(owner, "UploadReplyLost", op(SECOND, Step::Retry))?;
    claim(&case, SECOND, Phase::Bound, (0, 3))?;
    let restarted = case.start()?;
    let retry = case.call(op(SECOND, Step::Retry))?;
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
    assert_eq!(case.status(prepare(SECOND, 2))?, Outcome::Ambiguous);
    assert!(case.call(prepare(THIRD, 2)).is_err());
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
    let owner = case.pair_with("two-way")?;
    case.commit(FIRST, 2)?;
    let local = case.local.join(MOVIE);
    fs::write(&local, b"new")?;
    let upload = [PlanItem {
        path: MOVIE.into(),
        remote: Some(2),
        action: Action::Upload,
    }];
    assert_eq!(case.plan()?, upload);
    fs::write(case.root.join("drop-upload-reply-2"), b"")?;
    let (winner, loser, refusal) = match race(&case, [prepare(SECOND, 2), prepare(THIRD, 2)]) {
        [Ok(Outcome::Ambiguous), Err(error)] => (SECOND, THIRD, error),
        [Err(error), Ok(Outcome::Ambiguous)] => (THIRD, SECOND, error),
        other => panic!("expected a single upload reservation, got {other:?}"),
    };
    let reserved = format!("File already reserved. Inspect request {winner} before retrying.");
    assert_eq!(refusal.to_string(), reserved);
    case.crash(owner, "UploadReplyLost", op(winner, Step::Retry))?;
    claim(&case, winner, Phase::Bound, (0, 3))?;

    let restarted = case.start()?;
    assert_eq!(case.status(op(winner, Step::Inspect))?, Outcome::Ambiguous);
    assert_eq!(case.status(prepare(winner, 2))?, Outcome::Ambiguous);
    let [competing, resumed] = race(&case, [prepare(loser, 2), op(winner, Step::Retry)]);
    assert_eq!(competing.unwrap_err().to_string(), reserved);
    assert_eq!(resumed?, Outcome::Ambiguous);
    assert!(case.call(op(loser, Step::Inspect)).is_err());
    claim(&case, winner, Phase::ReceiptUnknown, (3, 3))?;
    assert_eq!(case.call(op(winner, Step::Inspect))?.warning, None);

    fs::write(&local, b"later")?;
    case.files(&[(2, MOVIE, b"bad")])?;
    assert_eq!(case.status(prepare(winner, 2))?, Outcome::Ambiguous);
    claim(&case, winner, Phase::ReceiptUnknown, (3, 3))?;
    case.files(&[(2, MOVIE, b"new")])?;
    for reply in race(&case, [prepare(winner, 2), prepare(winner, 2)]) {
        assert_eq!(reply?, Outcome::Recovered);
    }
    drop(restarted);
    case.checkpoint(2, &[(2, MOVIE, MOVIE)])?;
    let last = case.start()?;
    assert_eq!(case.status(op(winner, Step::Inspect))?, Outcome::Recovered);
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
