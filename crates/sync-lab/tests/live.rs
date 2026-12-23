#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::{BufRead, BufReader, Lines, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use sync_lab::live::{End, Live, Step};
use sync_lab::{Cloud, Fault, Library, Link, host};
use tempfile::TempDir;

/// Requests that change something: folders created, uploads started, uploads sent, items deleted.
type Changes = [usize; 4];

struct Case {
    cloud: Cloud,
    live: Live,
    base: TempDir,
    before: Vec<(u64, u64, String)>,
    lines: RefCell<Vec<String>>,
    requests: RefCell<Vec<String>>,
}

fn items(cloud: &Cloud) -> Vec<(u64, u64, String)> {
    let items = cloud.library(|library| library.items(0));
    items
        .into_iter()
        .map(|item| (item.id, item.parent, item.name))
        .collect()
}

fn files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let (mut found, mut pending) = (Vec::new(), vec![root.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

impl Case {
    fn new() -> io::Result<Self> {
        let mut library = Library::new(7);
        let films = library.folder(0, "Films");
        library.file(films, "Film.mkv", 5_000);
        library.file(0, "sync-live-notes.txt", 50);
        let cloud = Cloud::start(library)?;
        let mut live = Live::new(env!("CARGO_BIN_EXE_lab-daemon").into(), "c0ffee".into());
        live.stand_in = Some((cloud.address(), cloud.certificate().to_vec()));
        (live.killed, live.stopped, live.kib) = (4 << 20, 4 << 20, 384);
        live.limit = Duration::from_secs(120);
        Ok(Self {
            before: items(&cloud),
            cloud,
            live,
            base: TempDir::new()?,
            lines: RefCell::default(),
            requests: RefCell::default(),
        })
    }

    fn say(&self, line: &str) {
        println!("{line}");
        self.lines.borrow_mut().push(line.into());
    }

    fn run(&self, mut on: impl FnMut(Step)) -> io::Result<End> {
        let end = self
            .live
            .run(self.base.path(), &self.cloud.token(), &mut |step, line| {
                self.say(line);
                on(step);
            });
        self.check_secrets()?;
        Ok(end)
    }

    fn clean(&self) -> io::Result<End> {
        let home = self.home()?;
        let token = self.cloud.token();
        let end = self
            .live
            .clean(&home, &token, &mut |_, line| self.say(line));
        self.check_secrets()?;
        Ok(end)
    }

    fn said(&self, text: &str) -> bool {
        self.lines.borrow().iter().any(|line| line.contains(text))
    }

    /// The private directory of the run.
    fn home(&self) -> io::Result<PathBuf> {
        let mut entries = fs::read_dir(self.base.path())?;
        Ok(entries.next().ok_or(io::ErrorKind::NotFound)??.path())
    }

    fn part(&self) -> io::Result<PathBuf> {
        let stage = |path: &PathBuf| path.extension().is_some_and(|kind| kind == "stage");
        let mut found = files(&self.home()?.join("p"))?.into_iter().filter(stage);
        found.next().ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn check_secrets(&self) -> io::Result<()> {
        let secrets = [self.cloud.token(), "lab-download-token".into()];
        let path = self.base.path().to_string_lossy();
        for secret in &secrets {
            assert!(!self.said(secret), "a secret is in the output");
            for file in files(self.base.path())? {
                let bytes = fs::read(&file)?;
                let found = bytes.windows(secret.len()).any(|w| w == secret.as_bytes());
                assert!(!found, "a secret is in {file:?}");
            }
        }
        assert!(!self.said(&path) && !self.said("https://"));
        Ok(())
    }

    fn requests(&self) -> Vec<String> {
        let mut requests = self.requests.borrow_mut();
        requests.extend(self.cloud.take_requests());
        requests.clone()
    }

    fn changes(&self) -> Changes {
        let requests = self.requests();
        let count = |start: &str| requests.iter().filter(|r| r.starts_with(start)).count();
        let changes = [
            count("POST /v2/files/create-folder"),
            count("POST https://upload.put.io/files/"),
            count("PATCH "),
            count("POST /v2/files/delete"),
        ];
        let reads = count("GET ") + count("POST /v2/files/list/continue");
        assert_eq!(changes.iter().sum::<usize>() + reads, requests.len());
        changes
    }

    fn untouched(&self) -> bool {
        items(&self.cloud) == self.before
    }
}

#[test]
fn a_run_proves_both_resumes_and_leaves_nothing_behind() -> io::Result<()> {
    let case = Case::new()?;
    assert_eq!(case.run(|_| ())?, End::Passed);
    assert_eq!(case.changes(), [1, 3, 3, 1]);
    assert!(case.untouched());
    assert!(case.said("Revision c0ffee"));
    assert_eq!(fs::read_dir(case.base.path())?.count(), 0);
    let requests = case.requests();
    let media = requests.iter().filter(|r| r.contains("s1.put.io"));
    let (whole, rest): (Vec<_>, Vec<_>) = media.partition(|r| r.ends_with(" bytes=0-"));
    assert_eq!((whole.len(), rest.len()), (3, 2), "{requests:?}");
    Ok(())
}

#[test]
fn a_daemon_that_starts_over_fails() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Killed {
            let part = fs::File::options().write(true).open(case.part().unwrap());
            part.unwrap().set_len(0).unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("started over"));
    assert_eq!(case.changes(), [1, 2, 2, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_daemon_that_starts_over_after_stop_fails() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Stopped {
            let part = fs::File::options().write(true).open(case.part().unwrap());
            part.unwrap().set_len(0).unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("started over"));
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_resume_too_late_to_tell_fails() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Killed {
            case.cloud.set_media_down(true);
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("nothing proves"));
    assert!(case.untouched());
    Ok(())
}

#[test]
fn wrong_bytes_fail() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Arrived {
            let local = files(&case.home().unwrap().join("local")).unwrap();
            let small = |path: &&PathBuf| path.to_string_lossy().ends_with("small.bin");
            let path = local.iter().find(small).unwrap();
            let mut bytes = fs::read(path).unwrap();
            bytes[40_000] ^= 1;
            fs::write(path, bytes).unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("differ from the uploaded"));
    assert!(case.untouched());
    Ok(())
}

#[test]
fn bytes_damaged_on_the_way_fail() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Uploaded {
            let items = items(&case.cloud);
            let big = items.iter().find(|item| item.2.ends_with("killed.bin"));
            case.cloud.damage_file(big.map(|item| item.2.as_str()));
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_change_on_put_io_fails() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Arrived {
            let small = items(&case.cloud).into_iter();
            let small = small.rev().find(|item| item.2.ends_with("small.bin"));
            let (id, ..) = small.unwrap();
            let renamed = case.cloud.library(|library| library.rename(id, "Other"));
            renamed.unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("Something changed"));
    assert!(case.untouched());
    Ok(())
}

#[test]
fn lost_replies_cause_no_second_submission() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| match step {
        Step::CreateFolder | Step::Delete => case.cloud.fail(0, Fault::LostReply),
        Step::Upload => case.cloud.fail(1, Fault::LostReply),
        _ => (),
    })?;
    assert_eq!(end, End::Passed);
    assert_eq!(case.changes(), [1, 3, 3, 1]);
    assert!(case.untouched());
    let lines = case.lines.borrow();
    let unclear = lines.iter().filter(|line| line.contains("No clear answer"));
    assert_eq!(unclear.count(), 5);
    Ok(())
}

#[test]
fn an_unclear_folder_stops_the_run() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::CreateFolder {
            case.cloud.fail(0, Fault::Unavailable);
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("Look for sync-live-") && case.said("unclear if put.io created"));
    assert_eq!(case.clean()?, End::Failed);
    assert_eq!(case.changes(), [1, 0, 0, 0]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn an_unclear_upload_stops_the_run_and_deletes_the_folder() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Upload {
            case.cloud.fail(1, Fault::Unavailable);
        }
    })?;
    assert_eq!(end, End::Failed);
    assert_eq!(case.changes(), [1, 1, 1, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_failed_cleanup_can_be_finished_for_the_recorded_folder_only() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| match step {
        Step::Upload => case.cloud.fail(0, Fault::Limited(1)),
        Step::Delete => case.cloud.fail(0, Fault::Unavailable),
        _ => (),
    })?;
    assert_eq!(end, End::Failed);
    assert_eq!(case.changes(), [1, 1, 0, 1]);
    let found = items(&case.cloud);
    let (id, _, name) = found.last().ok_or(io::ErrorKind::NotFound)?;
    assert!(case.said(&format!("Check by hand: folder {name}, ID {id}.")));

    let rename = |name: &str| case.cloud.library(|library| library.rename(*id, name));
    rename("Holiday")?;
    assert_eq!(case.clean()?, End::Failed);
    assert_eq!(case.changes(), [1, 1, 0, 1]);
    rename(name)?;

    let record = case.home()?.join("folder.json");
    let saved = fs::read_to_string(&record)?;
    fs::write(&record, saved.replace("\"account\":7", "\"account\":8"))?;
    assert_eq!(case.clean()?, End::NotRun);
    fs::write(
        &record,
        saved.replace(
            &format!("\"folder\":{{\"Id\":{id}}}"),
            "\"folder\":{\"Id\":0}",
        ),
    )?;
    assert_eq!(case.clean()?, End::NotRun);
    assert_eq!(case.changes(), [1, 1, 0, 1]);

    fs::write(&record, saved)?;
    assert_eq!(case.clean()?, End::Passed);
    assert_eq!(case.changes(), [1, 1, 0, 2]);
    assert!(case.untouched());
    assert_eq!(fs::read_dir(case.base.path())?.count(), 0);
    Ok(())
}

#[test]
fn a_refused_token_changes_nothing() -> io::Result<()> {
    let case = Case::new()?;
    let base = case.base.path();
    for token in ["other-token", "", "two words"] {
        let end = case.live.run(base, token, &mut |_, line| case.say(line));
        assert_eq!(end, End::NotRun);
    }
    assert!(!case.said("other-token") && !case.said("two words"));
    assert_eq!(case.changes(), [0; 4]);
    assert_eq!(fs::read_dir(base)?.count(), 0);
    Ok(())
}

#[test]
fn a_slow_sign_in_does_not_hide_a_resume() -> io::Result<()> {
    let case = Case::new()?;
    let slow = |delay| {
        case.cloud.set_link(Link {
            delay: Duration::from_millis(delay),
            pace: Duration::ZERO,
        });
    };
    let end = case.run(|step| match step {
        Step::Killed | Step::Stopped => slow(900),
        Step::Resumed => slow(0),
        _ => (),
    })?;
    assert_eq!(end, End::Passed);
    Ok(())
}

#[test]
fn a_crash_of_the_check_still_cleans_up() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Uploaded {
            panic!("planned");
        }
    })?;
    assert_eq!(end, End::Failed);
    assert_eq!(case.changes(), [1, 2, 2, 1]);
    assert!(case.untouched());
    assert!(case.home()?.join("folder.json").try_exists()?);
    assert_eq!(case.clean()?, End::Passed);
    assert_eq!(fs::read_dir(case.base.path())?.count(), 0);
    Ok(())
}

#[test]
fn a_daemon_that_cannot_start_changes_nothing() -> io::Result<()> {
    for program in ["/usr/bin/false", "/missing"] {
        let mut case = Case::new()?;
        case.live.program = program.into();
        assert_eq!(case.run(|_| ())?, End::NotRun);
        assert_eq!(case.changes(), [0; 4]);
        assert!(case.said("Not run."));
        assert_eq!(case.clean()?, End::Passed);
        assert!(case.said("created no folder") && !case.said("is gone"));
    }
    Ok(())
}

#[test]
fn an_upload_without_an_answer_keeps_its_warning_when_time_is_over() -> io::Result<()> {
    let mut case = Case::new()?;
    case.live.limit = Duration::from_secs(8);
    let end = case.run(|step| {
        if step == Step::Upload {
            case.cloud.fail(1, Fault::Stall);
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("Out of time.") && case.said("in the root folder later"));
    assert_eq!(case.changes(), [1, 1, 1, 1]);
    assert!(case.untouched());
    Ok(())
}

/// The command itself, in the middle of the first download.
type Running = (Child, Lines<BufReader<ChildStdout>>);

fn command(case: &Case, args: &[&OsStr]) -> io::Result<Running> {
    let files = TempDir::new()?;
    let certificate = files.path().join("ca.der");
    fs::write(&certificate, case.cloud.certificate())?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_lab-live"))
        .arg("--change-files-on-this-account")
        .args(args)
        .env_clear()
        .env("TMPDIR", case.base.path())
        .env(host::ROUTE, case.cloud.address().to_string())
        .env(host::CERTIFICATE, certificate)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or(io::ErrorKind::NotFound)?;
    input.write_all(case.cloud.token().as_bytes())?;
    drop(input);
    let output = child.stdout.take().ok_or(io::ErrorKind::NotFound)?;
    let mut lines = BufReader::new(output).lines();
    case.say(&lines.next().ok_or(io::ErrorKind::UnexpectedEof)??);
    Ok((child, lines))
}

fn downloading(case: &Case) -> io::Result<Running> {
    let (child, mut lines) = command(case, &[])?;
    while !case.said("put.io lists 2 files") {
        case.say(&lines.next().ok_or(io::ErrorKind::UnexpectedEof)??);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while case.part().is_err() {
        assert!(Instant::now() < deadline, "no download");
        thread::sleep(Duration::from_millis(10));
    }
    Ok((child, lines))
}

fn signal(child: &Child, name: &str) -> io::Result<()> {
    let id = child.id().to_string();
    let status = Command::new("kill").args(["-s", name, &id]).status()?;
    assert!(status.success());
    Ok(())
}

fn serves(home: &Path) -> bool {
    UnixStream::connect(home.join("p/owner.sock")).is_ok()
}

#[test]
fn an_interrupted_command_cleans_up() -> io::Result<()> {
    for name in ["INT", "TERM"] {
        let case = Case::new()?;
        let (mut child, lines) = downloading(&case)?;
        signal(&child, name)?;
        for line in lines {
            case.say(&line?);
        }
        assert_eq!(child.wait()?.code(), Some(1), "{name}");
        assert!(case.said("Interrupted.") && case.said("The folder is gone from put.io."));
        assert_eq!(case.changes(), [1, 2, 2, 1]);
        assert!(case.untouched());
        assert!(!serves(&case.home()?));
        case.check_secrets()?;
    }
    Ok(())
}

#[test]
fn a_killed_command_ends_its_daemon_and_can_be_cleaned_up() -> io::Result<()> {
    let case = Case::new()?;
    let (mut child, _lines) = downloading(&case)?;
    let home = case.home()?;
    assert!(serves(&home));
    signal(&child, "KILL")?;
    child.wait()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while serves(&home) {
        assert!(Instant::now() < deadline, "the daemon still runs");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!case.untouched());
    assert_eq!(case.clean()?, End::Passed);
    assert_eq!(case.changes(), [1, 2, 2, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn an_interruption_while_put_io_asks_to_wait_creates_nothing() -> io::Result<()> {
    let case = Case::new()?;
    case.cloud.fail(0, Fault::Last(60));
    let end = case.run(|step| {
        if step == Step::CreateFolder {
            let stop = case.live.stop.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                stop.store(true, Ordering::Relaxed);
            });
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("The run created no folder on put.io."));
    assert_eq!(case.changes(), [0; 4]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn an_interrupted_cleanup_finishes() -> io::Result<()> {
    let case = Case::new()?;
    let (mut child, _lines) = downloading(&case)?;
    signal(&child, "KILL")?;
    child.wait()?;
    let delay = Duration::from_millis(500);
    case.cloud.set_link(Link {
        delay,
        ..Link::default()
    });
    let home = case.home()?;
    let name = home.file_name().ok_or(io::ErrorKind::NotFound)?;
    let (mut child, lines) = command(&case, &["--clean".as_ref(), name])?;
    assert!(case.said("Deleting folder"));
    signal(&child, "INT")?;
    for line in lines {
        case.say(&line?);
    }
    assert_eq!(child.wait()?.code(), Some(0));
    assert_eq!(case.changes(), [1, 2, 2, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_run_that_cannot_save_its_record_creates_nothing() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::CreateFolder
            && let Ok(home) = case.home()
        {
            let record = home.join("folder.json");
            fs::remove_file(&record).expect("a saved record");
            fs::create_dir(record).expect("a directory in its place");
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("The run created no folder on put.io."));
    assert_eq!(case.changes(), [0; 4]);
    assert!(case.untouched());
    Ok(())
}
