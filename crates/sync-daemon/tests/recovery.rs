#![cfg(all(feature = "fixture", any(target_os = "macos", target_os = "linux")))]

#[path = "recovery/receipts.rs"]
mod receipts;
#[path = "recovery/reconcile.rs"]
mod reconcile;
#[path = "recovery/removal_trace.rs"]
mod removal_trace;
#[path = "recovery/removals.rs"]
mod removals;
#[path = "recovery/trace.rs"]
mod trace;
#[path = "recovery/upload.rs"]
mod upload;

use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use sync_client::{Action, Command, Outcome, Snapshot, Step, call};
use sync_core::filenames::{Directory, NameMap};
use sync_testkit::api::Fixture;

const FIRST: &str = "00000000000000000000000000000001";
const SECOND: &str = "00000000000000000000000000000002";
const THIRD: &str = "00000000000000000000000000000003";
const FOURTH: &str = "00000000000000000000000000000004";
const MOVIE: &str = "movie.mp4";
const INITIAL: &str = "download_limit_kib = 100\n";

fn rescan_films() -> Command {
    Command::RescanLocal {
        account: 7,
        revision: 2,
        name: "films".into(),
    }
}

fn first_download(case: &Case) -> io::Result<String> {
    let snapshot = case.call(rescan_films())?;
    let op = snapshot.operation.expect("first download");
    assert_eq!(op.remote, 2);
    assert_eq!(op.outcome, Outcome::Committed);
    Ok(op.request)
}

fn crash_download(case: &Case, owner: Owner, phase: &str) -> io::Result<String> {
    case.crash(owner, phase, rescan_films())?;
    let saved = case.latest_download()?;
    assert_eq!(serde_json::to_value(&saved)?["download"], "Rescan");
    Ok(saved.id)
}

fn prepare(request: &str, remote: u64) -> Command {
    Command::PrepareLocal {
        account: 7,
        revision: 2,
        name: "films".into(),
        remote,
        request: request.into(),
    }
}

fn op(request: &str, step: Step) -> Command {
    Command::Operation {
        account: 7,
        request: request.into(),
        step,
    }
}

fn commit(request: &str) -> Command {
    op(request, Step::Commit)
}

fn isolated(program: &Path, root: &Path) -> Process {
    let mut process = Process::new(program);
    process
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .stdin(Stdio::null());
    process
}

struct Owner(Child);

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().expect("join owner");
    }
}

struct Case {
    root: PathBuf,
    local: PathBuf,
    _fixture: Fixture,
    _scratch: tempfile::TempDir,
}

impl Case {
    fn new() -> io::Result<Self> {
        let scratch = tempfile::tempdir()?;
        let base = scratch.path().canonicalize()?;
        let root = base.join("p");
        let local = base.join("films");
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        fs::create_dir(&local)?;
        fs::write(root.join("config.toml"), INITIAL)?;
        let fixture = Fixture::start(42)?;
        fs::write(root.join("endpoint"), &fixture.address)?;
        fs::write(root.join("credential"), &fixture.token)?;
        let case = Self {
            root,
            local,
            _fixture: fixture,
            _scratch: scratch,
        };
        case.files(&[(2, MOVIE, b"old")])?;
        Ok(case)
    }

    fn files(&self, entries: &[(u64, &str, &[u8])]) -> io::Result<()> {
        fs::write(self.root.join("replica.json"), serde_json::to_vec(entries)?)
    }

    fn spawn(&self) -> io::Result<Owner> {
        isolated(Path::new(env!("CARGO_BIN_EXE_sync-daemon")), &self.root)
            .env("FIXTURE_SUPERVISED", "1")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .arg(".")
            .spawn()
            .map(Owner)
    }

    fn start(&self) -> io::Result<Owner> {
        let mut owner = self.spawn()?;
        wait(|| {
            if owner.0.try_wait()?.is_some() {
                let reason = io::read_to_string(owner.0.stderr.take().unwrap())?;
                return Err(io::Error::other(format!("Owner exited: {reason}")));
            }
            match self.call(Command::Snapshot) {
                Ok(_) => Ok(true),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        })?;
        Ok(owner)
    }

    fn call(&self, command: Command) -> io::Result<Snapshot> {
        call(&self.root, command)
    }

    fn status(&self, command: Command) -> io::Result<Outcome> {
        Ok(self.call(command)?.operation.expect("operation").outcome)
    }

    fn pair(&self) -> io::Result<Owner> {
        self.pair_with("download")
    }

    fn pair_with(&self, mode: &str) -> io::Result<Owner> {
        let owner = self.start()?;
        let config = format!(
            "{INITIAL}[folders.7.pairs.films]\nlocal = {:?}\nremote = 1\nmode = '{mode}'\n",
            self.local
        );
        let preview = self.call(Command::Preview {
            account: 7,
            revision: 1,
            config,
        })?;
        let token = preview.folders.unwrap().preview.unwrap().token;
        assert_eq!(self.call(Command::Apply { token })?.revision, 2);
        Ok(owner)
    }

    fn verify(&self, request: &str, id: u64) -> io::Result<()> {
        assert_eq!(self.status(prepare(request, id))?, Outcome::Intent);
        assert_eq!(self.status(op(request, Step::Stage))?, Outcome::Staged);
        assert_eq!(self.status(op(request, Step::Verify))?, Outcome::Verified);
        Ok(())
    }

    fn commit(&self, request: &str, id: u64) -> io::Result<()> {
        self.verify(request, id)?;
        assert_eq!(self.status(commit(request))?, Outcome::Committed);
        Ok(())
    }

    /// The proposed changes.
    fn plan(&self) -> io::Result<Vec<sync_client::PlanItem>> {
        let mut items = self.listed()?;
        items.retain(|item| !item.action.restorable());
        Ok(items)
    }

    /// Files that were deleted here and are still on put.io.
    fn deleted(&self) -> io::Result<Vec<PathBuf>> {
        let mut items = self.listed()?;
        items.retain(|item| item.action == Action::Deleted);
        Ok(items.into_iter().map(|item| item.path).collect())
    }

    fn listed(&self) -> io::Result<Vec<sync_client::PlanItem>> {
        Ok(self
            .call(Command::Plan {
                account: 7,
                name: "films".into(),
            })?
            .folders
            .unwrap()
            .plan
            .unwrap()
            .items)
    }

    /// The plan after every existing file that may match has been read.
    fn settled_plan(&self) -> io::Result<Vec<sync_client::PlanItem>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let plan = self.plan()?;
            let checking = |item: &sync_client::PlanItem| item.action == Action::Checking;
            if !plan.iter().any(checking) {
                return Ok(plan);
            }
            assert!(Instant::now() < deadline, "{plan:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn hold(&self, phase: &str) -> io::Result<()> {
        let next = self.root.join("next");
        fs::write(&next, phase)?;
        fs::rename(next, self.root.join("hold"))
    }

    fn paused(&self, phase: &str) -> io::Result<()> {
        wait(|| Ok(fs::read_to_string(self.root.join("paused")).is_ok_and(|text| text == phase)))
    }

    fn latest_download(&self) -> io::Result<sync_core::profile::Operation> {
        let db = Connection::open_with_flags(
            self.root.join("runtime.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let data: Vec<u8> = db
            .query_row(
                "SELECT data FROM operations WHERE account=?1 ORDER BY updated DESC LIMIT 1",
                ["7"],
                |row| row.get(0),
            )
            .unwrap();
        Ok(serde_json::from_slice(&data)?)
    }

    fn paused_download(&self) -> io::Result<String> {
        self.paused("Verified")?;
        let operation = self.latest_download()?;
        assert!(matches!(
            operation.outcome,
            sync_core::profile::Outcome::Verified(_)
        ));
        Ok(operation.id)
    }

    fn release(&self) -> io::Result<()> {
        fs::remove_file(self.root.join("hold"))?;
        fs::remove_file(self.root.join("paused"))
    }

    fn crash(&self, owner: Owner, phase: &str, command: Command) -> io::Result<()> {
        self.hold(phase)?;
        thread::scope(|scope| -> io::Result<()> {
            let reply = scope.spawn(|| self.call(command));
            self.paused(phase)?;
            drop(owner);
            self.release()?;
            assert!(reply.join().unwrap().is_err(), "reply escaped at {phase}");
            Ok(())
        })
    }

    fn checkpoint(&self, revision: u64, files: &[(u64, &str, &str)]) -> io::Result<()> {
        self.checkpoint_with_bytes(revision, files, if revision == 1 { b"old" } else { b"new" })
    }

    fn checkpoint_with_bytes(
        &self,
        revision: u64,
        files: &[(u64, &str, &str)],
        expected: &[u8],
    ) -> io::Result<()> {
        use sha2::{Digest, Sha256};
        let db = Connection::open_with_flags(
            self.root.join("runtime.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let (generation, names, baseline): (u64, Vec<u8>, Vec<u8>) = db
            .query_row("SELECT revision,names,files FROM directories", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(generation, revision);
        let entries: serde_json::Value = serde_json::from_slice(&baseline)?;
        assert_eq!(entries.as_object().unwrap().len(), files.len());
        let scope = Directory {
            account: 7,
            pair: "films".into(),
            parent: 1,
            root_marker: fs::read_to_string(self.local.join(".putio-sync-root"))?,
        };
        let map = NameMap::reopen(scope.clone(), &names)?;
        for &(id, remote, local) in files {
            let entry = map.get(id).expect("missing filename checkpoint");
            assert_eq!((&*entry.remote, &*entry.local), (remote, local));
            assert_eq!(map.reverse(local), Some(entry));
            assert!(entries[id.to_string()]["identity"].is_u64());
        }
        for changed in [
            Directory {
                account: 8,
                ..scope.clone()
            },
            Directory {
                pair: "music".into(),
                ..scope.clone()
            },
            Directory {
                parent: 3,
                ..scope.clone()
            },
            Directory {
                root_marker: "other".into(),
                ..scope.clone()
            },
        ] {
            assert!(NameMap::reopen(changed, &names).is_err());
        }
        let mut query = db
            .prepare("SELECT data FROM operations ORDER BY updated")
            .unwrap();
        let mut receipts = std::collections::BTreeMap::new();
        let mut count = 0;
        for blob in query.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap() {
            let record: serde_json::Value = serde_json::from_slice(&blob.unwrap())?;
            for outcome in ["Committed", "Recovered"] {
                let value = &record["outcome"][outcome];
                if !value.is_null() {
                    count += 1;
                    if let Some(from) = record["change"]["Rebind"]["from"].as_u64() {
                        assert!(receipts.remove(&from.to_string()).is_some());
                    }
                    receipts.insert(record["mapping"]["id"].to_string(), value.clone());
                }
            }
        }
        assert_eq!(count, revision);
        assert_eq!(serde_json::to_value(receipts)?, entries);
        if files.len() == 1 && files[0].0 == 2 {
            let file = &entries["2"];
            assert_eq!(
                file["identity"],
                self.local.join(files[0].2).metadata()?.ino()
            );
            assert_eq!(file["content"]["version"]["size"], expected.len());
            assert_eq!(
                file["content"]["sha256"],
                serde_json::to_value(Sha256::digest(expected).as_slice())?
            );
        }
        Ok(())
    }
}

fn wait(mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready()? {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn two_cli_processes_retry_the_same_lost_reply_after_restart() -> io::Result<()> {
    let build = tempfile::tempdir()?;
    assert!(
        Process::new(env!("CARGO"))
            .args([
                "build",
                "--quiet",
                "--frozen",
                "-p",
                "putio-sync",
                "--target-dir"
            ])
            .arg(build.path())
            .status()?
            .success()
    );
    let binary = build.path().join("debug/putio-sync");
    check_cli_replay(&binary, Replacement::Manual)?;
    check_cli_replay(&binary, Replacement::Automatic)
}

fn check_cli_replay(binary: &Path, mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let cli = |args: &[&str]| {
        let mut cmd = isolated(binary, &case.root);
        cmd.args(["--profile", "."])
            .args(args)
            .stdout(Stdio::piped());
        cmd
    };
    let owner = case.pair()?;
    let initial = case.call(Command::Snapshot)?;
    let rescan = ["operation", "rescan", "7", "2", "films"];
    let mut start = match mode {
        Replacement::Manual => {
            case.verify(FIRST, 2)?;
            cli(&["operation", "commit", "7", FIRST])
        }
        Replacement::Automatic => cli(&rescan),
    };
    case.hold("Committed")?;
    let mut lost = start.stderr(Stdio::piped()).spawn()?;
    case.paused("Committed")?;
    drop(owner);
    assert!(!lost.wait()?.success());
    case.release()?;
    let saved = case.latest_download()?;
    match mode {
        Replacement::Manual => assert_eq!(saved.id, FIRST),
        Replacement::Automatic => assert_eq!(serde_json::to_value(&saved)?["download"], "Rescan"),
    }
    let request = saved.id.as_str();
    let target = case.local.join(MOVIE);
    let installed = target.metadata()?.ino();
    let restarted = case.start()?;
    let fresh = case.call(Command::Snapshot)?;
    assert!(fresh.cursor > initial.cursor + 1);
    let last = fresh.operation.unwrap();
    assert_eq!(
        (last.request.as_str(), last.outcome),
        (request, Outcome::Committed)
    );
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    let retry = ["operation", "commit", "7", request];
    let clients = [cli(&retry).spawn()?, cli(&retry).spawn()?];
    for client in clients {
        let result = client.wait_with_output()?;
        assert!(result.status.success());
        assert!(
            String::from_utf8(result.stdout)
                .unwrap()
                .contains(&format!("Request {request} | Committed"))
        );
    }
    if matches!(mode, Replacement::Manual) {
        assert_eq!(case.status(prepare(FIRST, 2))?, Outcome::Committed);
        assert_refusal(
            case.call(prepare(FIRST, 3)),
            "Operation changed or lacks verified evidence. Keep both copies and rescan. For an interrupted local commit, inspect the request and use operation rollback.",
        );
    }
    assert_eq!(case.call(Command::Snapshot)?.cursor, fresh.cursor);
    assert_eq!(target.metadata()?.ino(), installed);
    assert_eq!(fs::read(target)?, b"old");
    assert!(case.plan()?.is_empty());
    let other = Case::new()?;
    let _other_owner = other.pair()?;
    assert_refusal(
        other.call(op(request, Step::Inspect)),
        "Unknown operation. Check the profile and request ID.",
    );
    drop(restarted);
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    let _owner = case.start()?;
    fs::remove_file(case.local.join(MOVIE))?;
    let cli = |args: &[&str]| -> io::Result<String> {
        let output = cli(args).output()?;
        assert!(output.status.success(), "{:?}", output.stderr);
        Ok(String::from_utf8(output.stdout).unwrap())
    };
    assert!(cli(&["plan", "7", "films"])?.contains("\nDeleted here, kept on put.io | "));
    assert!(cli(&rescan)?.contains("RemovedLocally"));
    assert!(cli(&["plan", "7", "films"])?.contains("No changes proposed."));
    case.files(&[(2, MOVIE, b"new")])?;
    assert!(cli(&rescan)?.contains("Committed"));
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Replacement {
    Manual,
    Automatic,
}

#[test]
fn kill_at_each_replacement_boundary_preserves_both_versions() -> io::Result<()> {
    check_replacements(Replacement::Manual)?;
    check_replacements(Replacement::Automatic)
}

fn check_replacements(mode: Replacement) -> io::Result<()> {
    for (phase, before, expected) in [
        ("Intent", 0, Outcome::Intent),
        ("Allocated", 1, Outcome::Allocated),
        ("StageWritten", 1, Outcome::Allocated),
        ("Staged", 1, Outcome::Staged),
        ("Verified", 2, Outcome::Verified),
        ("Ambiguous", 3, Outcome::Ambiguous),
        ("Backup", 3, Outcome::Ambiguous),
        ("BeforeInstall", 3, Outcome::Ambiguous),
        ("Installed", 3, Outcome::Ambiguous),
        ("Recording", 3, Outcome::Ambiguous),
        ("Committed", 3, Outcome::Committed),
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let first = match mode {
            Replacement::Manual => {
                case.commit(FIRST, 2)?;
                FIRST.to_owned()
            }
            Replacement::Automatic => first_download(&case)?,
        };
        case.files(&[(2, MOVIE, b"new")])?;
        let remote = fs::read(case.root.join("replica.json"))?;
        let request = match mode {
            Replacement::Manual => {
                let mut commands = [
                    prepare(SECOND, 2),
                    op(SECOND, Step::Stage),
                    op(SECOND, Step::Verify),
                    commit(SECOND),
                ]
                .into_iter();
                for _ in 0..before {
                    case.call(commands.next().unwrap())?;
                }
                case.crash(owner, phase, commands.next().unwrap())?;
                SECOND.to_owned()
            }
            Replacement::Automatic => crash_download(&case, owner, phase)?,
        };
        assert_ne!(request, first, "{mode:?} {phase}");
        let target = case.local.join(MOVIE);
        let backup = case.root.join(format!("{request}.previous"));
        let stage = case.root.join(format!("{request}.stage"));
        if matches!(phase, "Installed" | "Recording" | "Committed") {
            assert_eq!(fs::read(&target)?, b"new");
            assert_eq!(fs::read(&backup)?, b"old");
            assert!(!stage.try_exists()?);
        } else if matches!(phase, "Backup" | "BeforeInstall") {
            assert!(!target.try_exists()?);
            assert_eq!(fs::read(&backup)?, b"old");
            assert_eq!(fs::read(&stage)?, b"new");
        } else {
            assert_eq!(fs::read(&target)?, b"old");
            assert!(!backup.try_exists()?);
            match phase {
                "Intent" => assert!(!stage.try_exists()?),
                "Allocated" => assert!(fs::read(&stage)?.is_empty()),
                _ => assert_eq!(fs::read(&stage)?, b"new"),
            }
        }
        let restarted = case.start()?;
        let snapshot = case.call(op(&request, Step::Inspect))?;
        assert_eq!(
            snapshot.operation.unwrap().outcome,
            expected,
            "{mode:?} {phase}"
        );
        if expected == Outcome::Ambiguous {
            assert!(snapshot.warning.is_none(), "{phase}");
            assert!(case.call(op(&request, Step::Cancel)).is_err());
        }
        let (state, recovered) = match mode {
            Replacement::Manual => {
                assert_eq!(case.status(prepare(SECOND, 2))?, expected);
                case.call(op(SECOND, Step::Stage))?;
                case.call(op(SECOND, Step::Verify))?;
                (case.status(commit(SECOND))?, expected == Outcome::Ambiguous)
            }
            Replacement::Automatic => {
                let result = case.call(rescan_films())?;
                let installed = matches!(phase, "Installed" | "Recording");
                if installed || phase == "Committed" {
                    assert_eq!(result.operation, None, "{phase}");
                } else {
                    let resumed = result.operation.expect(phase);
                    assert_eq!(resumed.request, request, "{phase}");
                    assert_eq!(resumed.outcome, Outcome::Committed, "{phase}");
                }
                (case.status(op(&request, Step::Inspect))?, installed)
            }
        };
        assert_eq!(
            state,
            if recovered {
                Outcome::Recovered
            } else {
                Outcome::Committed
            },
            "{mode:?} {phase}"
        );
        assert!(!stage.try_exists()?);
        assert_eq!(fs::read(target)?, b"new");
        assert_eq!(fs::read(backup)?, b"old");
        assert_eq!(fs::read(case.root.join("replica.json"))?, remote);
        assert!(case.plan()?.is_empty(), "{phase}");
        drop(restarted);
        case.checkpoint(2, &[(2, MOVIE, MOVIE)])?;
    }
    Ok(())
}

fn download_duplicate_names(case: &Case) -> io::Result<()> {
    use sync_core::profile::Outcome as State;

    // One rescan installs all three files but returns only the last operation.
    let mut expected = std::collections::BTreeMap::from([
        (2, (MOVIE, &b"two"[..])),
        (3, ("movie-3.mp4", b"three")),
        (4, ("keep", b"four")),
    ]);
    let mut requests = std::collections::BTreeSet::new();
    case.hold("Intent")?;
    thread::scope(|scope| -> io::Result<()> {
        let reply = scope.spawn(|| case.call(rescan_films()));
        loop {
            case.paused("Intent")?;
            let intent = case.latest_download()?;
            assert_eq!(intent.outcome, State::Intent);
            assert_eq!(serde_json::to_value(&intent)?["download"], "Rescan");
            assert!(requests.insert(intent.id.clone()));
            let (name, bytes) = expected.remove(&intent.mapping.id).unwrap();
            assert_eq!(intent.mapping.local, name);
            case.hold("Staged")?;
            case.paused("Staged")?;
            let staged = case.latest_download()?;
            assert_eq!(staged.id, intent.id);
            assert!(matches!(staged.outcome, State::Staged(_)));
            case.hold("Verified")?;
            assert_eq!(case.paused_download()?, intent.id);
            case.hold("Committed")?;
            case.paused("Committed")?;
            let committed = case.latest_download()?;
            assert_eq!(committed.id, intent.id);
            assert_eq!(committed.mapping, intent.mapping);
            assert!(matches!(committed.outcome, State::Committed(_)));
            assert_eq!(fs::read(case.local.join(name))?, bytes);
            if expected.is_empty() {
                case.release()?;
                let scan = reply.join().unwrap()?;
                let last = scan.operation.unwrap();
                assert_eq!(last.request, intent.id);
                assert_eq!(last.remote, intent.mapping.id);
                assert_eq!(last.outcome, Outcome::Committed);
                assert_eq!(case.call(Command::Snapshot)?.cursor, scan.cursor);
                return Ok(());
            }
            case.hold("Intent")?;
        }
    })
}

#[test]
fn duplicate_names_rename_once_while_another_reservation_is_blocked() -> io::Result<()> {
    for phase in ["Staged", "Installed", "Committed"] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let listing = |name: &str| {
            case.files(&[
                (2, name, b"two"),
                (3, MOVIE, b"three"),
                (4, "keep", b"four"),
            ])
        };
        listing(MOVIE)?;
        download_duplicate_names(&case)?;
        let blocked = case.local.join("keep");
        fs::rename(&blocked, case.root.join("preserve"))?;
        fs::write(&blocked, b"unrelated")?;
        fs::write(case.local.join("taken.mp4"), b"taken")?;
        listing("taken.mp4")?;
        assert!(case.call(prepare(FOURTH, 4)).is_err());
        let original = case.local.join(MOVIE).metadata()?.ino();
        if phase == "Staged" {
            case.call(prepare(FOURTH, 2))?;
        } else {
            case.verify(FOURTH, 2)?;
        }
        let step = if phase == "Staged" {
            Step::Stage
        } else {
            Step::Commit
        };
        case.crash(owner, phase, op(FOURTH, step))?;
        let next = case.start()?;
        case.call(op(FOURTH, Step::Verify))?;
        case.call(commit(FOURTH))?;
        let movie = case.local.join("taken-2.mp4");
        assert_eq!(movie.metadata()?.ino(), original);
        assert_eq!(fs::read(movie)?, b"two");
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert_eq!(fs::read(case.local.join("movie-3.mp4"))?, b"three");
        assert_eq!(fs::read(case.local.join("taken.mp4"))?, b"taken");
        assert_eq!(fs::read(&blocked)?, b"unrelated");
        assert_eq!(fs::read(case.root.join("preserve"))?, b"four");
        let changes = case.plan()?;
        assert_eq!(changes.len(), 1);
        assert_eq!(
            (changes[0].remote, changes[0].action),
            (Some(4), Action::Blocked)
        );
        drop(next);
        case.checkpoint(
            4,
            &[
                (2, "taken.mp4", "taken-2.mp4"),
                (3, MOVIE, "movie-3.mp4"),
                (4, "keep", "keep"),
            ],
        )?;
    }
    Ok(())
}

fn verified_for_cancel(case: &Case, mode: Replacement) -> io::Result<(Owner, String)> {
    let owner = case.pair()?;
    match mode {
        Replacement::Manual => {
            case.verify(FIRST, 2)?;
            Ok((owner, FIRST.into()))
        }
        Replacement::Automatic => {
            let request = crash_download(case, owner, "Verified")?;
            let owner = case.start()?;
            assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Verified);
            Ok((owner, request))
        }
    }
}

#[test]
fn model_all_commit_cancel_stop_and_owner_death_orders() -> io::Result<()> {
    check_orders(Replacement::Manual)?;
    check_orders(Replacement::Automatic)
}

fn check_orders(mode: Replacement) -> io::Result<()> {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Event {
        Commit,
        Retry,
        Cancel,
        Stop,
        ContendAndRestart,
    }
    use Event::*;
    let mut schedules = vec![Vec::new()];
    for event in [Commit, Retry, Cancel, Stop, ContendAndRestart] {
        schedules = schedules
            .into_iter()
            .flat_map(|order| {
                (0..=order.len()).map(move |index| {
                    let mut next = order.clone();
                    next.insert(index, event);
                    next
                })
            })
            .collect();
    }
    schedules.retain(|order| order.iter().find(|e| matches!(e, Commit | Retry)) == Some(&Commit));
    assert_eq!(schedules.len(), 60);
    for order in schedules {
        let case = Case::new()?;
        let (mut owner, request) = verified_for_cancel(&case, mode)?;
        let target = case.local.join(MOVIE);
        let writes = order.iter().find(|e| matches!(e, Commit | Stop | Cancel)) == Some(&Commit);
        let mut published = None;
        let mut stopped = false;
        for event in &order {
            match event {
                Commit if writes => {
                    case.crash(owner, "Committed", commit(&request))?;
                    published = Some(target.metadata()?.ino());
                    owner = case.start()?;
                }
                Commit | Retry => {
                    let applied = case.status(commit(&request));
                    assert_eq!(
                        matches!(applied, Ok(Outcome::Committed)),
                        writes,
                        "{order:?}"
                    );
                }
                Cancel => {
                    let cancelled = case.status(op(&request, Step::Cancel))?;
                    assert_eq!(cancelled == Outcome::Cancelled, !writes, "{order:?}");
                }
                Stop => {
                    assert!(case.call(Command::Stop)?.stopped);
                    stopped = true;
                }
                ContendAndRestart => {
                    let mut loser = case.spawn()?;
                    wait(|| Ok(loser.0.try_wait()?.is_some()))?;
                    assert!(!loser.0.wait()?.success());
                    drop(owner);
                    owner = case.start()?;
                }
            }
            assert_eq!(
                case.call(Command::Snapshot)?.stopped,
                stopped,
                "{order:?} after {event:?}"
            );
            assert_eq!(
                target.try_exists()?,
                published.is_some(),
                "{order:?} after {event:?}"
            );
            if let Some(inode) = published {
                assert_eq!(target.metadata()?.ino(), inode, "{order:?} after {event:?}");
            }
        }
        case.call(Command::Start)?;
        let retry = case.status(commit(&request))?;
        assert_eq!(
            retry,
            if writes {
                Outcome::Committed
            } else {
                Outcome::Cancelled
            },
            "{order:?}"
        );
        assert!(!case.root.join(format!("{request}.stage")).try_exists()?);
        assert_eq!(case.settled_plan()?, [], "{order:?}");
        let cancelled = if writes {
            vec![]
        } else {
            vec![PathBuf::from(MOVIE)]
        };
        assert_eq!(case.deleted()?, cancelled, "{order:?}");
        if writes {
            assert_eq!(fs::read(target)?, b"old");
        }
        drop(owner);
        if writes {
            case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
        }
    }
    Ok(())
}

fn assert_refusal(reply: io::Result<Snapshot>, expected: &str) {
    let error = reply.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
    let message = error.to_string();
    assert_ne!(message, "Save barrier timeout.");
    assert_eq!(message, expected);
}

#[test]
fn a_late_remote_edit_or_missing_backup_blocks_the_commit() -> io::Result<()> {
    let mismatch = "The download no longer matches its file or folder. Sync checks both again.";
    for replace in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        if replace {
            first_download(&case)?;
            case.files(&[(2, MOVIE, b"new")])?;
        }
        let boundary = if replace { "Backup" } else { "Publishing" };
        case.hold("Verified")?;
        let request = thread::scope(|scope| -> io::Result<_> {
            let reply = scope.spawn(|| case.call(rescan_films()));
            let request = case.paused_download()?;
            case.hold(boundary)?;
            case.paused(boundary)?;
            case.files(&[(2, MOVIE, b"bad")])?;
            case.release()?;
            assert_refusal(reply.join().unwrap(), mismatch);
            Ok(request)
        })?;
        assert!(!case.local.join(MOVIE).try_exists()?);
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Ambiguous
        );
        drop(owner);
        let _next = case.start()?;
        let stage = case.root.join(format!("{request}.stage"));
        let expected = if replace { b"new" } else { b"old" };
        assert_eq!(fs::read(&stage)?, expected);
        case.files(&[(2, MOVIE, expected)])?;
        if replace {
            let backup = case.root.join(format!("{request}.previous"));
            let saved = case.root.join("saved");
            fs::rename(&backup, &saved)?;
            assert_refusal(case.call(commit(&request)), mismatch);
            assert_eq!(fs::read(&saved)?, b"old");
            assert!(!case.local.join(MOVIE).try_exists()?);
            fs::rename(saved, backup)?;
        }
        assert_eq!(case.status(commit(&request))?, Outcome::Recovered);
        assert_eq!(fs::read(case.local.join(MOVIE))?, expected);
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}

fn check_stopped_download(case: &Case, request: &str, inode: u64) -> io::Result<()> {
    let stage = case.root.join(format!("{request}.stage"));
    let before = case.call(Command::Snapshot)?;
    assert!(before.stopped);
    for (command, expected) in [
        (rescan_films(), "Sync is stopped. Run \"putio-sync start\"."),
        (
            commit(request),
            "Sync stopped. Start explicitly to continue.",
        ),
    ] {
        assert_refusal(case.call(command), expected);
        let after = case.call(op(request, Step::Inspect))?;
        assert!(after.stopped);
        assert_eq!(after.cursor, before.cursor);
        assert_eq!(after.operation.unwrap().outcome, Outcome::Verified);
        assert_eq!(stage.metadata()?.ino(), inode);
        assert_eq!(fs::read(&stage)?, b"old");
        assert!(!case.local.join(MOVIE).try_exists()?);
    }
    Ok(())
}

#[test]
fn restart_honors_stop_before_and_after_wal_checkpoint() -> io::Result<()> {
    use rusqlite::OptionalExtension;

    let case = Case::new()?;
    drop(case.pair()?);
    let path = case.root.join("runtime.sqlite");
    let db = Connection::open(&path).unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(db);
    let request = crash_download(&case, case.start()?, "Verified")?;
    assert!(case.root.join("runtime.sqlite-wal").metadata()?.len() > 0);
    let copies = tempfile::tempdir()?;
    let before_restart = copies.path().join("before-restart.sqlite");
    fs::copy(&path, &before_restart)?;
    let data: Option<Vec<u8>> =
        Connection::open_with_flags(before_restart, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row(
                "SELECT data FROM operations WHERE id=?1",
                [&request],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
    if let Some(data) = data {
        let operation: sync_core::profile::Operation = serde_json::from_slice(&data)?;
        assert!(
            !matches!(operation.outcome, sync_core::profile::Outcome::Verified(_)),
            "Verified was already checkpointed before restart"
        );
    }
    let owner = case.start()?;
    assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Verified);
    let inode = case.root.join(format!("{request}.stage")).metadata()?.ino();
    assert!(case.call(Command::Stop)?.stopped);
    drop(owner);
    for suffix in ["", "-wal", "-shm"] {
        let meta = fs::symlink_metadata(case.root.join(format!("runtime.sqlite{suffix}")))?;
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o077, 0);
        assert!(meta.len() > 0);
    }
    let copy = copies.path().join("without-sidecars.sqlite");
    fs::copy(&path, &copy)?;
    let stopped = |path: &Path| -> bool {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT stopped FROM runtime", [], |row| row.get(0))
            .unwrap()
    };
    assert!(!stopped(&copy));
    let next = case.start()?;
    check_stopped_download(&case, &request, inode)?;
    drop(next);
    let db = Connection::open(&path).unwrap();
    let result: (i64, i64, i64) = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(result, (0, 0, 0));
    drop(db);
    let checkpointed = copies.path().join("checkpointed.sqlite");
    fs::copy(&path, &checkpointed)?;
    assert!(stopped(&checkpointed));
    let _owner = case.start()?;
    check_stopped_download(&case, &request, inode)?;
    assert!(!case.call(Command::Start)?.stopped);
    assert_eq!(case.status(commit(&request))?, Outcome::Committed);
    assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    Ok(())
}

#[test]
fn stop_before_commit_rejects_retry_until_start() -> io::Result<()> {
    let case = Case::new()?;
    let request = crash_download(&case, case.pair()?, "Verified")?;
    let owner = case.start()?;
    assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Verified);
    let inode = case.root.join(format!("{request}.stage")).metadata()?.ino();
    case.call(Command::Stop)?;
    check_stopped_download(&case, &request, inode)?;
    drop(owner);
    let _next = case.start()?;
    check_stopped_download(&case, &request, inode)?;
    case.call(Command::Start)?;
    assert_eq!(case.status(commit(&request))?, Outcome::Committed);
    assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    Ok(())
}

#[test]
fn source_retries_are_bounded_persistent_cancellable_and_scoped() -> io::Result<()> {
    check_source_retries(Replacement::Manual)?;
    check_source_retries(Replacement::Automatic)
}

fn check_source_retries(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    let (owner, request) = match mode {
        Replacement::Manual => {
            case.call(prepare(FIRST, 2))?;
            case.call(prepare(SECOND, 2))?;
            (owner, FIRST.to_owned())
        }
        Replacement::Automatic => {
            let request = crash_download(&case, owner, "Intent")?;
            (case.start()?, request)
        }
    };
    let timeout = "Source read timed out.";
    let again = format!("{timeout} Repeat the step after the wait.");
    let exhausted =
        format!("{timeout} Check the source, then use operation retry before repeating the step.");
    let message = |attempt| if attempt == 3 { &exhausted } else { &again };
    let advice = |attempt| match mode {
        Replacement::Automatic => timeout,
        Replacement::Manual => message(attempt).as_str(),
    };
    let fault = case.root.join("source-timeout");
    let clock = case.root.join("clock-ms");
    let mut ms = 1_900_000_000_000_u128;
    fs::write(&clock, ms.to_string())?;
    fs::write(&fault, b"")?;
    case.crash(owner, "Deferred", op(&request, Step::Stage))?;
    let _restart = case.start()?;
    if matches!(mode, Replacement::Manual) {
        let error = case.call(op(SECOND, Step::Stage)).unwrap_err();
        assert_eq!(error.to_string(), again);
        assert_eq!(case.status(op(SECOND, Step::Cancel))?, Outcome::Cancelled);
    }
    for (i, backoff) in [1000, 2000, 4000].into_iter().enumerate() {
        let inspect = || -> io::Result<_> {
            Ok(case
                .call(op(&request, Step::Inspect))?
                .operation
                .unwrap()
                .retry
                .unwrap())
        };
        let saved = inspect()?;
        assert_eq!(usize::from(saved.attempts), i + 1);
        assert_eq!(&saved.message, message(i + 1));
        let deadline = saved
            .after
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert!((backoff..backoff + backoff / 2).contains(&(deadline - ms)));
        fs::remove_file(&fault)?;
        fs::write(&clock, (deadline - 1).to_string())?;
        for step in [Step::Stage, Step::Retry] {
            let error = case.call(op(&request, step)).unwrap_err();
            assert_eq!(error.to_string(), advice(i + 1));
            assert_eq!(inspect()?, saved);
        }
        assert!(!case.root.join(format!("{request}.stage")).try_exists()?);
        ms = deadline;
        fs::write(&clock, ms.to_string())?;
        if i < 2 {
            fs::write(&fault, b"")?;
            let error = case.call(op(&request, Step::Stage)).unwrap_err();
            assert_eq!(error.to_string(), advice(i + 2));
        } else {
            let error = case.call(op(&request, Step::Stage)).unwrap_err();
            assert_eq!(error.to_string(), advice(3));
            assert_eq!(inspect()?, saved);
            assert!(
                case.call(op(&request, Step::Retry))?
                    .operation
                    .unwrap()
                    .retry
                    .is_none()
            );
        }
    }
    match mode {
        Replacement::Manual => {
            case.verify(FIRST, 2)?;
            assert_eq!(case.status(commit(FIRST))?, Outcome::Committed);
        }
        Replacement::Automatic => {
            let finished = case.call(rescan_films())?.operation.unwrap();
            assert_eq!(finished.request, request);
            assert_eq!(finished.outcome, Outcome::Committed);
        }
    }
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn a_waiting_request_never_blocks_staging() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.call(prepare(FIRST, 2))?;
    case.call(prepare(SECOND, 2))?;
    drop(owner);
    let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
    let reserved: u64 = db
        .query_row("SELECT sum(reserved) FROM operations", [], |row| row.get(0))
        .unwrap();
    assert_eq!(reserved, 6);
    db.execute(
        "UPDATE operations SET reserved=?1 WHERE id=?2",
        rusqlite::params![i64::MAX, FIRST],
    )
    .unwrap();
    drop(db);
    let _restart = case.start()?;
    assert_eq!(case.status(op(SECOND, Step::Stage))?, Outcome::Staged);
    assert_eq!(fs::read(case.root.join(format!("{SECOND}.stage")))?, b"old");
    Ok(())
}

#[test]
fn owner_exit_identifies_fixture_validation_without_printing_credentials() -> io::Result<()> {
    let case = Case::new()?;
    let invalid = "synthetic-invalid-credential";
    let refused = |expected: &str| -> io::Result<()> {
        let Err(error) = case.start() else {
            panic!("started with invalid fixture settings");
        };
        let reason = error.to_string();
        assert!(!reason.contains(invalid));
        assert!(
            reason.contains("Validating fixture connection failed."),
            "{reason}"
        );
        assert!(reason.contains(expected), "{reason}");
        Ok(())
    };
    fs::write(case.root.join("credential"), invalid)?;
    refused("Invalid fixture credential.")?;
    fs::remove_file(case.root.join("endpoint"))?;
    refused("NotFound")
}

#[test]
fn copied_journal_and_replaced_lock_cannot_elect_another_owner() -> io::Result<()> {
    check_owner_exclusion(Replacement::Manual)?;
    check_owner_exclusion(Replacement::Automatic)
}

fn check_owner_exclusion(mode: Replacement) -> io::Result<()> {
    let first = Case::new()?;
    let owner = first.pair()?;
    let request = match mode {
        Replacement::Manual => {
            first.commit(FIRST, 2)?;
            FIRST.to_owned()
        }
        Replacement::Automatic => first_download(&first)?,
    };
    let lock = first.root.join("owner.lock");
    fs::rename(&lock, first.root.join("held"))?;
    let mut competing = first.spawn()?;
    wait(|| Ok(competing.0.try_wait()?.is_some()))?;
    assert!(!competing.0.wait()?.success());
    let reason = io::read_to_string(competing.0.stderr.take().unwrap())?;
    assert!(
        reason.contains("Opening fixture profile failed."),
        "{reason}"
    );
    assert!(reason.contains("Profile already owned"), "{reason}");
    assert_eq!(
        first.status(op(&request, Step::Inspect))?,
        Outcome::Committed
    );
    drop(owner);
    let other = Case::new()?;
    fs::copy(first.root.join("held"), other.root.join("owner.lock"))?;
    fs::copy(
        first.root.join("runtime.sqlite"),
        other.root.join("runtime.sqlite"),
    )?;
    let mut copied = other.spawn()?;
    wait(|| Ok(copied.0.try_wait()?.is_some()))?;
    assert!(!copied.0.wait()?.success());
    assert!(!other.root.join(sync_client::SOCKET).try_exists()?);
    Ok(())
}

#[test]
fn a_missing_or_inconsistent_checkpoint_cannot_be_reused() -> io::Result<()> {
    for damage in [
        "DELETE FROM directories",
        "DELETE FROM operations",
        "UPDATE directories SET revision=0",
        "UPDATE directories SET files=CAST('{}' AS BLOB)",
        "UPDATE directories SET names=CAST(replace(CAST(names AS TEXT),'movie.mp4','other.mp4') AS BLOB)",
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        first_download(&case)?;
        drop(owner);
        let db = Connection::open(case.root.join("runtime.sqlite")).unwrap();
        assert_eq!(db.execute(damage, []).unwrap(), 1);
        drop(db);
        let mut next = case.spawn()?;
        wait(|| Ok(next.0.try_wait()?.is_some() || case.call(Command::Snapshot).is_ok()))?;
        assert!(
            next.0.try_wait()?.is_some_and(|exit| !exit.success()),
            "reopened damaged evidence after {damage}"
        );
        assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    }
    Ok(())
}

fn download_intent(case: &Case, mode: Replacement) -> io::Result<(Owner, String)> {
    let owner = case.pair()?;
    match mode {
        Replacement::Manual => {
            assert_eq!(case.status(prepare(FIRST, 2))?, Outcome::Intent);
            Ok((owner, FIRST.into()))
        }
        Replacement::Automatic => {
            let request = crash_download(case, owner, "Intent")?;
            let owner = case.start()?;
            assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Intent);
            Ok((owner, request))
        }
    }
}

#[test]
fn lost_stage_and_verify_replies_cannot_authorize_publication() -> io::Result<()> {
    check_lost_replies(Replacement::Manual)?;
    check_lost_replies(Replacement::Automatic)
}

fn check_lost_replies(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (mut owner, request) = download_intent(&case, mode)?;
    for (step, phase, outcome) in [
        (Step::Stage, "Staged", Outcome::Staged),
        (Step::Verify, "Verified", Outcome::Verified),
    ] {
        assert_refusal(
            case.call(commit(&request)),
            "Stage and verify the operation before committing.",
        );
        case.crash(owner, phase, op(&request, step))?;
        owner = case.start()?;
        let snapshot = case.call(Command::Snapshot)?;
        for _ in 0..2 {
            assert_eq!(case.status(op(&request, step))?, outcome);
            assert!(!case.local.join(MOVIE).try_exists()?);
        }
        assert_eq!(snapshot.cursor, case.call(Command::Snapshot)?.cursor);
    }
    case.crash(owner, "Publishing", commit(&request))?;
    let _next = case.start()?;
    assert_eq!(
        case.status(op(&request, Step::Cancel)).unwrap_err().kind(),
        io::ErrorKind::Other
    );
    assert_eq!(case.status(commit(&request))?, Outcome::Recovered);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    Ok(())
}

#[test]
fn allocation_without_a_receipt_never_claims_an_existing_stage() -> io::Result<()> {
    check_unreceipted_stage(Replacement::Manual)?;
    check_unreceipted_stage(Replacement::Automatic)
}

fn check_unreceipted_stage(mode: Replacement) -> io::Result<()> {
    let case = Case::new()?;
    let (owner, request) = download_intent(&case, mode)?;
    let inspect = || {
        case.call(op(&request, Step::Inspect))
            .map(|reply| reply.warning)
    };
    assert_eq!(inspect()?, None);
    case.crash(owner, "Created", op(&request, Step::Stage))?;
    let _next = case.start()?;
    let stage = case.root.join(format!("{request}.stage"));
    assert_eq!(fs::read(&stage)?, b"");
    assert!(inspect()?.unwrap().contains("Cancel this request"));
    let message = case
        .call(op(&request, Step::Stage))
        .unwrap_err()
        .to_string();
    assert!(message.contains("Cancel this request and retry with a new request ID."));
    assert!(!message.contains(&format!("{request}.stage")));
    fs::write(&stage, b"preserve")?;
    assert_eq!(case.status(op(&request, Step::Cancel))?, Outcome::Cancelled);
    case.commit(SECOND, 2)?;
    assert_eq!(fs::read(&stage)?, b"preserve");
    let retained = inspect()?.unwrap();
    assert!(retained.contains("may still use disk space"));
    assert!(!retained.contains(request.as_str()));
    assert_eq!(case.call(op(SECOND, Step::Inspect))?.warning, None);
    fs::rename(&stage, case.root.join("saved"))?;
    assert_eq!(inspect()?, None);
    std::os::unix::fs::symlink("missing", &stage)?;
    assert_eq!(inspect()?, Some(retained));
    assert!(stage.is_symlink());
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn partial_stage_requires_a_verified_prefix_before_resuming_or_cleaning_up() -> io::Result<()> {
    for cancel in [false, true] {
        let case = Case::new()?;
        let owner = case.pair()?;
        let bytes: Vec<u8> = (0..100).collect();
        case.files(&[(2, MOVIE, &bytes)])?;
        let request = crash_download(&case, owner, "Allocated")?;
        let stage = case.root.join(format!("{request}.stage"));
        let inode = stage.metadata()?.ino();
        fs::write(&stage, &bytes[..68])?;
        let stopped = case.start()?;
        case.call(Command::Stop)?;
        drop(stopped);
        let _restart = case.start()?;
        assert!(case.call(op(&request, Step::Stage)).is_err());
        assert_eq!(fs::read(&stage)?, &bytes[..68]);
        assert!(!case.local.join(MOVIE).try_exists()?);
        case.call(Command::Start)?;
        let step = if cancel { Step::Cancel } else { Step::Stage };
        fs::write(&stage, &bytes[1..69])?;
        assert!(case.call(op(&request, step)).is_err());
        assert_eq!(fs::read(&stage)?, &bytes[1..69]);
        fs::write(&stage, &bytes[..68])?;
        if cancel {
            assert_eq!(case.status(op(&request, step))?, Outcome::Cancelled);
            assert!(!case.local.join(MOVIE).try_exists()?);
        } else {
            assert_eq!(case.status(op(&request, step))?, Outcome::Staged);
            case.call(op(&request, Step::Verify))?;
            case.call(commit(&request))?;
            assert_eq!(fs::read(case.local.join(MOVIE))?, bytes);
            assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
            assert!(case.plan()?.is_empty());
        }
        assert!(!stage.try_exists()?);
    }
    Ok(())
}

#[test]
fn remote_receipt_requires_fresh_matching_evidence_after_a_lost_reply() -> io::Result<()> {
    remote_receipt(None)
}

#[test]
fn remote_receipt_preserves_later_local_changes() -> io::Result<()> {
    for edit in ["revert", "atomic", "in-place", "delete"] {
        remote_receipt(Some(edit))?;
    }
    Ok(())
}

fn upload_listing(case: &Case, complete: bool) -> io::Result<sync_core::profile::Source> {
    upload_listing_for(case, complete, 7)
}

fn upload_listing_for(
    case: &Case,
    complete: bool,
    account: u64,
) -> io::Result<sync_core::profile::Source> {
    use sync_core::folders::{Catalog, Entry, FileId};
    use sync_core::profile::Source;
    let files = sync_testkit::replica(&case.root)?;
    let entries = std::iter::once(Entry {
        id: FileId::new(1),
        parent: FileId::ROOT,
        name: "Films".into(),
        directory: true,
        version: None,
    })
    .chain(files.iter().map(|(id, name, _)| Entry {
        id: FileId::new(*id),
        parent: FileId::new(1),
        name: name.clone(),
        directory: false,
        version: None,
    }));
    let mut catalog = Catalog::new(account, entries)?;
    if complete {
        catalog = catalog.with_complete_trees(&[FileId::new(1)])?;
    }
    Source::new(
        catalog,
        files.into_iter().map(|(id, _, v)| (id, v)).collect(),
    )
}

#[test]
fn upload_creation_without_a_durable_binding_stays_reserved() -> io::Result<()> {
    use putio_sdk::Upload;
    use sync_core::profile::{Profile, RemoteDecision};
    for saved in [false, true] {
        let case = Case::new()?;
        let owner = upload::baseline(&case)?;
        fs::write(case.local.join(MOVIE), b"new")?;
        drop(owner);
        let source = upload_listing(&case, true)?;
        let mut stored = None;
        let session = || Upload::restore("https://upload.put.io/files/unbound", 3).unwrap();
        let error = Profile::open(&case.root)?
            .begin_upload(&source, 3, "films", 2, SECOND, |_| {
                if saved {
                    stored = Some(session());
                }
                Err(io::ErrorKind::Interrupted.into())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(stored.is_some(), saved);
        let mut profile = Profile::open(&case.root)?;
        assert_eq!(
            profile.begin_upload(&source, 3, "films", 2, SECOND, |_| panic!("duplicate POST"))?,
            RemoteDecision::Inspect
        );
        assert!(
            profile
                .resume_upload(
                    &source,
                    SECOND,
                    &stored.unwrap_or_else(session),
                    2,
                    |_| panic!("unbound HEAD"),
                    |_, _, _| panic!("unbound PATCH"),
                )
                .is_err()
        );
        assert!(
            profile
                .remote_update(&source, 3, "films", 2, THIRD)
                .unwrap_err()
                .to_string()
                .contains(SECOND)
        );
    }
    Ok(())
}

#[test]
fn upload_resume_after_a_lost_patch_uses_the_persisted_interval() -> io::Result<()> {
    use putio_sdk::Upload;
    use sync_core::profile::{Profile, RemoteDecision, upload::Phase};
    use sync_testkit::api::{APPEND, CREATE, Client, OFFSET};
    let case = Case::new()?;
    let owner = upload::baseline(&case)?;
    let local = case.local.join(MOVIE);
    fs::write(&local, b"new")?;
    drop(owner);
    let source = upload_listing(&case, true)?;
    let server = Fixture::start(42)?;
    let client = Client::new(&server.address, server.token.clone())?;
    let session = || Upload::restore("https://upload.put.io/files/private-fixture", 3).unwrap();
    let open = || Profile::open(&case.root);
    let tus = "Tus-Resumable: 1.0.0\r\n";
    assert_eq!(
        open()?.begin_upload(&source, 3, "films", 2, SECOND, |_| {
            assert_eq!(
                client
                    .request(CREATE, &format!("{tus}Upload-Length: 3\r\n"), &[])?
                    .status,
                201
            );
            let runtime = Connection::open(case.root.join("runtime.sqlite")).unwrap();
            assert_eq!(
                runtime
                    .execute(
                        "UPDATE runtime SET stopped=1,cursor=cursor+1 WHERE stopped=0",
                        [],
                    )
                    .unwrap(),
                1
            );
            Ok(session())
        })?,
        RemoteDecision::Inspect
    );
    {
        let mut stopped = open()?;
        assert!(stopped.runtime()?.1);
        assert!(
            stopped
                .resume_upload(
                    &source,
                    SECOND,
                    &session(),
                    2,
                    |_| panic!("HEAD while stopped"),
                    |_, _, _| panic!("PATCH while stopped"),
                )
                .is_err()
        );
        stopped.stop(false)?;
    }
    let head = |_: &Upload| {
        let response = client.request(OFFSET, tus, &[])?;
        assert_eq!(response.status, 200);
        assert!(response.headers.contains("Upload-Length: 3"));
        Ok(response
            .headers
            .lines()
            .find_map(|line| line.strip_prefix("Upload-Offset: "))
            .unwrap()
            .parse::<u64>()
            .unwrap())
    };
    let send = |_: &Upload, offset, data: Vec<u8>| {
        let headers = format!(
            "{tus}Upload-Offset: {offset}\r\nContent-Type: application/offset+octet-stream\r\nX-Fixture-Drop-Reply: 1\r\n"
        );
        match client.request(APPEND, &headers, &data) {
            Err(e) => Err(e),
            Ok(_) => panic!("expected lost reply"),
        }
    };
    let attempt = || {
        open()?
            .upload_worker(std::time::SystemTime::now)
            .after_inspection()
            .step(&source, SECOND, &session(), 2, head, send)
    };
    assert_eq!(
        attempt().unwrap_err().to_string(),
        "Incomplete fixture response."
    );
    let owner = case.start()?;
    assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::Ambiguous);
    drop(owner);
    assert_eq!(
        open()?.begin_upload(&source, 3, "films", 2, SECOND, |_| panic!(
            "duplicate creation"
        ))?,
        RemoteDecision::Inspect
    );
    let other = Upload::restore("https://upload.put.io/files/other", 3).unwrap();
    assert!(
        open()?
            .resume_upload(&source, SECOND, &other, 2, head, send)
            .is_err()
    );
    fs::write(&local, b"New")?;
    assert!(attempt().is_err());
    fs::write(&local, b"new")?;
    let edit_after_probe = |session: &Upload| {
        let offset = head(session)?;
        assert_eq!(offset, 2);
        fs::write(&local, b"New")?;
        Ok(offset)
    };
    assert!(
        open()?
            .upload_worker(std::time::SystemTime::now)
            .after_inspection()
            .step(&source, SECOND, &session(), 2, edit_after_probe, send)
            .is_err()
    );
    assert_eq!(fs::read(&local)?, b"New");
    fs::write(&local, b"new")?;
    assert_eq!(
        attempt().unwrap_err().to_string(),
        "Incomplete fixture response."
    );
    assert_eq!(attempt()?, Phase::ReceiptUnknown);
    assert!(attempt().is_err());
    let record = server.finish()?;
    assert_eq!(
        record.requests,
        [CREATE, OFFSET, APPEND, OFFSET, OFFSET, APPEND, OFFSET]
    );
    assert_eq!(record.uploaded, b"new");
    let db = fs::read(case.root.join("runtime.sqlite"))?;
    let marker = b"private-fixture";
    assert!(!db.windows(marker.len()).any(|w| w == marker));
    Ok(())
}

fn remote_receipt(edit: Option<&str>) -> io::Result<()> {
    use sync_core::profile::{Profile, RemoteDecision};
    use sync_testkit::api::{APPEND, CREATE, Client};
    let case = Case::new()?;
    let owner = upload::baseline(&case)?;
    let local = case.local.join(MOVIE);
    let original = fs::read(&local)?;
    let inode = local.metadata()?.ino();
    fs::write(&local, b"new")?;
    assert_eq!(case.plan()?[0].action, Action::Upload);
    drop(owner);
    let listing = |complete| upload_listing(&case, complete);
    let source = || listing(true);
    let server = Fixture::start(42)?;
    let client = Client::new(&server.address, server.token.clone())?;
    let update = |request| -> io::Result<RemoteDecision> {
        let mut profile = Profile::open(&case.root)?;
        let decision =
            profile.remote_update(&source()?, profile.current()?.0, "films", 2, request)?;
        if let RemoteDecision::SubmitOnce(file) = decision {
            drop(profile);
            let profile = Profile::open(&case.root)?;
            let snapshot = source()?;
            let read = |range| profile.upload_bytes(&snapshot, request, range);
            assert!(read(0..0).is_err());
            assert!(read(2..4).is_err());
            assert!(read(0..u64::MAX).is_err());
            assert_eq!(read(1..2)?, b"e");
            fs::write(&local, b"New")?;
            assert!(read(1..3).is_err());
            fs::write(&local, b"new")?;
            let mut data = read(0..1)?;
            data.extend(read(1..3)?);
            assert_eq!(file.identity, local.metadata()?.ino());
            assert_eq!(data, b"new");
            let created =
                client.request(CREATE, "Tus-Resumable: 1.0.0\r\nUpload-Length: 3\r\n", &[])?;
            assert_eq!(created.status, 201);
            let reply = client.request(APPEND,
                "Tus-Resumable: 1.0.0\r\nUpload-Offset: 0\r\nContent-Type: application/offset+octet-stream\r\nX-Fixture-Drop-Reply: 1\r\n",
                &data);
            assert_eq!(
                reply.err().unwrap().to_string(),
                "Incomplete fixture response."
            );
        }
        Ok(decision)
    };
    assert!(matches!(update(SECOND)?, RemoteDecision::SubmitOnce(_)));
    fs::write(case.local.join("notes.txt"), b"user")?;
    let restart = case.start()?;
    let snapshot = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(snapshot.operation.unwrap().outcome, Outcome::Ambiguous);
    let warning = snapshot.warning.expect("missing session guidance");
    assert!(warning.contains("cannot confirm the upload session"));
    assert!(warning.contains("Do not resubmit"));
    assert!(case.call(commit(SECOND)).is_err());
    assert!(case.call(op(SECOND, Step::Cancel)).is_err());
    assert!(case.call(op(SECOND, Step::Rollback)).is_err());
    drop(restart);
    assert_eq!(update(SECOND)?, RemoteDecision::Inspect);
    let error = update(THIRD).unwrap_err().to_string();
    assert!(
        error.contains(SECOND) && error.contains("Inspect"),
        "{error}"
    );
    let restart = case.start()?;
    case.call(Command::SetLimit {
        revision: 3,
        kib: 200,
    })?;
    reconcile::other(&case)?;
    drop(restart);
    match edit {
        Some("atomic") => {
            let temp = case.local.join("temp");
            fs::write(&temp, b"later")?;
            fs::rename(temp, &local)?;
        }
        Some("in-place") => fs::write(&local, b"later")?,
        Some("revert") => {
            fs::write(&local, &original)?;
            assert_eq!(local.metadata()?.ino(), inode);
        }
        Some("delete") => fs::remove_file(&local)?,
        _ => {}
    }
    case.files(&[(2, MOVIE, b"bad"), (3, "other", b"x")])?;
    assert_eq!(update(SECOND)?, RemoteDecision::Inspect);
    let record = server.finish()?;
    assert_eq!(record.requests, [CREATE, APPEND]);
    assert_eq!(record.uploaded, b"new");
    assert_eq!(fs::read(case.local.join("notes.txt"))?, b"user");
    case.files(&[(2, "different", &record.uploaded), (3, "other", b"x")])?;
    assert_eq!(update(SECOND)?, RemoteDecision::Inspect);
    case.files(&[(2, MOVIE, &record.uploaded), (3, "other", b"x")])?;
    if edit == Some("revert") {
        {
            let mut profile = Profile::open(&case.root)?;
            let revision = profile.current()?.0;
            let error = profile
                .remote_update(&listing(false)?, revision, "films", 2, SECOND)
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Incomplete or changed folder scan"),
                "{error}"
            );
        }
        let owner = case.start()?;
        let config = fs::read_to_string(case.root.join("config.toml"))?;
        let configure = |config: String| -> io::Result<()> {
            let preview = case.call(Command::Preview {
                account: 7,
                revision: case.call(Command::Snapshot)?.revision,
                config,
            })?;
            let token = preview.folders.unwrap().preview.unwrap().token;
            case.call(Command::Apply { token })?;
            Ok(())
        };
        configure(format!("{config}\nexclude = ['{MOVIE}']\n"))?;
        drop(owner);
        assert_eq!(update(SECOND)?, RemoteDecision::Inspect);
        let _owner = case.start()?;
        assert_eq!(case.status(op(SECOND, Step::Inspect))?, Outcome::Ambiguous);
        configure(config)?;
        let plan = case.plan()?;
        assert!(
            plan.iter()
                .any(|item| item.remote == Some(2) && item.action == Action::Download),
            "{plan:?}"
        );
        case.call(Command::PrepareLocal {
            account: 7,
            revision: case.call(Command::Snapshot)?.revision,
            name: "films".into(),
            remote: 2,
            request: FOURTH.into(),
        })?;
        assert_eq!(case.status(op(FOURTH, Step::Stage))?, Outcome::Staged);
        assert_eq!(case.status(op(FOURTH, Step::Verify))?, Outcome::Verified);
        let refusal = case.call(commit(FOURTH)).unwrap_err().to_string();
        assert!(
            refusal.contains("File already reserved") && refusal.contains(SECOND),
            "{refusal}"
        );
        assert_eq!(fs::read(&local)?, original);
        assert_eq!(local.metadata()?.ino(), inode);
        assert_eq!(case.status(op(FOURTH, Step::Cancel))?, Outcome::Cancelled);
    }
    assert_eq!(update(SECOND)?, RemoteDecision::Recovered);
    assert_eq!(update(SECOND)?, RemoteDecision::Recovered);
    assert_eq!(fs::read(case.local.join("notes.txt"))?, b"user");
    fs::remove_file(case.local.join("notes.txt"))?;
    case.checkpoint(3, &[(2, MOVIE, MOVIE), (3, "other", "other")])?;
    let last = case.start()?;
    let recovered = case.call(op(SECOND, Step::Inspect))?;
    assert_eq!(recovered.operation.unwrap().outcome, Outcome::Recovered);
    assert!(recovered.warning.is_none());
    if let Some(edit) = edit {
        let plan = case.plan()?;
        if edit == "revert" {
            assert_eq!(fs::read(&local)?, original);
            assert_eq!(local.metadata()?.ino(), inode);
            assert_eq!(plan.len(), 1, "{plan:?}");
            assert_eq!(plan[0].remote, Some(2));
            assert_eq!(plan[0].action, Action::Upload);
        } else if edit == "delete" {
            assert!(!local.try_exists()?);
            assert_eq!(plan[0].action, Action::ReviewMissingLocal);
        } else {
            assert_eq!(fs::read(&local)?, b"later");
            let expected = if edit == "atomic" {
                Action::Blocked
            } else {
                Action::Upload
            };
            assert!(plan.iter().any(|item| item.action == expected), "{plan:?}");
        }
        return Ok(());
    }
    assert!(case.plan()?.is_empty());
    assert_eq!(fs::read(&local)?, b"new");
    drop(last);
    fs::write(&local, b"next")?;
    Profile::open(&case.root)?.deadlines().record_api(
        SystemTime::now() + Duration::from_secs(600),
        SystemTime::now(),
    )?;
    let mut limited = Profile::open(&case.root)?;
    assert!(
        limited
            .remote_update(&source()?, 4, "films", 2, FOURTH)
            .unwrap_err()
            .to_string()
            .contains("Rate limited")
    );
    assert!(limited.operation(7, FOURTH).is_err());
    Ok(())
}

#[test]
fn competing_confirmations_only_consume_one_verified_generation() -> io::Result<()> {
    let case = Case::new()?;
    let owner = case.pair()?;
    case.verify(FIRST, 2)?;
    case.verify(SECOND, 2)?;
    let (a, b) = thread::scope(|scope| {
        let a = scope.spawn(|| case.status(commit(FIRST)));
        let b = scope.spawn(|| case.status(commit(SECOND)));
        (a.join().unwrap(), b.join().unwrap())
    });
    let loser = match (a, b) {
        (Ok(Outcome::Committed), Err(_)) => SECOND,
        (Err(_), Ok(Outcome::Committed)) => FIRST,
        other => panic!("expected one receipt, got {other:?}"),
    };
    drop(owner);
    case.checkpoint(1, &[(2, MOVIE, MOVIE)])?;
    let _restart = case.start()?;
    assert!(case.call(commit(loser)).is_err());
    assert_eq!(case.status(op(loser, Step::Cancel))?, Outcome::Cancelled);
    assert_eq!(fs::read(case.local.join(MOVIE))?, b"old");
    assert!(case.plan()?.is_empty());
    Ok(())
}

#[test]
fn cancel_survives_cleanup_failure_and_never_unlinks_a_substitute() -> io::Result<()> {
    check_cleanup(Replacement::Manual)?;
    check_cleanup(Replacement::Automatic)
}

fn check_cleanup(mode: Replacement) -> io::Result<()> {
    for phase in ["CleanupPending", "Cleaned", "Cancelled"] {
        let case = Case::new()?;
        let (owner, request) = verified_for_cancel(&case, mode)?;
        let stage = case.root.join(format!("{request}.stage"));
        case.crash(owner, phase, op(&request, Step::Cancel))?;
        let _restart = case.start()?;
        if phase == "CleanupPending" {
            let saved = case.root.join("intact");
            fs::rename(&stage, &saved)?;
            fs::write(&stage, b"old")?;
            assert!(case.call(op(&request, Step::Cancel)).is_err());
            assert_eq!(case.status(commit(&request))?, Outcome::CleanupPending);
            assert_eq!(fs::read(&stage)?, b"old");
            fs::rename(&stage, case.root.join("other"))?;
            fs::rename(saved, &stage)?;
        }
        assert_eq!(case.status(op(&request, Step::Cancel))?, Outcome::Cancelled);
        assert!(!stage.try_exists()?);
        assert_eq!(case.status(commit(&request))?, Outcome::Cancelled);
        assert!(!case.local.join(MOVIE).try_exists()?);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Substitute {
    Copy,
    Original,
    Empty,
}

impl Substitute {
    fn populate(self, away: &Path, substitute: &Path) -> io::Result<()> {
        match self {
            Self::Copy => fs::copy(away.join(MOVIE), substitute.join(MOVIE)).map(drop),
            Self::Original => fs::rename(away.join(MOVIE), substitute.join(MOVIE)),
            Self::Empty => Ok(()),
        }
    }

    fn check(self, away: &Path, substitute: &Path, old: Option<u64>) -> io::Result<()> {
        match self {
            Self::Copy => {
                assert_eq!(Some(away.join(MOVIE).metadata()?.ino()), old);
                assert_eq!(fs::read(away.join(MOVIE))?, b"old");
                assert_eq!(fs::read(substitute.join(MOVIE))?, b"old");
            }
            Self::Original => {
                assert!(!away.join(MOVIE).try_exists()?);
                assert_eq!(Some(substitute.join(MOVIE).metadata()?.ino()), old);
                assert_eq!(fs::read(substitute.join(MOVIE))?, b"old");
                fs::rename(substitute.join(MOVIE), away.join(MOVIE))?;
            }
            Self::Empty => {
                assert!(
                    !away.join(MOVIE).try_exists()?,
                    "published outside the pair"
                );
                assert!(!substitute.join(MOVIE).try_exists()?);
            }
        }
        Ok(())
    }
}

#[test]
fn moving_the_root_before_install_keeps_the_stage_private() -> io::Result<()> {
    for (phase, replacing, substitute) in [
        ("BeforeBackup", true, Substitute::Copy),
        ("BeforeBackup", true, Substitute::Original),
        ("BeforeInstall", false, Substitute::Empty),
        ("BeforeInstall", true, Substitute::Empty),
    ] {
        let case = Case::new()?;
        let owner = case.pair()?;
        if replacing {
            first_download(&case)?;
        }
        case.files(&[(2, MOVIE, b"new")])?;
        let away = case.local.with_file_name("away");
        let old = replacing
            .then(|| case.local.join(MOVIE).metadata().map(|m| m.ino()))
            .transpose()?;
        case.hold("Verified")?;
        let (request, stage, inode) = thread::scope(|scope| -> io::Result<_> {
            let result = scope.spawn(|| case.call(rescan_films()));
            let request = case.paused_download()?;
            let stage = case.root.join(format!("{request}.stage"));
            let inode = stage.metadata()?.ino();
            case.hold(phase)?;
            case.paused(phase)?;
            fs::rename(&case.local, &away)?;
            fs::create_dir(&case.local)?;
            fs::copy(
                away.join(".putio-sync-root"),
                case.local.join(".putio-sync-root"),
            )?;
            substitute.populate(&away, &case.local)?;
            case.release()?;
            assert_refusal(
                result.join().unwrap(),
                "Restore the original drive, folder and marker. To replace it, confirm removal of the pair first.",
            );
            Ok((request, stage, inode))
        })?;
        assert_eq!(
            case.status(op(&request, Step::Inspect))?,
            Outcome::Ambiguous
        );
        assert!(stage.try_exists()?, "lost the private stage at {phase}");
        assert_eq!(stage.metadata()?.ino(), inode);
        assert_eq!(fs::read(&stage)?, b"new");
        let backup = case.root.join(format!("{request}.previous"));
        if phase == "BeforeBackup" {
            assert!(!backup.try_exists()?, "backed up through a moved root");
        } else if replacing {
            assert_eq!(fs::read(backup)?, b"old");
        }
        substitute.check(&away, &case.local, old)?;
        drop(owner);
        fs::rename(&case.local, case.local.with_file_name("substitute"))?;
        fs::rename(away, &case.local)?;
        let _owner = case.start()?;
        assert_eq!(case.status(commit(&request))?, Outcome::Recovered);
        assert_eq!(case.local.join(MOVIE).metadata()?.ino(), inode);
        assert_eq!(fs::read(case.local.join(MOVIE))?, b"new");
        assert!(case.plan()?.is_empty());
    }
    Ok(())
}

#[test]
fn refuse_changes_before_staging_and_at_the_exclusive_rename() -> io::Result<()> {
    let case = Case::new()?;
    let request = crash_download(&case, case.pair()?, "Intent")?;
    let owner = case.start()?;
    assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Intent);
    let target = case.local.join(MOVIE);
    let stage = case.root.join(format!("{request}.stage"));
    case.files(&[(2, MOVIE, b"new")])?;
    assert!(case.call(op(&request, Step::Stage)).is_err());
    assert!(!stage.try_exists()? && !target.try_exists()?);
    case.files(&[(2, MOVIE, b"old")])?;
    fs::write(&stage, b"unowned")?;
    assert!(case.call(op(&request, Step::Stage)).is_err());
    assert_eq!(fs::read(&stage)?, b"unowned");
    fs::rename(&stage, case.root.join("intact"))?;
    assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Intent);
    assert_eq!(case.status(op(&request, Step::Stage))?, Outcome::Staged);
    assert_eq!(case.status(op(&request, Step::Verify))?, Outcome::Verified);
    drop(owner);
    let _owner = case.start()?;
    let marker = case.local.join(".putio-sync-root");
    let saved = fs::read(&marker)?;
    fs::write(&marker, b"0123456789abcdef0123456789abcdef")?;
    assert!(case.call(commit(&request)).is_err());
    fs::write(&marker, &saved)?;
    let away = case.root.join("away");
    fs::rename(&case.local, &away)?;
    fs::create_dir(&case.local)?;
    fs::write(&marker, &saved)?;
    assert!(case.call(commit(&request)).is_err());
    assert_eq!(fs::read_dir(&case.local)?.count(), 1);
    fs::rename(&case.local, case.root.join("substitute"))?;
    fs::rename(away, &case.local)?;
    assert!(
        case.call(Command::Operation {
            account: 8,
            request: request.clone(),
            step: Step::Commit
        })
        .is_err()
    );
    case.files(&[(2, MOVIE, b"new")])?;
    assert!(case.call(commit(&request)).is_err());
    case.files(&[(2, MOVIE, b"old")])?;
    fs::write(&target, b"occupant")?;
    assert!(case.call(commit(&request)).is_err());
    assert_eq!(fs::read(&target)?, b"occupant");
    fs::rename(&target, case.root.join("first-arrival"))?;
    case.hold("BeforeInstall")?;
    thread::scope(|scope| -> io::Result<()> {
        let commit = scope.spawn(|| case.call(commit(&request)));
        case.paused("BeforeInstall")?;
        fs::write(&target, b"last-instant arrival")?;
        case.release()?;
        assert_refusal(
            commit.join().unwrap(),
            "Destination occupied. Keep both copies and move the new occupant aside before retrying.",
        );
        Ok(())
    })?;
    assert_eq!(fs::read(&target)?, b"last-instant arrival");
    assert_eq!(fs::read(&stage)?, b"old");
    assert!(case.call(commit(&request)).is_err());
    assert_eq!(fs::read(&target)?, b"last-instant arrival");
    Ok(())
}

#[test]
fn stale_configuration_and_paused_pair_cannot_publish() -> io::Result<()> {
    for mode in [Replacement::Manual, Replacement::Automatic] {
        let (case, _owner, request) = check_paused_publication(mode)?;
        assert_eq!(case.status(op(&request, Step::Cancel))?, Outcome::Cancelled);
    }
    Ok(())
}

#[test]
fn a_current_rescan_after_resume_finishes_the_verified_download() -> io::Result<()> {
    let (case, _owner, request) = check_paused_publication(Replacement::Automatic)?;
    let stage = case.root.join(format!("{request}.stage"));
    let inode = fs::metadata(stage)?.ino();
    let snapshot = case.call(Command::RescanLocal {
        account: 7,
        revision: 4,
        name: "films".into(),
    })?;
    let finished = snapshot.operation.expect("resumed download");
    assert_eq!(finished.request, request);
    assert_eq!(finished.outcome, Outcome::Committed);
    let movie = case.local.join(MOVIE);
    assert_eq!(fs::metadata(&movie)?.ino(), inode);
    assert_eq!(fs::read(movie)?, b"old");
    Ok(())
}

fn check_paused_publication(mode: Replacement) -> io::Result<(Case, Owner, String)> {
    let stale = "Operation changed or lacks verified evidence. Keep both copies and rescan. For an interrupted local commit, inspect the request and use operation rollback.";
    let paused = "Resume this folder pair before planning.";
    let case = Case::new()?;
    let (owner, request) = verified_for_cancel(&case, mode)?;
    let pause = |revision, paused| Command::Pause {
        account: 7,
        revision,
        name: "films".into(),
        paused,
    };
    case.call(pause(2, true))?;
    drop(owner);
    let owner = case.start()?;
    let refusal = match mode {
        Replacement::Manual => stale,
        Replacement::Automatic => paused,
    };
    assert_refusal(case.call(commit(&request)), refusal);
    case.call(Command::Stop)?;
    case.call(Command::Start)?;
    assert_eq!(case.plan().unwrap_err().to_string(), paused);
    case.call(pause(3, false))?;
    let command = match mode {
        Replacement::Manual => commit(&request),
        Replacement::Automatic => rescan_films(),
    };
    assert_refusal(case.call(command), stale);
    assert!(!case.local.join(MOVIE).try_exists()?);
    assert_eq!(case.status(op(&request, Step::Inspect))?, Outcome::Verified);
    Ok((case, owner, request))
}

#[test]
fn competing_owners_and_interrupted_schema_upgrade_preserve_pending_config() -> io::Result<()> {
    for phase in ["Migrating", "SchemaCommitted", "Migrated"] {
        for (exchanged, legacy) in [(false, true), (true, true), (false, false), (true, false)] {
            let case = Case::new()?;
            let next = "download_limit_kib = 250\n";
            let config = case.root.join("config.toml");
            let pending = case.root.join("config.pending");
            fs::write(&config, if exchanged { next } else { INITIAL })?;
            fs::write(&pending, if exchanged { INITIAL } else { next })?;
            let mut checkpoint =
                serde_json::json!({"active":INITIAL, "bindings":{}, "prepared":[next,{}]});
            if !legacy {
                let staged = if exchanged { &config } else { &pending };
                checkpoint["staged_inode"] = staged.metadata()?.ino().into();
            }
            let original = format!("7\n\0{checkpoint}");
            fs::write(case.root.join("sync.db"), &original)?;
            case.hold(phase)?;
            let mut owners = [case.spawn()?, case.spawn()?];
            case.paused(phase)?;
            wait(|| Ok(owners[0].0.try_wait()?.is_some() || owners[1].0.try_wait()?.is_some()))?;
            let exits = owners
                .iter_mut()
                .filter_map(|child| child.0.try_wait().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(exits.len(), 1);
            assert!(!exits[0].success());
            drop(owners);
            case.release()?;
            assert_eq!(fs::read_to_string(case.root.join("sync.db"))?, original);
            assert!(pending.try_exists()?);
            let expected = if exchanged { (8, 250) } else { (7, 100) };
            for _ in 0..2 {
                let _winner = case.start()?;
                let status = case.call(Command::Snapshot)?;
                assert_eq!((status.revision, status.download_limit_kib), expected);
                if legacy && !exchanged {
                    assert_eq!(fs::read_to_string(&pending)?, next);
                } else {
                    assert!(!pending.try_exists()?);
                }
                let active = if exchanged { next } else { INITIAL };
                assert_eq!(fs::read_to_string(&config)?, active);
            }
        }
    }
    Ok(())
}

#[test]
fn locked_or_newer_database_and_incompatible_client_fail_closed() -> io::Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let case = Case::new()?;
    fs::write(case.root.join("sync.db"), format!("7\n{INITIAL}"))?;
    let db = case.root.join("runtime.sqlite");
    let blocker = Connection::open(&db).unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o600))?;
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let reject = || -> io::Result<()> {
        let mut child = case.spawn()?;
        wait(|| Ok(child.0.try_wait()?.is_some()))?;
        assert!(!child.0.wait()?.success());
        assert_eq!(
            fs::read_to_string(case.root.join("sync.db"))?,
            format!("7\n{INITIAL}")
        );
        Ok(())
    };
    reject()?;
    blocker
        .execute_batch("ROLLBACK; PRAGMA user_version=99")
        .unwrap();
    reject()?;
    blocker.execute_batch("PRAGMA user_version=0").unwrap();
    drop(blocker);
    let _owner = case.start()?;
    let mut stream = UnixStream::connect(case.root.join(sync_client::SOCKET))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"[5,{\"SetLimit\":{\"revision\":7,\"kib\":123}}]\n")?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    assert!(reply.contains("different versions"), "{reply}");
    assert_eq!(case.call(Command::Snapshot)?.revision, 7);
    assert_eq!(fs::read_to_string(case.root.join("config.toml"))?, INITIAL);
    Ok(())
}
