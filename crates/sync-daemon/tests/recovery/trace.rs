use super::*;
use serde_json::{Value, json};

fn bytes(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok("missing".into()),
        result => result,
    }
}

fn emit(case: &Case, action: &str, params: &[u8]) -> io::Result<()> {
    let db = Connection::open_with_flags(
        case.root.join("runtime.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (generation, files, names, stopped): (u64, Vec<u8>, Vec<u8>, bool) = db
        .query_row(
            "SELECT revision,files,names,stopped FROM directories CROSS JOIN runtime",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    let files: Value = serde_json::from_slice(&files)?;
    let names: Value = serde_json::from_slice(&names)?;
    assert_eq!(
        names["entries"],
        json!([{"id":2,"local":MOVIE,"remote":MOVIE}])
    );
    let mut claim = 0;
    let mut receipt = 0;
    let mut cancelled = Vec::new();
    let mut stage = Vec::new();
    for (id, request) in [(1, SECOND), (2, THIRD)] {
        let data: Vec<u8> = db
            .query_row("SELECT data FROM operations WHERE id=?1", [request], |r| {
                r.get(0)
            })
            .unwrap();
        let record: Value = serde_json::from_slice(&data)?;
        let outcome = &record["outcome"];
        if outcome == "Cancelled" {
            cancelled.push(id);
        } else if outcome.get("Ambiguous").is_some() || outcome.get("Committed").is_some() {
            assert_eq!(claim, 0);
            claim = id;
            if let Some(file) = outcome.get("Committed") {
                assert_eq!(file, &files["2"]);
                receipt = id;
            }
        } else {
            assert!(outcome.get("Verified").is_some());
        }
        let staged = case.root.join(format!("{request}.stage"));
        if staged.try_exists()? {
            assert_eq!(fs::read(staged)?, b"new");
            stage.push(id);
        }
    }
    let prior = bytes(&case.root.join(format!("{SECOND}.previous")))?;
    assert!(matches!(prior.as_str(), "old" | "missing"));
    let mut observation = json!({"state":{
        "target":bytes(&case.local.join(MOVIE))?, "backup":prior=="old",
        "stage":stage, "cancelled":cancelled, "claim":claim, "receipt":receipt,
        "baseline":generation-1, "stopped":stopped
    }});
    if !action.is_empty() {
        observation["action"] = json!(action);
    }
    if !params.is_empty() {
        observation["params"] = json!(params);
    }
    println!("{observation}");
    Ok(())
}

#[test]
fn replay_volatile_receipt() -> io::Result<()> {
    let case = Case::new()?;
    let setup = case.pair()?;
    case.commit(FIRST, 2)?;
    case.files(&[(2, MOVIE, b"new")])?;
    case.verify(SECOND, 2)?;
    case.verify(THIRD, 2)?;
    drop(setup);
    emit(&case, "", &[])?;
    let owner = case.start()?;
    emit(&case, "Launch", &[1])?;
    case.hold("Ambiguous")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(commit(SECOND)));
        case.paused("Ambiguous")?;
        emit(&case, "Confirm", &[1, 1])?;
        for (phase, action) in [
            ("Backup", "Backup"),
            ("Installed", "Install"),
            ("Committed", "Record"),
        ] {
            case.hold(phase)?;
            case.paused(phase)?;
            emit(&case, action, &[])?;
        }
        drop(owner);
        assert!(reply.join().unwrap().is_err());
        case.release()?;
        Ok(())
    })?;
    emit(&case, "Die", &[1])?;
    let installed = case.local.join(MOVIE).metadata()?.ino();
    let next = case.start()?;
    emit(&case, "Launch", &[2])?;
    for client in [2, 1] {
        assert_eq!(case.status(commit(SECOND))?, Outcome::Committed);
        assert_eq!(case.local.join(MOVIE).metadata()?.ino(), installed);
        emit(&case, "Retry", &[client])?;
    }
    assert!(case.call(commit(THIRD)).is_err());
    assert_eq!(case.status(op(THIRD, Step::Cancel))?, Outcome::Cancelled);
    emit(&case, "Cancel", &[2])?;
    assert!(case.plan()?.is_empty());
    drop(next);
    case.checkpoint(2, &[(2, MOVIE, MOVIE)])
}
