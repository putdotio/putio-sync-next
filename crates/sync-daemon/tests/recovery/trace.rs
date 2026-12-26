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
    reconcile::first_download(&case)?;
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

pub(super) fn retract(case: &Case, action: &str) -> io::Result<()> {
    let file = |path: PathBuf| -> io::Result<&'static str> {
        Ok(match bytes(&path)?.as_str() {
            "missing" => "empty",
            "new" => "installed",
            "old" => "original",
            "editor save" => "editor",
            _ => panic!("unexpected retraction contents"),
        })
    };
    let target = file(case.local.join(MOVIE))?;
    let stage = file(case.root.join(format!("{SECOND}.stage")))?;
    let backup = file(case.root.join(format!("{SECOND}.previous")))?;
    let saved = file(case.local.join("recovered"))?;
    assert!(matches!(backup, "empty" | "original"));
    assert!(matches!(saved, "empty" | "editor"));
    let mut event = json!({"state":{
        "target":target, "stage":stage, "backup":backup=="original", "saved":saved=="editor"
    }});
    if !action.is_empty() {
        event["action"] = json!(action);
    }
    println!("{event}");
    Ok(())
}

fn observe_rollback(case: &Case, action: &str) -> io::Result<()> {
    let db = Connection::open_with_flags(
        case.root.join("runtime.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let record: Vec<u8> = db
        .query_row("SELECT data FROM operations WHERE id=?1", [SECOND], |row| {
            row.get(0)
        })
        .unwrap();
    let operation: Value = serde_json::from_slice(&record)?;
    let outcome = &operation["outcome"];
    let phase = match outcome {
        Value::String(name) => name.as_str(),
        Value::Object(fields) if fields.len() == 1 => fields.keys().next().unwrap(),
        _ => panic!("unexpected rollback state"),
    };
    let backup = bytes(&case.root.join(format!("{SECOND}.previous")))?;
    assert!(matches!(backup.as_str(), "old" | "missing"));
    assert_eq!(bytes(&case.root.join(format!("{SECOND}.stage")))?, "new");
    let changes = match fs::read_to_string(case.root.join("sync.db"))?
        .lines()
        .next()
    {
        Some("2") => vec![],
        Some("3") => vec!["limit"],
        _ => panic!("unexpected configuration revision"),
    };
    let mut event = json!({"state": {
        "phase":phase, "target":bytes(&case.local.join(MOVIE))?,
        "backup":backup=="old", "stage":true, "changes":changes
    }});
    if !action.is_empty() {
        event["action"] = json!(action);
    }
    println!("{event}");
    Ok(())
}

#[test]
fn replay_stranded_backup() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    reconcile::first_download(&case)?;
    case.files(&[(2, MOVIE, b"new")])?;
    case.verify(SECOND, 2)?;
    case.hold("Ambiguous")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(commit(SECOND)));
        case.paused("Ambiguous")?;
        observe_rollback(&case, "")?;
        case.hold("Backup")?;
        case.paused("Backup")?;
        observe_rollback(&case, "Backup")?;
        drop(owner);
        assert!(reply.join().unwrap().is_err());
        case.release()?;
        observe_rollback(&case, "Die")
    })?;
    let _next = case.start()?;
    observe_rollback(&case, "Launch")?;
    case.call(Command::SetLimit {
        revision: 2,
        kib: 200,
    })?;
    observe_rollback(&case, "Change")?;
    assert!(case.call(commit(SECOND)).is_err());
    case.hold("RollingBack")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.status(op(SECOND, Step::Rollback)));
        case.paused("RollingBack")?;
        observe_rollback(&case, "Rollback")?;
        for phase in ["Restored", "RolledBack"] {
            case.hold(phase)?;
            case.paused(phase)?;
            observe_rollback(&case, "Rollback")?;
        }
        case.release()?;
        assert_eq!(reply.join().unwrap()?, Outcome::RolledBack);
        Ok(())
    })?;
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    reconcile::other(&case)
}
