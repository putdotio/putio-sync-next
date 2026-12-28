#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::{BufRead, BufReader, Lines, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use sync_lab::live::{End, Live, Step};
use sync_lab::{Cloud, Fault, Frame, Library, Link, host};
use tempfile::TempDir;

/// Requests that change something: folders created, uploads started, uploads sent, items deleted.
type Changes = [usize; 4];

const RENAME: &str = "POST /v2/files/rename";
const MOVE: &str = "POST /v2/files/move";
/// Requests of the check between its message about the rename or the move and the change itself.
const CHECKS: usize = 3;

struct Case {
    cloud: Cloud,
    live: Live,
    base: TempDir,
    /// Whether put.io tells Sync about the file that nobody asks it to look for.
    tells: Cell<bool>,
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
        cloud.allow_overwrites();
        cloud.allow_renames();
        let mut live = Live::new(env!("CARGO_BIN_EXE_lab-daemon").into(), "c0ffee".into());
        live.stand_in = Some((cloud.address(), cloud.certificate().to_vec()));
        (live.killed, live.stopped, live.kib) = (4 << 20, 4 << 20, 384);
        live.limit = Duration::from_secs(120);
        live.update = Duration::from_secs(10);
        live.quiet = Duration::from_secs(3);
        Ok(Self {
            before: items(&cloud),
            cloud,
            live,
            base: TempDir::new()?,
            tells: Cell::new(true),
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
                if step == Step::Unasked && self.tells.get() {
                    let text = r#"{"type":"file_create","value":{}}"#;
                    self.cloud.tell(Frame::Text(text.into()));
                }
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
        let known = changes.iter().sum::<usize>() + reads + count(RENAME) + count(MOVE);
        assert_eq!(known, requests.len());
        changes
    }

    /// How often the run sent a rename and a move.
    fn places(&self) -> [usize; 2] {
        let requests = self.requests();
        [RENAME, MOVE].map(|start| requests.iter().filter(|r| r.starts_with(start)).count())
    }

    /// Path of a file of the run on this computer.
    fn local(&self, end: &str) -> io::Result<PathBuf> {
        let mut local = files(&self.home()?.join("local"))?.into_iter();
        local
            .find(|path| path.to_string_lossy().ends_with(end))
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn small(&self) -> io::Result<PathBuf> {
        self.local("small.bin")
    }

    /// The file of the run on put.io whose name ends like this.
    fn remote(&self, end: &str) -> io::Result<(u64, u64, String)> {
        let mut found = items(&self.cloud).into_iter().rev();
        found
            .find(|item| item.2.ends_with(end))
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn untouched(&self) -> bool {
        items(&self.cloud) == self.before
    }
}

#[test]
fn a_run_proves_both_resumes_and_leaves_nothing_behind() -> io::Result<()> {
    let case = Case::new()?;
    let sizes = RefCell::new(Vec::new());
    let renamed = RefCell::new(Vec::new());
    case.tells.set(false);
    let end = case.run(|step| {
        match step {
            Step::Unasked => {
                case.cloud.hold();
                let (id, parent, _) = case.remote("noticed.bin").unwrap();
                case.cloud.tell(Frame::Text(format!(
                    r#"{{"type":"file_create","value":{{"id":{id},"parent_id":{parent}}}}}"#
                )));
            }
            Step::Receiving => case.cloud.release(),
            _ => (),
        }
        if matches!(step, Step::Replaced | Step::Delete) {
            let size = fs::metadata(case.small().unwrap()).unwrap().len();
            sizes.borrow_mut().push(size);
        }
        if step == Step::Arrived
            && let Ok((id, _, name)) = case.remote("-inner")
        {
            // A late new time of the folder is no change by Sync.
            let touched = case.cloud.library(|library| library.rename(id, name));
            touched.unwrap();
        }
        let end = match step {
            Step::Rename => "killed.bin",
            Step::Move => "renamed.bin",
            Step::Delete => "renamed.bin",
            _ => return,
        };
        let path = case.local(end).unwrap();
        let folder = path.parent().unwrap().to_string_lossy();
        assert_eq!(folder.ends_with("-inner"), step == Step::Delete);
        let inode = fs::metadata(&path).unwrap().ino();
        let id = case.remote(end).unwrap().0;
        renamed.borrow_mut().push((id, inode));
        assert_eq!(case.local("killed.bin").is_ok(), step == Step::Rename);
    })?;
    assert_eq!(end, End::Passed);
    assert_eq!(*sizes.borrow(), [64 * 1024, 96 * 1024]);
    assert_eq!(case.changes(), [2, 5, 5, 2]);
    assert!(case.untouched());
    assert!(!case.said("Timeline"));
    assert!(case.said("logged no disconnect in 3 quiet seconds"));
    assert!(!case.said("stayed open"));
    assert!(case.said("First saw bytes of the new file in private storage"));
    assert!(case.said("new file arrived without a command"));
    for what in ["overwritten", "deleted"] {
        assert!(case.said(&format!("ID of the {what} file, put.io answers: an error.")));
    }
    assert!(case.said("Revision c0ffee"));
    assert_eq!(case.places(), [1, 1]);
    let renamed = renamed.borrow();
    assert!(
        renamed.len() == 3 && renamed.iter().all(|file| *file == renamed[0]),
        "{renamed:?}"
    );
    assert!(case.said("Sync renamed the same local file"));
    assert!(case.said("Sync moved the same local file"));
    assert!(case.said("put.io replaced ID ") && case.said("No second copy exists."));
    assert_eq!(fs::read_dir(case.base.path())?.count(), 0);
    let requests = case.requests();
    let media = requests.iter().filter(|r| r.contains("s1.put.io"));
    let (whole, rest): (Vec<_>, Vec<_>) = media.partition(|r| r.ends_with(" bytes=0-"));
    assert_eq!((whole.len(), rest.len()), (5, 2), "{requests:?}");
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
            let path = case.small().unwrap();
            let mut bytes = fs::read(&path).unwrap();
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
        Step::Replace => case.cloud.fail(3, Fault::LostReply),
        Step::Rename | Step::Move => case.cloud.fail(CHECKS, Fault::LostReply),
        Step::Trash => case.cloud.fail(2, Fault::LostReply),
        _ => (),
    })?;
    assert_eq!(end, End::Passed);
    assert_eq!(case.changes(), [2, 5, 5, 2]);
    assert_eq!(case.places(), [1, 1]);
    assert!(case.untouched());
    let lines = case.lines.borrow();
    let unclear = lines.iter().filter(|line| line.contains("No clear answer"));
    assert_eq!(unclear.count(), 11);
    Ok(())
}

/// Run until put.io lists the new version, and then do `action` once.
fn replaced(case: &Case, action: impl Fn()) -> io::Result<()> {
    let end = case.run(|step| {
        if step == Step::Replaced {
            action();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert_eq!(case.changes(), [1, 4, 4, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_daemon_that_keeps_the_old_bytes_fails() -> io::Result<()> {
    let case = Case::new()?;
    replaced(&case, || case.cloud.set_media_down(true))?;
    assert!(case.said("did not finish the new version"));
    assert_eq!(fs::metadata(case.small()?)?.len(), 64 * 1024);
    Ok(())
}

#[test]
fn a_daemon_that_creates_a_second_copy_fails() -> io::Result<()> {
    let case = Case::new()?;
    replaced(&case, || {
        let small = case.small().unwrap();
        let second = small.to_string_lossy().replace("small.bin", "small-2.bin");
        fs::copy(&small, second).unwrap();
    })?;
    assert!(case.said("can be a second copy"));
    Ok(())
}

#[test]
fn a_daemon_that_writes_another_file_again_fails() -> io::Result<()> {
    let case = Case::new()?;
    let kept = RefCell::new(None);
    replaced(&case, || {
        let small = case.small().unwrap();
        let other = small.to_string_lossy().replace("small.bin", "killed.bin");
        let copy = case.base.path().join("copy");
        fs::copy(&other, &copy).unwrap();
        // While this is open, the download cannot get the inode of the replaced file.
        *kept.borrow_mut() = Some(fs::File::open(&other).unwrap());
        fs::rename(copy, other).unwrap();
    })?;
    assert!(case.said("wrote another file again"));
    Ok(())
}

/// Lose the request after `skip` others of the overwrite.
fn unclear_overwrite(skip: usize, sent: usize) -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Replace {
            case.cloud.fail(skip, Fault::Unavailable);
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("No clear answer") && case.said("unclear if put.io replaced"));
    assert_eq!(case.changes(), [1, 4, sent, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn an_unclear_start_of_the_overwrite_stops_the_run() -> io::Result<()> {
    unclear_overwrite(0, 3)
}

#[test]
fn an_unclear_overwrite_stops_the_run() -> io::Result<()> {
    unclear_overwrite(3, 4)
}

/// Make a change just before the overwrite. The check must refuse and leave everything as it is.
fn refused_overwrite(
    change: impl Fn(&mut Library, (u64, u64, String)) -> io::Result<()>,
) -> io::Result<()> {
    let case = Case::new()?;
    let expected = RefCell::new(None);
    let end = case.run(|step| {
        if step == Step::Replace {
            let mut found = items(&case.cloud).into_iter().rev();
            let small = found.find(|item| item.2.ends_with("small.bin")).unwrap();
            case.cloud
                .library(|library| change(library, small))
                .unwrap();
            *expected.borrow_mut() = Some(items(&case.cloud));
        } else if step == Step::Problem
            && let Some(expected) = expected.borrow_mut().take()
        {
            assert_eq!(items(&case.cloud), expected);
        }
    })?;
    assert!(expected.borrow().is_none());
    assert_eq!(end, End::Failed);
    assert!(case.said("was not replaced"));
    assert_eq!(case.changes()[..3], [1, 4, 3]);
    Ok(())
}

#[test]
fn no_overwrite_while_the_root_folder_has_the_same_name() -> io::Result<()> {
    refused_overwrite(|library, (_, _, name)| {
        library.file(0, name, 10);
        Ok(())
    })
}

#[test]
fn no_overwrite_in_a_renamed_folder() -> io::Result<()> {
    refused_overwrite(|library, (_, folder, _)| library.rename(folder, "Holiday"))
}

#[test]
fn no_overwrite_after_the_folder_is_gone() -> io::Result<()> {
    refused_overwrite(|library, (_, folder, _)| library.remove(folder))
}

#[test]
fn no_overwrite_of_a_file_that_is_not_the_uploaded_one() -> io::Result<()> {
    refused_overwrite(|library, (id, ..)| library.overwrite(id, 10).map(drop))
}

/// Run with `action` at one step of the rename or the move. The check must fail and still clean up.
fn failed(at: Step, places: [usize; 2], action: impl Fn(&Case)) -> io::Result<Case> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == at {
            action(&case);
        }
    })?;
    assert_eq!(end, End::Failed);
    let folders = if matches!(at, Step::Move | Step::Moved) {
        2
    } else {
        1
    };
    assert_eq!(case.changes(), [folders, 4, 4, 1]);
    assert_eq!(case.places(), places);
    assert!(case.untouched());
    Ok(case)
}

/// The steps after each change of a place, with the requests sent until then.
const PLACES: [(Step, [usize; 2], &str); 2] = [
    (Step::Renamed, [1, 0], "rename"),
    (Step::Moved, [1, 1], "move"),
];

#[test]
fn a_daemon_that_does_not_follow_fails() -> io::Result<()> {
    for ((step, places, word), old) in PLACES.into_iter().zip(["killed.bin", "renamed.bin"]) {
        let case = failed(step, places, |case| {
            let file = fs::File::options()
                .append(true)
                .open(case.local(old).unwrap());
            file.unwrap().write_all(b"mine").unwrap();
        })?;
        assert!(case.said(&format!("did not follow the {word}")));
        let path = case.local(old)?;
        assert_eq!(path.parent(), Some(case.home()?.join("local").as_path()));
    }
    Ok(())
}

#[test]
fn a_daemon_that_downloads_after_a_rename_or_move_fails() -> io::Result<()> {
    for (step, places, word) in PLACES {
        let case = failed(step, places, |case| {
            let (id, ..) = case.remote("renamed.bin").unwrap();
            let rewritten = case.cloud.library(|library| library.rewrite(id, 4 << 20));
            rewritten.unwrap();
        })?;
        assert!(case.said(&format!("downloads bytes after the {word}")));
    }
    Ok(())
}

#[test]
fn a_daemon_that_writes_a_moved_file_again_fails() -> io::Result<()> {
    let case = Case::new()?;
    let moved = Cell::new(false);
    let end = case.run(|step| {
        if step == Step::Moved {
            moved.set(true);
        } else if step == Step::Arrived && moved.get() {
            let copy = case.base.path().join("copy");
            let path = case.local("renamed.bin").unwrap();
            fs::copy(&path, &copy).unwrap();
            fs::rename(copy, path).unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("wrote a file again after the move"));
    assert_eq!(case.places(), [1, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn timeline_distinguishes_background_checks_and_deferred_publication() -> io::Result<()> {
    let mut case = Case::new()?;
    case.live.timeline = true;
    case.tells.set(false);
    let notify = |name| {
        let (id, parent, _) = case.remote(name).unwrap();
        case.cloud.tell(Frame::Text(format!(
            r#"{{"type":"file_create","value":{{"id":{id},"parent_id":{parent}}}}}"#
        )));
    };
    let mut quiet = false;
    let end = case.run(|step| match step {
        Step::Quiet => {
            case.cloud.take_requests();
            quiet = true;
            notify("Film.mkv");
        }
        Step::Upload if quiet => {
            // The daemon asks for the account after consuming every page of the full listing.
            let mut listed = 0;
            let mut finished = false;
            sync_lab::installed::wait("background listing did not finish", || {
                for line in case.cloud.take_requests() {
                    if line.starts_with("GET /v2/files/list?") {
                        listed += 1;
                    }
                    finished |= listed == 3 && line.starts_with("GET /v2/account/info?");
                }
                Ok(finished && case.cloud.open() == 0)
            })
            .unwrap();
        }
        Step::Unasked => {
            case.cloud.hold();
            notify("noticed.bin");
        }
        Step::Receiving => {
            notify("noticed.bin");
            let (sent, heard) = std::sync::mpsc::channel();
            case.cloud.tell(Frame::Barrier(sent));
            heard.recv_timeout(Duration::from_secs(2)).unwrap();
            case.cloud.release();
        }
        _ => (),
    })?;
    assert_eq!(end, End::Passed);
    let lines = case.lines.borrow();
    let trace = lines
        .iter()
        .find(|line| line.starts_with("Timeline ms:"))
        .unwrap();
    assert!(!trace.contains("noticed.bin") && !trace.contains("Film.mkv"));
    if let Some((before, _)) = trace.split_once("CommitReturned") {
        assert!(before.contains("Installed"), "{trace}");
    }
    let mut rest = trace.as_str();
    for expected in [
        "arrived +",
        "; -",
        "Batch 1",
        "WaitMs",
        "Full",
        "List",
        "Targeted",
        "List",
        "Download",
        "Deferred",
        "Targeted",
        "List",
        "Installed",
    ] {
        rest = rest
            .split_once(expected)
            .unwrap_or_else(|| panic!("missing {expected}: {trace}"))
            .1;
    }
    Ok(())
}

#[test]
fn a_daemon_that_hears_nothing_fails() -> io::Result<()> {
    let case = Case::new()?;
    case.tells.set(false);
    assert_eq!(case.run(|_| ())?, End::Failed);
    assert!(case.said("did not notice the new file within 10 s"));
    assert_eq!(case.changes(), [2, 5, 5, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_connection_that_put_io_leaves_silent_is_reported() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Quiet {
            case.cloud.tell(Frame::Silence);
        }
    })?;
    assert_eq!(end, End::Passed);
    assert!(case.said("ended in 3 quiet seconds: put.io does not answer."));
    assert!(!case.said("stayed open"));
    Ok(())
}

#[test]
fn a_daemon_that_exits_during_quiet_time_fails() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Quiet {
            sync_client::call(&case.home().unwrap().join("p"), sync_client::Command::End).unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(!case.said("stayed open"));
    assert!(case.said("Daemon exited"));
    assert_eq!(case.changes(), [2, 4, 4, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_disconnect_after_upload_is_reported_even_when_the_file_arrives() -> io::Result<()> {
    let case = Case::new()?;
    case.tells.set(false);
    let end = case.run(|step| {
        if step == Step::Unasked {
            case.cloud.take_opened();
            case.cloud.tell(Frame::Drop);
        }
    })?;
    assert_eq!(end, End::Passed);
    assert!(case.cloud.take_opened() > 0);
    assert!(case.said("disconnect after the quiet period"));
    assert!(case.said("new file arrived without a command"));
    Ok(())
}

#[test]
fn a_timeout_reports_the_disconnect_after_upload() -> io::Result<()> {
    let case = Case::new()?;
    case.tells.set(false);
    let end = case.run(|step| {
        if step == Step::Unasked {
            case.cloud.tell(Frame::Close(4001));
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("did not notice the new file within 10 s"));
    assert!(case.said("disconnect after the quiet period"));
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_disconnect_during_quiet_time_keeps_the_earlier_report() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| match step {
        Step::Moved => {
            case.cloud.take_opened();
            case.cloud.tell(Frame::Drop);
            sync_lab::installed::wait("no new listener after disconnect", || {
                Ok(case.cloud.take_opened() > 0)
            })
            .unwrap();
        }
        Step::Quiet => case.cloud.tell(Frame::Silence),
        _ => (),
    })?;
    assert_eq!(end, End::Passed);
    assert!(case.said("had ended before the quiet time"));
    assert!(case.said("ended in 3 quiet seconds"));
    Ok(())
}

#[test]
fn a_disconnect_before_quiet_time_is_reported() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Moved {
            case.cloud.tell(Frame::Drop);
        }
    })?;
    assert_eq!(end, End::Passed);
    assert!(case.said("had ended before the quiet time"));
    assert!(!case.said("stayed open"));
    Ok(())
}

#[test]
fn an_unclear_file_delete_is_not_repeated() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| match step {
        Step::Trash => case.cloud.fail(2, Fault::Unavailable),
        Step::Delete => {
            assert!(case.remote("noticed.bin").is_ok());
            assert_eq!(case.changes(), [2, 5, 5, 1]);
        }
        _ => (),
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("No clear answer") && case.said("still lists the deleted file"));
    assert_eq!(case.changes(), [2, 5, 5, 2]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn no_delete_of_a_file_that_is_not_the_uploaded_one() -> io::Result<()> {
    let case = Case::new()?;
    let end = case.run(|step| {
        if step == Step::Trash {
            let (id, ..) = case.remote("noticed.bin").unwrap();
            let other = case.cloud.library(|library| library.overwrite(id, 10));
            other.unwrap();
        }
    })?;
    assert_eq!(end, End::Failed);
    assert!(case.said("does not hold exactly this file") && case.said("was not deleted"));
    assert_eq!(case.changes(), [2, 5, 5, 1]);
    assert!(case.untouched());
    Ok(())
}

#[test]
fn a_refused_rename_stops_the_run() -> io::Result<()> {
    let case = failed(Step::Rename, [1, 0], |case| {
        let (_, folder, name) = case.remote("killed.bin").unwrap();
        let taken = name.replace("killed.bin", "RENAMED.bin");
        case.cloud
            .library(|library| library.file(folder, taken, 10));
    })?;
    assert!(!case.said("No clear answer") && !case.said("put.io kept ID"));
    assert!(case.local("killed.bin").is_ok());
    Ok(())
}

#[test]
fn an_unclear_rename_stops_the_run() -> io::Result<()> {
    let case = failed(Step::Rename, [1, 0], |case| {
        case.cloud.fail(CHECKS, Fault::Unavailable);
    })?;
    assert!(case.said("No clear answer") && case.said("unclear if put.io renamed"));
    Ok(())
}

#[test]
fn no_rename_of_a_file_that_is_not_the_uploaded_one() -> io::Result<()> {
    let case = failed(Step::Rename, [0, 0], |case| {
        let (id, ..) = case.remote("killed.bin").unwrap();
        let other = case.cloud.library(|library| library.overwrite(id, 10));
        other.unwrap();
    })?;
    assert!(case.said("does not hold exactly this file") && case.said("was not renamed"));
    Ok(())
}

#[test]
fn no_rename_to_a_name_that_is_taken() -> io::Result<()> {
    let case = failed(Step::Rename, [0, 0], |case| {
        let (_, folder, name) = case.remote("killed.bin").unwrap();
        let taken = name.replace("killed.bin", "renamed.bin");
        case.cloud
            .library(|library| library.file(folder, taken, 10));
    })?;
    assert!(case.said("The new name is taken.") && case.said("was not renamed"));
    Ok(())
}

#[test]
fn an_unclear_move_stops_the_run() -> io::Result<()> {
    let case = failed(Step::Move, [1, 1], |case| {
        case.cloud.fail(CHECKS, Fault::Unavailable);
    })?;
    assert!(case.said("No clear answer") && case.said("unclear if put.io moved"));
    let path = case.local("renamed.bin")?;
    assert_eq!(path.parent(), Some(case.home()?.join("local").as_path()));
    Ok(())
}

#[test]
fn no_move_of_a_file_that_is_not_the_uploaded_one() -> io::Result<()> {
    let case = failed(Step::Move, [1, 0], |case| {
        let (id, ..) = case.remote("renamed.bin").unwrap();
        let other = case.cloud.library(|library| library.overwrite(id, 10));
        other.unwrap();
    })?;
    assert!(case.said("does not hold exactly this file") && case.said("was not moved"));
    Ok(())
}

#[test]
fn no_move_to_a_name_that_is_taken() -> io::Result<()> {
    let case = failed(Step::Move, [1, 0], |case| {
        let (.., name) = case.remote("renamed.bin").unwrap();
        let (inner, ..) = case.remote("-inner").unwrap();
        case.cloud.library(|library| library.file(inner, name, 10));
    })?;
    assert!(case.said("The inner folder is not empty.") && case.said("was not moved"));
    Ok(())
}

#[test]
fn a_run_that_dies_at_a_rename_or_move_can_be_cleaned_up() -> io::Result<()> {
    for (at, folders, places, name) in [
        (Step::Rename, 1, [0, 0], "killed.bin"),
        (Step::Renamed, 1, [1, 0], "renamed.bin"),
        (Step::Move, 2, [1, 0], "renamed.bin"),
        (Step::Moved, 2, [1, 1], "renamed.bin"),
    ] {
        let case = Case::new()?;
        let end = case.run(|step| {
            if step == at {
                panic!("planned");
            } else if step == Step::Delete {
                case.cloud.fail(0, Fault::Unavailable);
            }
        })?;
        assert_eq!(end, End::Failed);
        assert_eq!(case.places(), places);
        case.remote(name)?;
        assert_eq!(case.clean()?, End::Passed);
        assert_eq!(case.changes(), [folders, 4, 4, 2]);
        assert_eq!(case.places(), places);
        assert!(case.untouched());
    }
    Ok(())
}

#[test]
fn an_interruption_during_the_rename_still_cleans_up() -> io::Result<()> {
    let case = failed(Step::Rename, [1, 0], |case| {
        case.cloud.fail(CHECKS, Fault::Stall);
        let stop = case.live.stop.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(2));
            stop.store(true, Ordering::Relaxed);
        });
    })?;
    assert!(case.said("Interrupted.") && case.said("unclear if put.io renamed"));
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
    let mut case = Case::new()?;
    // After a slow check, Sync waits longer before a message starts the next one.
    case.live.update = Duration::from_secs(60);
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
