#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use sync_client::{
    Action, Addition, Answer, Command, Files, Pair, Problem, Reason, Removal, Snapshot, State,
};
use sync_lab::{ACCOUNT, Daemon, Lab, Library, meter};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const HOUR: Duration = Duration::from_secs(3600);

struct Case {
    lab: Lab,
    local: PathBuf,
    remote: u64,
}

impl Case {
    fn new(fill: impl FnOnce(&mut Library, u64)) -> io::Result<Self> {
        let mut library = Library::new(19);
        let remote = library.folder(0, "Films");
        fill(&mut library, remote);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, HOUR));
        let local = lab.local("films")?;
        Ok(Self { lab, local, remote })
    }

    fn pair(&self) -> io::Result<Daemon> {
        let daemon = self.lab.headless(&self.lab.cloud.token())?;
        daemon.pair("films", &self.local, self.remote)?;
        Ok(daemon)
    }

    fn put<T>(&self, change: impl FnOnce(&mut Library) -> T) -> T {
        self.lab.cloud.library(change)
    }
}

fn look_again(daemon: &Daemon) -> io::Result<Snapshot> {
    daemon.call(Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    })
}

fn films(snapshot: Snapshot) -> Pair {
    let folders = snapshot.folders.expect("folders");
    let mut pairs = folders.pairs.into_iter();
    pairs.next().expect("a folder pair")
}

/// The numbers add up in every status, and "up to date" is never too early.
fn checked(snapshot: Snapshot) -> Pair {
    let pair = films(snapshot);
    let state = pair.state.expect("a state");
    let done = matches!(state, State::UpToDate | State::UpToDateWithProblems);
    let Some(files) = pair.files else {
        assert!(!done, "{pair:?}");
        return pair;
    };
    let downloads = pair.downloads.unwrap_or_default();
    let queued = downloads.running + downloads.waiting + downloads.held;
    let sum = files.here + files.checking + files.blocked + queued;
    assert_eq!(files.total, sum, "{pair:?}");
    if done {
        assert_eq!(downloads.running + downloads.waiting + files.checking, 0);
    }
    if state == State::UpToDate {
        assert_eq!((files.here, pair.problems), (files.total, 0));
    }
    pair
}

fn wait(daemon: &Daemon, what: &str, done: impl Fn(&Pair) -> bool) -> io::Result<Pair> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let pair = checked(daemon.call(Command::Snapshot)?);
        if done(&pair) {
            return Ok(pair);
        }
        assert!(Instant::now() < deadline, "{what}: {pair:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn at(state: State) -> impl Fn(&Pair) -> bool {
    move |pair| pair.state == Some(state)
}

/// Total, here, blocked and deleted.
fn counts(pair: &Pair) -> [u64; 4] {
    let files = pair.files.unwrap_or_default();
    [files.total, files.here, files.blocked, files.deleted]
}

/// Every problem, page by page, and how many pages there were.
fn problems(daemon: &Daemon) -> io::Result<(Vec<Problem>, usize)> {
    let page = |command| -> io::Result<_> {
        let folders = daemon.call(command)?.folders.expect("folders");
        Ok(folders.problems.expect("a list"))
    };
    let mut found = page(Command::Problems { account: ACCOUNT })?;
    let (mut items, mut pages) = (std::mem::take(&mut found.items), 1);
    while let Some(after) = found.next {
        let token = found.token.clone();
        found = page(Command::More { token, after })?;
        items.append(&mut found.items);
        pages += 1;
    }
    assert_eq!(items.len() as u64, found.total);
    Ok((items, pages))
}

/// Wait for exactly these problems, as reason and files, and compare them with the status.
fn finds(daemon: &Daemon, wanted: &[(Reason, u64)]) -> io::Result<Vec<Problem>> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (found, _) = problems(daemon)?;
        let seen: Vec<_> = found.iter().map(|one| (one.reason, one.files)).collect();
        let snapshot = daemon.call(Command::Snapshot)?;
        if seen == wanted && snapshot.problems == wanted.len() as u64 {
            let warning = snapshot.warning.clone().expect("a warning");
            assert!(warning.contains(&found[0].text), "{warning}");
            checked(snapshot);
            return Ok(found);
        }
        assert!(Instant::now() < deadline, "found {found:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn later(problem: &Problem) -> bool {
    problem.again.is_some_and(|at| at > SystemTime::now())
}

#[test]
fn the_numbers_add_up_through_a_whole_run() -> io::Result<()> {
    let mut ids = Vec::new();
    let case = Case::new(|library, remote| {
        ids.extend((0..6).map(|at| library.file(remote, format!("{at}.mkv"), 50_000)));
    })?;
    case.lab.cloud.hold();
    let daemon = case.lab.headless(&case.lab.cloud.token())?;
    let first = checked(daemon.pair("films", &case.local, case.remote)?);
    assert_eq!((first.state, first.files), (Some(State::Looking), None));
    let running = wait(&daemon, "no download", at(State::Downloading))?;
    assert_eq!(counts(&running), [6, 0, 0, 0]);
    case.lab.cloud.release();
    let done = wait(&daemon, "never up to date", at(State::UpToDate))?;
    assert_eq!(counts(&done), [6, 6, 0, 0]);

    // The older version stays here until its update arrives.
    case.lab.cloud.hold();
    case.put(|library| library.rewrite(ids[0], 60_000))?;
    let looking = checked(look_again(&daemon)?);
    assert_eq!(looking.state, Some(State::Looking));
    let update = |pair: &Pair| pair.downloads.is_some_and(|now| now.running == 1);
    let updating = wait(&daemon, "no update", update)?;
    assert_eq!(updating.state, Some(State::Downloading));
    assert_eq!(counts(&updating), [6, 5, 0, 0]);
    for _ in 0..50 {
        assert_eq!(
            checked(daemon.call(Command::Snapshot)?).state,
            updating.state
        );
    }
    case.lab.cloud.release();
    wait(&daemon, "no new version", at(State::UpToDate))?;
    let size = case.local.join("0.mkv").metadata()?.len();
    assert_eq!(size, 60_000);

    // A deleted file no longer belongs here.
    fs::remove_file(case.local.join("1.mkv"))?;
    look_again(&daemon)?;
    let deleted = wait(&daemon, "not deleted", |pair| counts(pair)[3] == 1)?;
    assert_eq!(counts(&deleted), [5, 5, 0, 1]);

    // A changed file with a new version, and a file that fails.
    fs::write(case.local.join("2.mkv"), b"mine")?;
    let draft = case.local.with_file_name("draft");
    fs::write(&draft, b"mine")?;
    fs::rename(draft, case.local.join("3.mkv"))?;
    case.lab.cloud.damage_file(Some("bad.mkv"));
    case.put(|library| {
        library.file(case.remote, "bad.mkv", 50_000);
        library.rewrite(ids[2], 70_000)?;
        library.rewrite(ids[3], 70_000)
    })?;
    look_again(&daemon)?;
    let found = finds(
        &daemon,
        &[
            (Reason::GaveUp, 1),
            (Reason::Edited, 1),
            (Reason::Edited, 1),
        ],
    )?;
    assert_eq!(found[0].path.as_deref(), Some(Path::new("bad.mkv")));
    assert_eq!(found[1].path.as_deref(), Some(Path::new("2.mkv")));
    assert_eq!(found[1].remote, Some(ids[2]));
    assert!(found.iter().all(|problem| problem.again.is_none()));
    let stuck = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!(counts(&stuck), [6, 3, 2, 1]);
    assert_eq!(stuck.downloads.expect("downloads").held, 1);

    case.lab.cloud.damage_file(None);
    fs::remove_file(case.local.join("2.mkv"))?;
    fs::remove_file(case.local.join("3.mkv"))?;
    look_again(&daemon)?;
    wait(&daemon, "no retry", at(State::UpToDate))?;
    let stopped = films(daemon.call(Command::Stop)?);
    assert_eq!((stopped.state, stopped.files), (Some(State::Stopped), None));
    Ok(())
}

#[test]
fn excluded_files_do_not_count_and_a_paused_pair_says_so() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "a.mkv", 1_000);
        library.file(remote, "b.tmp", 1_000);
        let cache = library.folder(remote, "cache");
        library.file(cache, "c.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let config = fs::read_to_string(case.lab.profile().join("config.toml"))?;
    let config = config.replace("mode = ", "exclude = [\"*.tmp\", \"cache/**\"]\nmode = ");
    let config = config.replacen("exclude = []\n", "", 1);
    let revision = daemon.call(Command::Snapshot)?.revision;
    let preview = daemon.call(Command::Preview {
        account: ACCOUNT,
        revision,
        config,
    })?;
    let preview = preview.folders.and_then(|folders| folders.preview);
    let token = preview.expect("a preview").token;
    daemon.call(Command::Apply { token })?;
    let done = |pair: &Pair| counts(pair) == [1, 1, 0, 0] && at(State::UpToDate)(pair);
    wait(&daemon, "still counted", done)?;
    let paused = daemon.call(Command::Pause {
        account: ACCOUNT,
        revision: daemon.call(Command::Snapshot)?.revision,
        name: "films".into(),
        paused: true,
    })?;
    assert_eq!(films(paused).state, Some(State::Paused));
    Ok(())
}

#[test]
fn a_file_that_was_here_is_checked_before_it_counts() -> io::Result<()> {
    let mut film = 0;
    let case = Case::new(|library, remote| {
        film = library.file(remote, "film.mkv", 60_000_000);
    })?;
    fs::write(
        case.local.join("film.mkv"),
        case.put(|library| library.bytes(film))?,
    )?;
    let daemon = case.pair()?;
    let checking = wait(&daemon, "not checked", |pair| {
        assert_ne!(pair.state, Some(State::Downloading));
        pair.files.is_some_and(|files| files.checking == 1) && at(State::Checking)(pair)
    })?;
    assert_eq!(checking.files.map(|files| files.here), Some(0));
    let done = wait(&daemon, "not up to date", at(State::UpToDate))?;
    let here = Files {
        total: 1,
        here: 1,
        ..Files::default()
    };
    assert_eq!(done.files, Some(here));
    Ok(())
}

#[test]
fn one_cause_is_one_problem_with_the_number_of_its_files() -> io::Result<()> {
    let mut slow = Vec::new();
    let case = Case::new(|library, remote| {
        // A file here has the name of this folder.
        let taken = library.folder(remote, "Taken");
        let deep = library.folder(taken, "Deep");
        for at in 0..3 {
            library.file(deep, format!("{at}.mkv"), 1_000);
        }
        for name in ["Show", "show"] {
            let folder = library.folder(remote, name);
            library.file(folder, format!("{name} 1.mkv"), 1_000);
            library.file(folder, format!("{name} 2.mkv"), 1_000);
        }
        slow.extend(["x.mkv", "y.mkv"].map(|name| library.file(remote, name, 1_000)));
        let mut long = library.folder(remote, "Long");
        for _ in 0..5 {
            long = library.folder(long, "n".repeat(200));
        }
        library.file(long, "z.mkv", 1_000);
        library.file(remote, "mine.mkv", 1_000);
    })?;
    case.put(|library| {
        slow.iter()
            .try_for_each(|&id| library.hide_checksum(id, true))
    })?;
    fs::write(case.local.join("Taken"), b"mine")?;
    fs::write(case.local.join("mine.mkv"), b"mine")?;
    let daemon = case.pair()?;
    let pair = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!(counts(&pair), [11, 2, 9, 0]);
    assert_eq!(pair.problems, 5);
    let (found, _) = problems(&daemon)?;
    let seen: BTreeSet<_> = found
        .iter()
        .map(|one| (format!("{:?}", one.reason), one.files, later(one)))
        .collect();
    let wanted = [
        ("Conflict", 1, false),
        ("FolderName", 2, false),
        ("FolderTaken", 3, false),
        ("NoChecksum", 2, true),
        ("Unusable", 1, false),
    ];
    let wanted = wanted.map(|(reason, files, later)| (reason.to_owned(), files, later));
    assert_eq!(seen, wanted.into());
    Ok(())
}

/// Sync knows the old file, and cannot tell which of the two new ones replaced it.
#[test]
fn two_new_files_with_the_path_of_a_known_one_say_why_they_wait() -> io::Result<()> {
    let mut old = 0;
    let case = Case::new(|library, remote| {
        old = library.file(remote, "film.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let new = case.put(|library| {
        library.remove(old)?;
        let new = [2_000, 3_000].map(|size| library.file(case.remote, "film.mkv", size));
        io::Result::Ok(new)
    })?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::SamePath, 2)])?;
    assert_eq!(found[0].path.as_deref(), Some(Path::new("film.mkv")));
    let pair = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!(counts(&pair), [2, 0, 2, 0]);
    let plan = daemon.plan("films")?;
    let plan = plan.iter().filter(|item| item.remote != Some(old));
    let actions: Vec<_> = plan.map(|item| item.action).collect();
    assert_eq!(actions, [sync_client::Action::SamePath; 2]);
    case.put(|library| library.rename(new[1], "other.mkv"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate))?;
    Ok(())
}

/// The items at `first` and `second` have one name here, and Sync knows an older file with it.
#[test]
fn items_with_one_name_here_name_each_other() -> io::Result<()> {
    let cases = [
        (
            "film.mkv",
            "film.mkv",
            "film.mkv",
            false,
            ["several files", "film.mkv"],
        ),
        (
            "film.mkv",
            "Film.mkv",
            "film.mkv",
            false,
            ["file Film.mkv", "file film.mkv"],
        ),
        (
            "caf\u{e9}.mkv",
            "caf\u{e9}.mkv",
            "cafe\u{301}.mkv",
            false,
            ["several files", "caf"],
        ),
        (
            "a_b.mkv",
            "a_b.mkv",
            "a\u{1}b.mkv",
            false,
            ["several files", "a_b.mkv"],
        ),
        ("Show", "Show", "SHOW", true, ["file Show", "folder SHOW"]),
    ];
    for (known, first, second, folder, names) in cases {
        let what = format!("{first:?} and {second:?}");
        let mut old = 0;
        let case = Case::new(|library, remote| old = library.file(remote, known, 1_000))?;
        let daemon = case.pair()?;
        wait(&daemon, &what, at(State::UpToDate))?;
        let before = fs::read(case.local.join(known))?;
        let other = case.put(|library| {
            library.remove(old)?;
            library.file(case.remote, first, 2_000);
            if !folder {
                return io::Result::Ok(library.file(case.remote, second, 3_000));
            }
            let other = library.folder(case.remote, second);
            library.file(other, "in.mkv", 3_000);
            Ok(other)
        })?;
        look_again(&daemon)?;
        let wanted: &[_] = match folder {
            true => &[(Reason::FolderName, 1), (Reason::SamePath, 1)],
            false => &[(Reason::SamePath, 2)],
        };
        let mut found = finds(&daemon, wanted)?;
        // The old file here keeps the folder away, and no put.io item.
        found.retain(|problem| problem.reason == Reason::SamePath);
        for problem in &found {
            let named = names.iter().all(|name| problem.text.contains(name));
            assert!(named, "{what}: {}", problem.text);
        }
        assert_eq!(fs::read(case.local.join(known))?, before, "{what}");
        case.put(|library| library.rename(other, "renamed"))?;
        look_again(&daemon)?;
        wait(&daemon, &what, at(State::UpToDate))?;
        assert!(case.local.join("renamed").exists(), "{what}");
        assert_ne!(fs::read(case.local.join(known))?, before, "{what}");
    }
    Ok(())
}

/// A folder that comes later cannot have the name of a file here.
#[test]
fn a_folder_with_the_name_of_a_file_names_the_file() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        library.file(remote, "Show", 1_000);
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let folder = case.put(|library| {
        let folder = library.folder(case.remote, "Show");
        library.file(folder, "in.mkv", 500);
        folder
    });
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::FolderName, 1)])?;
    let text = &found[0].text;
    let wanted = "The folder Show cannot have that name here, because the file Show on put.io has it. On put.io, rename the folder.";
    assert_eq!(text, wanted);
    case.put(|library| library.rename(folder, "Series"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate))?;
    assert!(case.local.join("Series/in.mkv").exists());
    Ok(())
}

/// The next check of put.io sees the new name. Nothing here asks for one.
#[test]
fn files_with_one_name_arrive_by_themselves_after_a_rename() -> io::Result<()> {
    for renamed in [0, 1] {
        let mut old = 0;
        let mut case = Case::new(|library, remote| {
            old = library.file(remote, "film.mkv", 1_000);
        })?;
        case.lab.downloads = Some((2, Duration::from_millis(400)));
        let daemon = case.pair()?;
        wait(&daemon, "not up to date", at(State::UpToDate))?;
        let new = case.put(|library| {
            library.remove(old)?;
            let new = [2_000, 3_000].map(|size| library.file(case.remote, "film.mkv", size));
            io::Result::Ok(new)
        })?;
        let held = |pair: &Pair| counts(pair) == [2, 0, 2, 0];
        let pair = wait(&daemon, "not held back", held)?;
        assert_eq!(pair.state, Some(State::UpToDateWithProblems));
        assert_eq!((pair.problems, pair.downloads), (1, None));
        let found = finds(&daemon, &[(Reason::SamePath, 2)])?;
        assert!(found[0].text.contains("film.mkv"), "{found:?}");
        assert_eq!(fs::metadata(case.local.join("film.mkv"))?.len(), 1_000);

        case.put(|library| library.rename(new[renamed], "other.mkv"))?;
        let pair = wait(&daemon, "still waits", at(State::UpToDate))?;
        assert_eq!(counts(&pair), [2, 2, 0, 0]);
        for (at, id) in new.into_iter().enumerate() {
            let name = if at == renamed {
                "other.mkv"
            } else {
                "film.mkv"
            };
            let bytes = case.put(|library| library.bytes(id))?;
            assert_eq!(fs::read(case.local.join(name))?, bytes, "{name}");
        }
    }
    Ok(())
}

const TELL: &str = "and Sync cannot tell which one replaces the file here.";

/// Two new files and a folder want the name of a file that left put.io. The advice ends the wait.
#[test]
fn the_advice_for_two_files_and_a_folder_with_one_name_works() -> io::Result<()> {
    let mut old = 0;
    let case = Case::new(|library, remote| old = library.file(remote, "Show", 1_000))?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let (file, folder) = case.put(|library| {
        library.remove(old)?;
        let file = library.file(case.remote, "Show", 2_000);
        library.file(case.remote, "Show", 3_000);
        let folder = library.folder(case.remote, "Show");
        library.file(folder, "in.mkv", 500);
        io::Result::Ok((file, folder))
    })?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::SamePath, 2), (Reason::FolderName, 1)])?;
    let texts: Vec<_> = found.iter().map(|one| one.text.as_str()).collect();
    let files = format!(
        "put.io has several files and a folder with the path Show, {TELL} On put.io, rename the folder and all but one of the files."
    );
    let taken = "The folder Show cannot have that name here, because another file or folder here has it or had it. On put.io, rename the folder.";
    assert_eq!(texts, [&files, taken]);
    case.put(|library| library.rename(folder, "Series"))?;
    case.put(|library| library.rename(file, "other"))?;
    look_again(&daemon)?;
    let pair = wait(&daemon, "still waits", at(State::UpToDate))?;
    assert_eq!(counts(&pair), [3, 3, 0, 0]);
    Ok(())
}

/// Sync keeps the name of a file that was deleted here and on put.io. Nothing is at that place.
#[test]
fn a_folder_with_the_name_of_a_deleted_file_says_so() -> io::Result<()> {
    let mut old = 0;
    let case = Case::new(|library, remote| old = library.file(remote, "Show", 1_000))?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    fs::remove_file(case.local.join("Show"))?;
    let folder = case.put(|library| {
        library.remove(old)?;
        let folder = library.folder(case.remote, "Show");
        library.file(folder, "in.mkv", 500);
        io::Result::Ok(folder)
    })?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::FolderName, 1)])?;
    assert!(found[0].text.contains("has it or had it"), "{found:?}");
    case.put(|library| library.rename(folder, "Series"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate)).map(drop)
}

/// A deleted file is no deleted folder, so the new folder with its name arrives.
#[test]
fn a_new_folder_with_the_name_of_a_deleted_file_arrives() -> io::Result<()> {
    for seen in [false, true] {
        let case = Case::new(|library, remote| {
            library.file(remote, "Show", 1_000);
        })?;
        let daemon = case.pair()?;
        wait(&daemon, "not up to date", at(State::UpToDate))?;
        fs::remove_file(case.local.join("Show"))?;
        if seen {
            look_again(&daemon)?;
            wait(&daemon, "not deleted", |pair| counts(pair) == [0, 0, 0, 1])?;
        }
        let inside = case.put(|library| {
            let folder = library.folder(case.remote, "Show");
            library.file(folder, "in.mkv", 500)
        });
        look_again(&daemon)?;
        arrives(&case, &daemon, "Show/in.mkv", inside)?;
        let pair = wait(&daemon, "not settled", at(State::UpToDate))?;
        assert_eq!(counts(&pair), [1, 1, 0, 1]);
    }
    Ok(())
}

/// The other file still has its ID, so only one file here can have the new version.
#[test]
fn a_new_version_beside_a_file_with_the_same_name_arrives() -> io::Result<()> {
    for at_first in [0, 1] {
        let mut old = Vec::new();
        let case = Case::new(|library, remote| {
            old.extend([1_000, 1_100].map(|size| library.file(remote, "film.mkv", size)));
        })?;
        let daemon = case.pair()?;
        wait(&daemon, "not up to date", at(State::UpToDate))?;
        let sizes = || -> io::Result<Vec<u64>> {
            let files = fs::read_dir(&case.local)?.map(|entry| entry?.metadata());
            let files = files.collect::<io::Result<Vec<_>>>()?;
            let files = files
                .iter()
                .filter(|file| file.is_file() && file.len() >= 1_000);
            let mut sizes: Vec<_> = files.map(|file| file.len()).collect();
            sizes.sort_unstable();
            Ok(sizes)
        };
        assert_eq!(sizes()?, [1_000, 1_100]);
        case.put(|library| library.overwrite(old[at_first], 2_000))?;
        look_again(&daemon)?;
        let stays = [1_100, 1_000][at_first];
        let deadline = Instant::now() + Duration::from_secs(20);
        while sizes()? != [stays, 2_000] {
            let (found, _) = problems(&daemon)?;
            assert!(Instant::now() < deadline, "{:?} {found:?}", sizes()?);
            thread::sleep(Duration::from_millis(20));
        }
        let pair = wait(&daemon, "not settled", at(State::UpToDate))?;
        assert_eq!(counts(&pair), [2, 2, 0, 0]);
    }
    Ok(())
}

#[test]
fn the_advice_for_two_folders_with_one_name_works() -> io::Result<()> {
    for renamed in [0, 1] {
        let mut folders = Vec::new();
        let case = Case::new(|library, remote| {
            for name in ["a.mkv", "b.mkv"] {
                let folder = library.folder(remote, "Show");
                library.file(folder, name, 500);
                folders.push(folder);
            }
        })?;
        let daemon = case.pair()?;
        let found = finds(&daemon, &[(Reason::FolderName, 1)])?;
        let wanted =
            "put.io has several folders with the path Show. On put.io, rename all but one.";
        assert_eq!(found[0].text, wanted);
        case.put(|library| library.rename(folders[renamed], "Series"))?;
        look_again(&daemon)?;
        let pair = wait(&daemon, "still waits", at(State::UpToDate))?;
        assert_eq!(counts(&pair), [2, 2, 0, 0]);
        for (at, name) in ["a.mkv", "b.mkv"].into_iter().enumerate() {
            let folder = if at == renamed { "Series" } else { "Show" };
            assert!(case.local.join(folder).join(name).exists(), "{name}");
        }
    }
    Ok(())
}

const SHOWS: &str = "put.io has several folders with the path Show. On put.io, rename all but one.";

/// The first folder has its files here, and the second one waits, also after more checks and a
/// restart.
#[test]
fn a_folder_that_is_here_stays_with_its_own_namesake() -> io::Result<()> {
    for renamed in [0, 1] {
        let mut folders = Vec::new();
        let case = Case::new(|library, remote| {
            for name in ["a", "b"] {
                let show = library.folder(remote, "Show");
                let season = library.folder(show, "Season 1");
                for (folder, part) in [(show, 1), (show, 2), (season, 3), (season, 4)] {
                    library.file(folder, format!("{name}{part}.mkv"), 500);
                }
                folders.push(show);
            }
        })?;
        let mut daemon = case.pair()?;
        for round in 0..4 {
            let here = 4 + round;
            wait(&daemon, "not here", |pair| {
                counts(pair) == [here + 4, here, 4, 0]
            })?;
            assert_eq!(finds(&daemon, &[(Reason::FolderName, 4)])?[0].text, SHOWS);
            if round == 1 {
                daemon.kill()?;
                daemon = case.lab.headless(&case.lab.cloud.token())?;
            }
            case.put(|library| library.file(folders[0], format!("new{round}.mkv"), 500));
            look_again(&daemon)?;
        }
        wait(&daemon, "not here", |pair| counts(pair) == [12, 8, 4, 0])?;
        case.put(|library| library.rename(folders[renamed], "Series"))?;
        look_again(&daemon)?;
        let pair = wait(&daemon, "still waits", at(State::UpToDate))?;
        assert_eq!(counts(&pair), [12, 12, 0, 0]);
        for (at, name) in ["a", "b"].into_iter().enumerate() {
            let folder = case
                .local
                .join(if at == renamed { "Series" } else { "Show" });
            for path in ["1.mkv", "2.mkv"] {
                assert!(
                    folder.join(format!("{name}{path}")).exists(),
                    "{name}{path}"
                );
            }
            let season = folder.join("Season 1");
            assert!(season.join(format!("{name}3.mkv")).exists());
            assert!(season.join(format!("{name}4.mkv")).exists());
        }
    }
    Ok(())
}

/// The older folder gets the name later, so its files stay where they are.
#[test]
fn a_folder_that_gets_the_name_of_another_one_waits() -> io::Result<()> {
    let mut folders = Vec::new();
    let case = Case::new(|library, remote| {
        for (folder, name) in [("Extras", "a.mkv"), ("Show", "b.mkv")] {
            let folder = library.folder(remote, folder);
            library.file(folder, name, 500);
            folders.push(folder);
        }
    })?;
    let mut daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    case.put(|library| library.rename(folders[0], "Show"))?;
    for round in 0..3 {
        case.put(|library| library.file(folders[1], format!("new{round}.mkv"), 500));
        look_again(&daemon)?;
        let here = 2 + round;
        wait(&daemon, "not here", |pair| {
            counts(pair) == [here + 1, here, 1, 0]
        })?;
        assert_eq!(finds(&daemon, &[(Reason::FolderName, 1)])?[0].text, SHOWS);
        assert!(case.local.join("Extras/a.mkv").exists());
        if round == 1 {
            daemon.kill()?;
            daemon = case.lab.headless(&case.lab.cloud.token())?;
        }
    }
    case.put(|library| library.rename(folders[1], "Series"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate))?;
    assert!(case.local.join("Show/a.mkv").exists() && case.local.join("Series/b.mkv").exists());
    Ok(())
}

/// The file of the user has the name, so a rename of the other folder on put.io does not help.
#[test]
fn a_folder_that_waits_itself_is_not_named_as_the_cause() -> io::Result<()> {
    let mut folders = Vec::new();
    let case = Case::new(|library, remote| {
        for name in ["Show", "SHOW"] {
            let folder = library.folder(remote, name);
            library.file(folder, "in.mkv", 500);
            folders.push(folder);
        }
    })?;
    fs::write(case.local.join("Show"), "mine")?;
    let daemon = case.pair()?;
    let text = "The folder SHOW cannot have that name here, because another file or folder here has it or had it. On put.io, rename the folder.";
    let both = [(Reason::FolderName, 1), (Reason::FolderTaken, 1)];
    assert_eq!(finds(&daemon, &both)?[0].text, text);
    case.put(|library| library.rename(folders[0], "Series"))?;
    look_again(&daemon)?;
    wait(&daemon, "not here", |pair| counts(pair) == [2, 1, 1, 0])?;
    assert_eq!(finds(&daemon, &both[..1])?[0].text, text);
    case.put(|library| library.rename(folders[1], "Other"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate))?;
    assert_eq!(fs::read(case.local.join("Show"))?, b"mine");
    Ok(())
}

/// Only an item that keeps the other one away is named.
#[test]
fn an_item_that_is_not_the_cause_is_not_named() -> io::Result<()> {
    let mut folder = 0;
    let case = Case::new(|library, remote| {
        library.file(remote, "SHOW", 1_000);
        folder = library.folder(remote, "Show.");
        library.file(folder, "in.mkv", 500);
    })?;
    let daemon = case.pair()?;
    let found = finds(&daemon, &[(Reason::FolderName, 1)])?;
    let never = "The folder Show. cannot have that name here. On put.io, rename the folder.";
    assert_eq!(found[0].text, never);
    case.put(|library| library.rename(folder, "Series"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate)).map(drop)
}

#[test]
fn a_file_that_replaced_two_known_ones_names_no_other_item() -> io::Result<()> {
    let mut old = Vec::new();
    let case = Case::new(|library, remote| {
        library.file(remote, "a_b.mkv", 900);
        old.extend([1_000, 1_100].map(|size| library.file(remote, "a:b.mkv", size)));
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let new = case.put(|library| {
        old.iter().try_for_each(|&id| library.remove(id))?;
        io::Result::Ok(library.file(case.remote, "a:b.mkv", 2_000))
    })?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::SamePath, 1)])?;
    let unsure = "Sync cannot tell which file here the a:b.mkv on put.io replaces. Rename it on put.io to download it.";
    assert_eq!(found[0].text, unsure);
    case.put(|library| library.rename(new, "new.mkv"))?;
    look_again(&daemon)?;
    wait(&daemon, "still waits", at(State::UpToDate)).map(drop)
}

#[test]
fn a_file_that_stays_at_its_old_place_is_one_problem() -> io::Result<()> {
    let mut ids = Vec::new();
    let case = Case::new(|library, remote| {
        ids.extend(["a.mkv", "b.mkv", "c.mkv"].map(|name| library.file(remote, name, 1_000)));
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    // A file that the user only moved is still here.
    fs::rename(case.local.join("c.mkv"), case.local.join("own.mkv"))?;
    look_again(&daemon)?;
    wait(&daemon, "a moved file is a problem", |pair| {
        at(State::UpToDate)(pair) && counts(pair) == [3, 3, 0, 0]
    })?;
    fs::write(case.local.join("a.mkv"), b"mine")?;
    case.put(|library| library.rename(ids[0], "new.mkv"))?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::Edited, 1)])?;
    assert_eq!(found[0].remote, Some(ids[0]));
    let pair = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!(counts(&pair), [3, 2, 1, 0]);
    Ok(())
}

#[test]
fn problems_of_the_computer_say_when_sync_tries_again() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        let shows = library.folder(remote, "Shows");
        library.file(shows, "a.mkv", 1_000);
        library.file(shows, "b.mkv", 1_000);
    })?;
    let shows = case.local.join("Shows");
    fs::create_dir(&shows)?;
    fs::set_permissions(&shows, Permissions::from_mode(0o555))?;
    let daemon = case.pair()?;
    let found = finds(&daemon, &[(Reason::ReadOnly, 2)])?;
    assert!(found[0].text.contains("Restore write access"), "{found:?}");
    assert!(found[0].again.is_some());
    fs::set_permissions(&shows, Permissions::from_mode(0o755))?;
    wait(&daemon, "still read-only", at(State::UpToDate))?;

    case.put(|library| library.promise(case.remote, "huge.mkv", 1 << 50));
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::DiskFull, 1)])?;
    assert!(found[0].again.is_some());
    wait(&daemon, "not waiting", at(State::Waiting))?;

    let away = case.local.with_file_name("away");
    fs::rename(&case.local, &away)?;
    look_again(&daemon)?;
    wait(&daemon, "still available", at(State::Unavailable))?;
    let found = finds(&daemon, &[(Reason::FolderMissing, 1)])?;
    assert!(found[0].again.is_some());
    fs::rename(&away, &case.local)?;
    look_again(&daemon)?;
    finds(&daemon, &[(Reason::DiskFull, 1)])?;
    Ok(())
}

#[test]
fn problems_of_putio_say_when_sync_tries_again() -> io::Result<()> {
    let mut ids = Vec::new();
    let case = Case::new(|library, remote| {
        ids.extend(["a.mkv", "b.mkv"].map(|name| library.file(remote, name, 100_000)));
    })?;
    case.lab.cloud.refuse_file(ids[0], Some(404));
    let daemon = case.pair()?;
    let found = finds(&daemon, &[(Reason::Failed, 1)])?;
    assert!(later(&found[0]), "{found:?}");
    assert_eq!(found[0].remote, Some(ids[0]));
    let pair = wait(&daemon, "not waiting", at(State::Waiting))?;
    assert_eq!(counts(&pair), [2, 1, 0, 0]);
    case.lab.cloud.refuse_file(ids[0], None);
    look_again(&daemon)?;
    wait(&daemon, "still refused", at(State::UpToDate))?;

    case.lab.cloud.set_offline(true);
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::CannotCheck, 0)])?;
    assert!(found[0].again.is_some());
    let pair = checked(daemon.call(Command::Snapshot)?);
    assert_ne!(pair.state, Some(State::UpToDate));
    case.lab.cloud.set_offline(false);
    look_again(&daemon)?;
    wait(&daemon, "still offline", at(State::UpToDate))?;

    case.lab.cloud.limit_media(Some(600));
    case.put(|library| library.file(case.remote, "c.mkv", 1_000));
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::Limited, 1)])?;
    assert!(later(&found[0]) && found[0].pair.is_none(), "{found:?}");
    wait(&daemon, "not waiting", at(State::Waiting))?;
    Ok(())
}

#[test]
fn a_long_list_of_problems_has_pages_that_do_not_change() -> io::Result<()> {
    const COUNT: usize = 1_500;
    let name = |at: usize| format!("{at:04} {}.mkv", "long name ".repeat(15));
    let case = Case::new(|library, remote| {
        for at in 0..COUNT {
            library.file(remote, name(at), 1_000);
        }
    })?;
    for at in 0..COUNT {
        fs::write(case.local.join(name(at)), b"mine")?;
    }
    let daemon = case.pair()?;
    let pair = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!((pair.problems, counts(&pair)[2]), (1_500, 1_500));
    let requests = || Ok::<_, io::Error>(meter::read(&case.lab.meter())?.allocations);
    let before = requests()?;
    daemon.call(Command::Snapshot)?;
    let status = requests()? - before;
    assert!(status < 1_000, "a status asks for memory {status} times");
    let first = daemon.call(Command::Problems { account: ACCOUNT })?;
    let first = first.folders.and_then(|folders| folders.problems);
    let first = first.expect("a list");
    let after = first.next.expect("a second page");
    for at in 0..COUNT {
        fs::remove_file(case.local.join(name(at)))?;
    }
    look_again(&daemon)?;
    wait(&daemon, "still blocked", |pair| pair.problems == 0)?;
    let token = first.token;
    let second = daemon.call(Command::More {
        token: token.clone(),
        after,
    })?;
    let second = second.folders.and_then(|folders| folders.problems);
    let second = second.expect("the same list");
    assert_eq!(second.total, 1_500);
    let again = daemon.call(Command::Problems { account: ACCOUNT })?;
    assert_eq!(again.problems, 0);
    let ended = daemon.call(Command::More { token, after }).unwrap_err();
    assert!(ended.to_string().contains("Run the command again."));
    let path = second.items[0].path.clone();
    assert_eq!(path, Some(name(after as usize).into()));
    assert!(daemon.call(Command::Problems { account: 8 }).is_err());
    Ok(())
}

/// Wait until the file from put.io is here and nothing is left to do.
fn arrives(case: &Case, daemon: &Daemon, path: &str, id: u64) -> io::Result<()> {
    look_again(daemon)?;
    wait(daemon, path, at(State::UpToDate))?;
    let listed = case.put(|library| library.bytes(id))?;
    assert!(fs::read(case.local.join(path))? == listed, "{path}");
    Ok(())
}

/// How a new version appears on put.io.
#[derive(Clone, Copy, Debug, PartialEq)]
enum New {
    None,
    Rewritten,
    Overwritten,
}

impl New {
    fn put(self, case: &Case, id: u64) -> io::Result<u64> {
        case.put(|library| match self {
            Self::None => Ok(id),
            Self::Rewritten => library.rewrite(id, 2_000).map(|()| id),
            Self::Overwritten => library.overwrite(id, 2_000),
        })
    }
}

#[test]
fn a_moved_file_with_a_new_version_is_a_problem_until_the_user_acts() -> io::Result<()> {
    for new in [New::Rewritten, New::Overwritten] {
        for (from, to) in [
            ("Show/a.mkv", "Other/a.mkv"),
            ("Show/a.mkv", "Other/own.mkv"),
            ("Show/a.mkv", "Show/own.mkv"),
            ("a.mkv", "Other/a.mkv"),
        ] {
            for back in [true, false] {
                let what = format!("{new:?}, {to}, back {back}");
                let mut film = 0;
                let case = Case::new(|library, remote| {
                    let [show, other] = ["Show", "Other"].map(|name| library.folder(remote, name));
                    film =
                        library.file(if from == "a.mkv" { remote } else { show }, "a.mkv", 1_000);
                    library.file(show, "b.mkv", 1_000);
                    library.file(other, "c.mkv", 1_000);
                })?;
                let daemon = case.pair()?;
                wait(&daemon, "not up to date", at(State::UpToDate))?;
                let [old, own] = [from, to].map(|path| case.local.join(path));
                fs::rename(&old, &own)?;
                let id = new.put(&case, film)?;
                look_again(&daemon)?;
                let found = finds(&daemon, &[(Reason::MovedHere, 1)])?;
                assert_eq!(found[0].path.as_deref(), Some(Path::new(to)), "{what}");
                assert!(
                    found[0]
                        .text
                        .contains(&format!("move yours back to {from} or delete it"))
                );
                let pair = wait(&daemon, &what, at(State::UpToDateWithProblems))?;
                assert_eq!(counts(&pair), [3, 2, 1, 0]);
                match back {
                    true => fs::rename(own, old)?,
                    false => fs::remove_file(own)?,
                }
                arrives(&case, &daemon, from, id)?;
            }
        }
    }
    Ok(())
}

#[test]
fn a_new_version_waits_while_its_folder_has_another_place_here() -> io::Result<()> {
    for new in [New::Rewritten, New::Overwritten] {
        for way in ["rename back", "move back", "create", "create after delete"] {
            let what = format!("{new:?}, {way}");
            let mut film = 0;
            let case = Case::new(|library, remote| {
                let show = library.folder(remote, "Show");
                let season = library.folder(show, "Season");
                film = library.file(season, "a.mkv", 1_000);
            })?;
            let daemon = case.pair()?;
            wait(&daemon, "not up to date", at(State::UpToDate))?;
            let [show, mine] = ["Show", "Mine"].map(|name| case.local.join(name));
            let own = Path::new("Mine/Season/a.mkv");
            let copy = case.local.join(own);
            if way == "create after delete" {
                fs::create_dir_all(mine.join("Season"))?;
                fs::rename(show.join("Season/a.mkv"), &copy)?;
                fs::remove_dir_all(&show)?;
            } else {
                fs::rename(&show, &mine)?;
            }
            let id = new.put(&case, film)?;
            look_again(&daemon)?;
            let found = finds(&daemon, &[(Reason::MovedHere, 1)])?;
            assert_eq!(found[0].path.as_deref(), Some(own), "{what}");
            let text = &found[0].text;
            for part in [
                "put.io has a new version",
                "move the folder back to Show/Season, or create that folder again.",
            ] {
                assert!(text.contains(part), "{what}: {text}");
            }
            let pair = wait(&daemon, &what, at(State::UpToDateWithProblems))?;
            assert_eq!(counts(&pair), [1, 0, 1, 0], "{what}");
            match way {
                "rename back" => fs::rename(mine, show)?,
                "move back" => {
                    fs::create_dir(&show)?;
                    fs::rename(mine.join("Season"), show.join("Season"))?;
                }
                _ => fs::create_dir_all(show.join("Season"))?,
            }
            arrives(&case, &daemon, "Show/Season/a.mkv", id)?;
            if way.starts_with("create") {
                assert_eq!(fs::metadata(copy)?.len(), 1_000, "{what}");
            }
        }
    }
    Ok(())
}

#[test]
fn an_unreadable_file_is_named_where_it_is() -> io::Result<()> {
    for (to, renamed) in [("c.mkv", false), ("z.mkv", true), ("Show/c.mkv", true)] {
        for new in [New::None, New::Rewritten] {
            let what = format!("{to}, {new:?}");
            let (mut film, mut show) = (0, 0);
            let case = Case::new(|library, remote| {
                show = library.folder(remote, "Show");
                library.file(show, "a.mkv", 1_000);
                film = library.file(remote, "c.mkv", 1_000);
            })?;
            let daemon = case.pair()?;
            wait(&daemon, "not up to date", at(State::UpToDate))?;
            let path = case.local.join("c.mkv");
            fs::set_permissions(&path, Permissions::from_mode(0o000))?;
            case.put(|library| match to {
                "z.mkv" => library.rename(film, "z.mkv"),
                "Show/c.mkv" => library.move_to(film, show),
                _ => Ok(()),
            })?;
            new.put(&case, film)?;
            look_again(&daemon)?;
            let found = finds(&daemon, &[(Reason::Unreadable, 1)])?;
            assert_eq!(found[0].path.as_deref(), Some(Path::new("c.mkv")), "{what}");
            assert!(found[0].text.contains("Sync cannot read c.mkv"), "{what}");
            wait(&daemon, &what, at(State::UpToDateWithProblems))?;
            fs::set_permissions(&path, Permissions::from_mode(0o644))?;
            arrives(&case, &daemon, to, film)?;
            assert_eq!(path.try_exists()?, !renamed, "{what}");
        }
    }
    Ok(())
}

#[test]
fn a_new_file_that_waits_for_a_failed_move_is_part_of_its_problem() -> io::Result<()> {
    let (mut old, mut show) = (0, 0);
    let case = Case::new(|library, remote| {
        show = library.folder(remote, "Show");
        library.file(show, "a.mkv", 1_000);
        old = library.file(remote, "c.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let folder = case.local.join("Show");
    fs::set_permissions(&folder, Permissions::from_mode(0o500))?;
    let new = case.put(|library| {
        library.move_to(old, show)?;
        io::Result::Ok(library.file(case.remote, "c.mkv", 2_000))
    })?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::CannotMove, 2)])?;
    assert_eq!(found[0].path.as_deref(), Some(Path::new("c.mkv")));
    assert!(found[0].text.contains("Restore write access"), "{found:?}");
    let pair = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!(counts(&pair), [3, 1, 2, 0]);
    fs::set_permissions(&folder, Permissions::from_mode(0o755))?;
    arrives(&case, &daemon, "c.mkv", new)?;
    arrives(&case, &daemon, "Show/c.mkv", old)
}

/// Sync does not read a file with two names, so it cannot tell whether the moved one is current.
#[test]
fn a_moved_file_with_a_hard_link_names_the_link() -> io::Result<()> {
    for listed in ["Show/a.mkv", "Show/z.mkv", "a.mkv"] {
        for to in ["Mine/a.mkv", "a.mkv"] {
            for new in [New::None, New::Rewritten] {
                let what = format!("{listed}, {to}, {new:?}");
                let mut film = 0;
                let case = Case::new(|library, remote| {
                    let show = library.folder(remote, "Show");
                    film = library.file(show, "a.mkv", 1_000);
                    library.file(show, "b.mkv", 1_000);
                })?;
                let daemon = case.pair()?;
                wait(&daemon, "not up to date", at(State::UpToDate))?;
                fs::create_dir(case.local.join("Mine"))?;
                let (own, link) = (case.local.join(to), case.local.with_file_name("link"));
                fs::rename(case.local.join("Show/a.mkv"), &own)?;
                fs::hard_link(&own, &link)?;
                case.put(|library| match listed {
                    "Show/z.mkv" => library.rename(film, "z.mkv"),
                    "a.mkv" => library.move_to(film, case.remote),
                    _ => Ok(()),
                })?;
                new.put(&case, film)?;
                look_again(&daemon)?;
                let found = finds(&daemon, &[(Reason::Linked, 1)])?;
                assert_eq!(found[0].path.as_deref(), Some(Path::new(to)), "{what}");
                let text = &found[0].text;
                assert!(text.contains("Delete the other name"), "{what}: {text}");
                fs::remove_file(link)?;
                look_again(&daemon)?;
                if listed == to {
                    arrives(&case, &daemon, to, film)?;
                } else if new == New::None && listed == "Show/a.mkv" {
                    wait(&daemon, &what, at(State::UpToDate))?;
                } else {
                    finds(&daemon, &[(Reason::MovedHere, 1)])?;
                }
            }
        }
    }
    Ok(())
}

/// The user puts another file at the old place of a file that moved to another folder.
#[test]
fn a_moved_file_without_a_hard_link_names_no_link() -> io::Result<()> {
    for traded in [false, true] {
        let case = Case::new(|library, remote| {
            let show = library.folder(remote, "Show");
            library.file(show, "a.mkv", 1_000);
            library.file(remote, "a.mkv", 1_000);
        })?;
        let daemon = case.pair()?;
        wait(&daemon, "not up to date", at(State::UpToDate))?;
        let (from, to) = (case.local.join("a.mkv"), case.local.join("Show/a.mkv"));
        let kept = case.local.with_file_name("kept");
        fs::rename(&from, &kept)?;
        if traded {
            fs::rename(&to, &from)?;
            fs::rename(&kept, &to)?;
        } else {
            fs::write(&from, "mine")?;
            fs::rename(&kept, case.local.join("Show/kept.mkv"))?;
        }
        look_again(&daemon)?;
        wait(&daemon, "not up to date", at(State::UpToDate))?;
        let found = problems(&daemon)?.0;
        assert_eq!(found, [], "{traded}");
    }
    Ok(())
}

/// Sync knows two files with one name, and one new file replaced both.
#[test]
fn a_file_that_replaced_two_known_ones_says_why_it_waits() -> io::Result<()> {
    let mut old = Vec::new();
    let case = Case::new(|library, remote| {
        old.extend([1_000, 1_100].map(|size| library.file(remote, "film.mkv", size)));
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let new = case.put(|library| {
        old.iter().try_for_each(|&id| library.remove(id))?;
        io::Result::Ok(library.file(case.remote, "film.mkv", 2_000))
    })?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::SamePath, 1)])?;
    assert!(
        found[0].text.contains("Rename it on put.io to download it"),
        "{found:?}"
    );
    let pair = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    assert_eq!(counts(&pair), [1, 0, 1, 0]);
    case.put(|library| library.rename(new, "new.mkv"))?;
    arrives(&case, &daemon, "new.mkv", new)
}

#[test]
fn a_changed_file_says_how_to_get_the_one_from_putio() -> io::Result<()> {
    for new in [New::None, New::Rewritten, New::Overwritten] {
        for (size, replaced) in [(4, false), (1_000, false), (4, true)] {
            let what = format!("{new:?}, {size}, replaced {replaced}");
            let mut film = 0;
            let case = Case::new(|library, remote| film = library.file(remote, "a.mkv", 1_000))?;
            let daemon = case.pair()?;
            wait(&daemon, "not up to date", at(State::UpToDate))?;
            let (path, mine) = (case.local.join("a.mkv"), vec![b'#'; size]);
            if replaced {
                let draft = case.local.with_file_name("draft");
                fs::write(&draft, &mine)?;
                fs::rename(draft, &path)?;
            } else {
                fs::write(&path, &mine)?;
            }
            let id = new.put(&case, film)?;
            look_again(&daemon)?;
            let reason = match new {
                New::None => Reason::OwnVersion,
                _ => Reason::Edited,
            };
            let found = finds(&daemon, &[(reason, 1)])?;
            assert!(found[0].text.contains("rename or move your copy"), "{what}");
            wait(&daemon, &what, at(State::UpToDateWithProblems))?;

            let own = case.local.join("own.mkv");
            fs::rename(&path, &own)?;
            if new == New::None {
                assert!(
                    found[0].text.contains("putio-sync folders restore films "),
                    "{found:?}"
                );
                let deadline = Instant::now() + Duration::from_secs(60);
                let deleted = |item: &sync_client::PlanItem| {
                    item.path == Path::new("a.mkv") && item.action == Action::Deleted
                };
                while !daemon.plan("films")?.iter().any(deleted) {
                    assert!(Instant::now() < deadline, "{what}: not deleted");
                }
                daemon.call(Command::RestoreDeleted {
                    account: ACCOUNT,
                    name: "films".into(),
                    remote: found[0].remote.expect("an ID"),
                })?;
            }
            arrives(&case, &daemon, "a.mkv", id)?;
            assert_eq!(fs::read(own)?, mine, "{what}");
        }
    }
    Ok(())
}

#[test]
fn an_item_with_the_name_of_a_new_file_can_make_room() -> io::Result<()> {
    for folder in [false, true] {
        let mut film = 0;
        let case = Case::new(|library, remote| film = library.file(remote, "a.mkv", 1_000))?;
        let taken = case.local.join("a.mkv");
        match folder {
            true => fs::create_dir(&taken)?,
            false => fs::write(&taken, b"mine")?,
        }
        let daemon = case.pair()?;
        let found = finds(&daemon, &[(Reason::Conflict, 1)])?;
        assert!(found[0].text.contains("Rename or move that item"));
        fs::rename(taken, case.local.join("own"))?;
        arrives(&case, &daemon, "a.mkv", film)?;
    }
    Ok(())
}

#[test]
fn a_file_that_cannot_be_checked_has_its_own_reason() -> io::Result<()> {
    let mut ids = Vec::new();
    let case = Case::new(|library, remote| {
        ids.extend((0..4).map(|at| library.file(remote, format!("{at}.mkv"), 1_000)));
    })?;
    // This one was here before Sync.
    let path = |at: usize| case.local.join(format!("{at}.mkv"));
    let mode = |at: usize, mode| fs::set_permissions(path(at), Permissions::from_mode(mode));
    fs::write(path(0), case.put(|library| library.bytes(ids[0]))?)?;
    mode(0, 0o000)?;
    let daemon = case.pair()?;
    let found = finds(&daemon, &[(Reason::Unreadable, 1)])?;
    assert_eq!(found[0].path.as_deref(), Some(Path::new("0.mkv")));
    assert!(later(&found[0]) && found[0].text.contains("Restore read access"));
    wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
    mode(1, 0o000)?;
    look_again(&daemon)?;
    finds(&daemon, &[(Reason::Unreadable, 1), (Reason::Unreadable, 1)])?;
    mode(0, 0o644)?;
    mode(1, 0o644)?;
    look_again(&daemon)?;
    wait(&daemon, "still unreadable", at(State::UpToDate))?;

    fs::remove_file(path(2))?;
    case.put(|library| library.hide_checksum(ids[2], true))?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::DeletedNoChecksum, 1)])?;
    assert!(later(&found[0]), "{found:?}");
    case.put(|library| library.hide_checksum(ids[2], false))?;
    look_again(&daemon)?;
    let done = wait(&daemon, "still hidden", at(State::UpToDate))?;
    assert_eq!(counts(&done), [3, 3, 0, 1]);
    // The same, now that Sync knows that the user deleted it.
    case.put(|library| library.hide_checksum(ids[2], true))?;
    look_again(&daemon)?;
    finds(&daemon, &[(Reason::DeletedNoChecksum, 1)])?;
    case.put(|library| library.rewrite(ids[2], 2_000))?;
    case.put(|library| library.hide_checksum(ids[2], false))?;
    arrives(&case, &daemon, "2.mkv", ids[2])?;

    let link = case.local.with_file_name("link");
    fs::hard_link(path(3), &link)?;
    case.put(|library| library.rewrite(ids[3], 2_000))?;
    look_again(&daemon)?;
    let found = finds(&daemon, &[(Reason::Linked, 1)])?;
    assert!(found[0].text.contains("Delete the other name"), "{found:?}");
    fs::remove_file(link)?;
    arrives(&case, &daemon, "3.mkv", ids[3])
}

#[test]
fn a_folder_that_cannot_be_read_is_named() -> io::Result<()> {
    let case = Case::new(|library, remote| {
        let show = library.folder(remote, "Show");
        let season = library.folder(show, "Season");
        library.file(season, "a.mkv", 1_000);
    })?;
    let daemon = case.pair()?;
    wait(&daemon, "not up to date", at(State::UpToDate))?;
    let folder = case.local.join("Show/Season");
    for mode in [0o000, 0o400, 0o300] {
        fs::set_permissions(&folder, Permissions::from_mode(mode))?;
        look_again(&daemon)?;
        let found = finds(&daemon, &[(Reason::Unreadable, 0)])?;
        assert_eq!(found[0].path.as_deref(), Some(Path::new("Show/Season")));
        let text = &found[0].text;
        assert!(text.contains("Show/Season") && text.contains("Restore access"));
        assert!(found[0].again.is_some());
        fs::set_permissions(&folder, Permissions::from_mode(0o755))?;
        look_again(&daemon)?;
        wait(&daemon, "still closed", at(State::UpToDate))?;
    }
    Ok(())
}

fn add(daemon: &Daemon, remote: u64, local: &Path) -> io::Result<Snapshot> {
    let command = Command::Add {
        account: ACCOUNT,
        remote,
        local: local.to_owned(),
    };
    match daemon.call(command)?.answer {
        Some(Answer::Add(Addition { token, .. })) => daemon.call(Command::Apply { token }),
        other => panic!("{other:?}"),
    }
}

fn remove(daemon: &Daemon, name: &str) -> io::Result<Snapshot> {
    let command = Command::Remove {
        account: Some(ACCOUNT),
        name: name.into(),
    };
    match daemon.call(command)?.answer {
        Some(Answer::Remove(Removal { token, .. })) => daemon.call(Command::Apply { token }),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_removed_folder_pair_takes_its_problems_along() -> io::Result<()> {
    let mut other = 0;
    let case = Case::new(|library, remote| {
        for at in 0..3 {
            library.file(remote, format!("{at}.mkv"), 1_000);
        }
        other = library.folder(0, "Other");
        library.file(other, "a.mkv", 1_000);
    })?;
    for at in 0..2 {
        fs::write(case.local.join(format!("{at}.mkv")), b"mine")?;
    }
    let daemon = case.pair()?;
    finds(&daemon, &[(Reason::Conflict, 1), (Reason::Conflict, 1)])?;
    let local = case.lab.local("other")?;
    fs::write(local.join("a.mkv"), b"mine")?;
    add(&daemon, other, &local)?;
    finds(&daemon, &[(Reason::Conflict, 1); 3])?;

    let after = remove(&daemon, "films")?;
    let named = |snapshot: &Snapshot| {
        let folders = snapshot.folders.as_ref().expect("folders");
        let pairs = folders.pairs.iter().map(|pair| pair.name.clone());
        pairs.collect::<Vec<_>>()
    };
    assert_eq!((after.problems, named(&after)), (1, vec!["Other".into()]));
    let warning = after.warning.expect("a warning");
    assert!(warning.starts_with("Other: "), "{warning}");
    let (left, _) = problems(&daemon)?;
    let left: Vec<_> = left.iter().map(|problem| problem.pair.as_deref()).collect();
    assert_eq!(left, [Some("Other")]);

    let last = remove(&daemon, "Other")?;
    assert_eq!((last.problems, &last.warning), (0, &None));
    assert_eq!(problems(&daemon)?.0.len(), 0);
    assert!(named(&daemon.call(Command::Snapshot)?).is_empty());
    Ok(())
}

#[test]
fn a_new_folder_pair_looks_first_and_counts_right_from_then_on() -> io::Result<()> {
    let mut ids = Vec::new();
    let case = Case::new(|library, remote| {
        ids.extend((0..4).map(|at| library.file(remote, format!("{at}.mkv"), 20_000)));
    })?;
    fs::write(
        case.local.join("0.mkv"),
        case.put(|library| library.bytes(ids[0]))?,
    )?;
    fs::write(case.local.join("1.mkv"), b"mine")?;
    let daemon = case.lab.headless(&case.lab.cloud.token())?;
    daemon.call(Command::Restore)?;
    for again in [false, true] {
        case.lab.cloud.hold();
        let mut pair = checked(add(&daemon, case.remote, &case.local)?);
        assert_eq!(pair.state, Some(State::Looking), "again {again}");
        assert_eq!(pair.files, None, "again {again}");
        let here = if again { 3 } else { 1 };
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut seen = false;
        while !seen || pair.files.is_some_and(|files| files.checking > 0) {
            pair = checked(daemon.call(Command::Snapshot)?);
            if let Some(files) = pair.files {
                assert_eq!((files.total, files.blocked), (4, 1), "again {again}");
                assert_eq!(files.here + files.checking, here, "again {again}");
                seen = true;
            }
            assert!(Instant::now() < deadline, "again {again}: {pair:?}");
        }
        case.lab.cloud.release();
        let done = wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
        assert_eq!(counts(&done), [4, 3, 1, 0], "again {again}");
        let revision = daemon.call(Command::Snapshot)?.revision;
        let kib = 512 + u32::from(again);
        let changed = checked(daemon.call(Command::SetLimit { revision, kib })?);
        assert_eq!(changed.state, Some(State::Looking), "again {again}");
        wait(&daemon, "not settled", at(State::UpToDateWithProblems))?;
        remove(&daemon, &done.name)?;
    }
    Ok(())
}

/// The numbers of one run depend only on its seed.
struct Draw(u64);

impl Draw {
    fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % end as u64) as usize
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> Option<T> {
        let at = self.below(from.len().max(1));
        from.get(at).cloned()
    }
}

/// Every visible file, by its path below `root`.
fn on_disk(root: &Path) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let (mut found, mut pending) = (Vec::new(), vec![root.to_owned()]);
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let name = path.strip_prefix(root).map_err(io::Error::other)?;
            if name.to_string_lossy().starts_with(".putio-sync") {
                continue;
            }
            match path.is_dir() {
                true => pending.push(path),
                false => found.push((name.to_owned(), fs::read(&path)?)),
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Change some files here and on put.io without looking at what fits.
fn change(case: &Case, draw: &mut Draw, round: usize) -> io::Result<String> {
    let (mut done, folders) = (String::new(), ["", "Show", "Show/Season", "Other"]);
    for step in 0..1 + draw.below(4) {
        let here = on_disk(&case.local)?;
        let items = case.put(|library| library.items(case.remote));
        let files: Vec<_> = items.iter().filter(|item| !item.folder).collect();
        let mut places: Vec<_> = items.iter().filter(|item| item.folder).collect();
        places.sort_by_key(|item| item.id);
        let (kind, name) = (draw.below(10), format!("{round} {step}.mkv"));
        let (local, listed) = (draw.pick(&here), draw.pick(&files));
        let (to, place) = (draw.pick(&folders), draw.pick(&places));
        // Files of one size could get the same bytes.
        let size = 2_000 + (10 * round + step) as u64;
        let path = local.as_ref().map(|(path, _)| case.local.join(path));
        let text = match (kind, path, listed) {
            (0, Some(path), _) => fs::remove_file(path).map(|()| "delete"),
            (1, Some(path), _) => fs::write(path, name.as_bytes()).map(|()| "edit"),
            (2, Some(path), _) => {
                let draft = case.local.with_file_name("draft");
                fs::write(&draft, name.as_bytes())?;
                fs::rename(draft, path).map(|()| "replace")
            }
            (3 | 4, Some(path), _) => {
                let folder = case.local.join(to.unwrap_or_default());
                let same = path.file_name().unwrap_or_default().to_owned();
                let target = folder.join(if kind == 3 { same } else { name.into() });
                if !folder.is_dir() || target.exists() {
                    continue;
                }
                fs::rename(path, target).map(|()| "move here")
            }
            (5, _, Some(item)) => case
                .put(|library| library.rewrite(item.id, size))
                .map(|()| "new version"),
            (6, _, Some(item)) => case
                .put(|library| library.overwrite(item.id, size))
                .map(|_| "new ID"),
            (7, _, Some(item)) => case
                .put(|library| library.rename(item.id, name))
                .map(|()| "new name"),
            (8, _, Some(item)) => {
                let place = place.map_or(case.remote, |place| place.id);
                case.put(|library| library.move_to(item.id, place))
                    .map(|()| "new folder")
            }
            (9, _, Some(item)) => {
                case.put(|library| library.file(item.parent, name, size));
                Ok("new file")
            }
            _ => continue,
        }?;
        let on = if kind < 5 {
            local.map(|(path, _)| path)
        } else {
            listed.map(|item| item.name.clone().into())
        };
        done.push_str(&format!("{text} {}; ", on.unwrap_or_default().display()));
    }
    Ok(done)
}

/// Each file from put.io is here with its listed bytes, or a problem names it, or the user deleted
/// it. The numbers say the same.
fn compare(case: &Case, daemon: &Daemon) -> io::Result<()> {
    let pair = wait(daemon, "a file waits without a reason", |pair| {
        at(State::UpToDate)(pair) || at(State::UpToDateWithProblems)(pair)
    })?;
    let (problems, _) = problems(daemon)?;
    let disk = on_disk(&case.local)?.into_iter();
    let disk: BTreeMap<_, _> = disk.map(|(path, bytes)| (bytes, path)).collect();
    let items = case.put(|library| library.items(case.remote));
    let mut open = Vec::new();
    let mut here = 0;
    for item in items.iter().filter(|item| !item.folder) {
        let listed = case.put(|library| library.bytes(item.id))?;
        let named = |problem: &Problem| problem.remote == Some(item.id);
        match (problems.iter().any(named), disk.get(&listed)) {
            (true, _) => (),
            (false, Some(_)) => here += 1,
            (false, None) => open.push((item.id, &item.name)),
        }
    }
    let [_, counted, blocked, deleted] = counts(&pair);
    let paths: Vec<_> = disk.values().collect();
    let text = format!("{pair:?}, not here: {open:?}, {problems:#?}, {paths:?}");
    assert_eq!((counted, deleted), (here, open.len() as u64), "{text}");
    assert_eq!(blocked, problems.len() as u64, "{text}");
    let unclear = |problem: &Problem| problem.reason == Reason::Unclear;
    assert!(!problems.iter().any(unclear), "{text}");
    Ok(())
}

fn random_changes(seed: u64, rounds: usize) -> io::Result<()> {
    let case = Case::new(|library, remote| {
        let show = library.folder(remote, "Show");
        let season = library.folder(show, "Season");
        let other = library.folder(remote, "Other");
        for at in 0..12 {
            library.file(
                [remote, show, season, other][at % 4],
                format!("{at}.mkv"),
                1_000,
            );
        }
    })?;
    let daemon = case.pair()?;
    let (mut draw, mut history) = (Draw(seed), Vec::new());
    for round in 0..rounds {
        wait(&daemon, "not settled", |pair| {
            matches!(
                pair.state,
                Some(State::UpToDate | State::UpToDateWithProblems)
            )
        })?;
        history.push(change(&case, &mut draw, round)?);
        look_again(&daemon)?;
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compare(&case, &daemon)));
        match result {
            Ok(result) => result?,
            Err(_) => panic!("seed {seed}: {history:#?}"),
        }
    }
    Ok(())
}

#[test]
fn the_status_says_what_is_on_the_disk() -> io::Result<()> {
    (1..=4).try_for_each(|seed| random_changes(seed, 12))
}

#[test]
#[ignore = "takes several minutes"]
fn many_runs_say_what_is_on_the_disk() -> io::Result<()> {
    (5..=204).try_for_each(|seed| random_changes(seed, 12))
}
