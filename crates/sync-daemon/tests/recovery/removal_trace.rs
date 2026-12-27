use super::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use sync_core::profile::{Operation, Outcome as State};

const MOVED: &str = "Extras/renamed.mp4";

fn scan() -> Command {
    Command::RescanLocal {
        account: 7,
        revision: 2,
        name: "films".into(),
    }
}

#[derive(Default)]
struct Trace {
    first: Option<String>,
    requests: BTreeSet<String>,
    writes: BTreeSet<(u64, u64)>,
}

impl Trace {
    fn journal(&mut self, case: &Case) -> io::Result<Operation> {
        let marker = fs::read_to_string(case.local.join(".putio-sync-root"))?;
        let db = Connection::open_with_flags(
            case.root.join("runtime.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut query = db
            .prepare("SELECT id,data FROM operations ORDER BY updated")
            .unwrap();
        let mut rows = query.query([]).unwrap();
        let mut latest = None;
        while let Some(row) = rows.next().unwrap() {
            let id: String = row.get(0).unwrap();
            let data: Vec<u8> = row.get(1).unwrap();
            let record: Value = serde_json::from_slice(&data)?;
            assert_eq!(record["download"], "Rescan");
            let change = record["change"].as_str();
            let (parent, path) = match change {
                Some("Create") if record["subfolder"].is_null() => {
                    assert_eq!(self.first.get_or_insert_with(|| id.clone()), &id);
                    (1, MOVIE)
                }
                Some("Remove") => (1, MOVIE),
                Some("Create") => {
                    assert_eq!(record["subfolder"]["root"], 1);
                    self.requests.insert(id.clone());
                    (5, MOVED)
                }
                _ => panic!("unexpected operation {change:?}"),
            };
            let op: Operation = serde_json::from_value(record)?;
            assert_eq!(op.id, id);
            assert_eq!(op.directory.account, 7);
            assert_eq!(op.directory.pair, "films");
            assert_eq!(op.directory.root_marker, marker);
            assert_eq!(op.directory.parent, parent);
            assert_eq!(op.mapping.id, 2);
            assert_eq!(op.local_path(), Path::new(path));
            latest = Some(op);
        }
        Ok(latest.expect("missing download"))
    }

    fn observe(&mut self, case: &Case, action: &str) -> io::Result<()> {
        let owner = match fs::File::open(case.root.join("owner.lock"))?.try_lock() {
            Ok(()) => false,
            Err(fs::TryLockError::WouldBlock) => true,
            Err(fs::TryLockError::Error(error)) => return Err(error),
        };
        let replica = sync_testkit::replica(&case.root)?;
        let [(2, path, bytes)] = replica.as_slice() else {
            panic!("expected one remote file with ID 2");
        };
        let remote = std::str::from_utf8(bytes).unwrap();
        let other = match path.as_str() {
            MOVIE => MOVED,
            MOVED => MOVIE,
            _ => panic!("unexpected remote path"),
        };
        assert!(!case.local.join(other).try_exists()?);
        let op = self.journal(case)?;
        let local = match fs::File::open(case.local.join(path)) {
            Ok(file) => {
                let meta = file.metadata()?;
                assert_eq!(op.receipt().unwrap().identity, meta.ino());
                if path == MOVED {
                    self.writes.insert((meta.dev(), meta.ino()));
                }
                let bytes = io::read_to_string(file)?;
                assert!(matches!(bytes.as_str(), "old" | "new"));
                bytes
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => "missing".into(),
            Err(error) => return Err(error),
        };
        let phase = match (self.first.as_ref() == Some(&op.id), op.outcome) {
            (true, State::Ambiguous(_)) => "pending",
            (true, State::Committed(_)) => "complete",
            (_, State::Removed(_)) => "removed",
            (_, State::Intent | State::Verified(_)) => "prepared",
            (_, State::Ambiguous(_)) if local != "missing" => "installed",
            (_, State::Committed(_) | State::Recovered(_)) => "committed",
            _ => panic!("unexpected journal outcome {:?}", op.outcome),
        };
        let mut event = json!({"state":{
            "owner":owner, "phase":phase, "remote":remote, "moved":path == MOVED,
            "local":local, "requests":self.requests.len(), "writes":self.writes.len()
        }});
        if !action.is_empty() {
            event["action"] = json!(action);
        }
        println!("{event}");
        Ok(())
    }

    fn restart(&mut self, case: &Case) -> io::Result<Owner> {
        self.observe(case, "Restart")?;
        let owner = case.start()?;
        self.observe(case, "Restart")?;
        Ok(owner)
    }
}

#[test]
fn replay_removal() -> io::Result<()> {
    let case = Case::new()?;
    let mut trace = Trace::default();
    let owner = case.pair()?;
    case.hold("Installed")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(scan()));
        case.paused("Installed")?;
        trace.observe(&case, "")?;
        case.release()?;
        let op = reply.join().unwrap()?.operation.expect("first download");
        assert_eq!(op.outcome, Outcome::Committed);
        assert_eq!(trace.first.as_ref(), Some(&op.request));
        Ok(())
    })?;
    trace.observe(&case, "Record")?;
    fs::remove_file(case.local.join(MOVIE))?;
    trace.observe(&case, "Disappear")?;
    assert_eq!(case.status(scan())?, Outcome::RemovedLocally);
    trace.observe(&case, "Scan")?;
    drop(owner);
    let owner = trace.restart(&case)?;
    fs::create_dir(case.local.join("Extras"))?;
    case.files(&[(2, MOVED, b"old")])?;
    trace.observe(&case, "Move")?;
    assert!(case.call(scan())?.operation.is_none());
    trace.observe(&case, "Scan")?;
    assert!(case.plan()?.is_empty());
    case.files(&[(2, MOVED, b"new")])?;
    trace.observe(&case, "Replace")?;
    case.hold("Intent")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(scan()));
        case.paused("Intent")?;
        trace.observe(&case, "Scan")?;
        drop(owner);
        assert!(reply.join().unwrap().is_err());
        case.release()
    })?;
    let owner = trace.restart(&case)?;
    case.hold("Verified")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(scan()));
        case.paused("Verified")?;
        trace.observe(&case, "Scan")?;
        case.hold("Installed")?;
        case.paused("Installed")?;
        trace.observe(&case, "Publish")?;
        drop(owner);
        assert!(reply.join().unwrap().is_err());
        case.release()
    })?;
    let owner = trace.restart(&case)?;
    let finished = case.call(scan())?;
    assert_eq!(finished.operation, None);
    let recovered = trace.journal(&case)?;
    assert!(matches!(recovered.outcome, State::Recovered(_)));
    assert!(trace.requests.contains(&recovered.id));
    trace.observe(&case, "Finish")?;
    drop(owner);
    let owner = trace.restart(&case)?;
    assert_eq!(case.call(scan())?.cursor, finished.cursor);
    trace.observe(&case, "Scan")?;
    assert_eq!(trace.requests.len(), 1);
    assert_eq!(trace.writes.len(), 1);
    assert_eq!(fs::read(case.local.join(MOVED))?, b"new");
    assert!(case.plan()?.is_empty());
    drop(owner);
    let record = case._fixture.finish()?;
    assert!(record.uploaded.is_empty());
    assert!(!record.requests.is_empty());
    for request in record.requests {
        assert_eq!(request, "GET /v2/oauth2/validate");
    }
    Ok(())
}
