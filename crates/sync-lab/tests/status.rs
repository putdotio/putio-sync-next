#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::collections::BTreeSet;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use sync_client::{Command, Files, Pair, Problem, Reason, Snapshot, State};
use sync_lab::{ACCOUNT, Daemon, Lab, Library};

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
            (Reason::Conflict, 1),
            (Reason::Conflict, 1),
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
    let first = daemon.call(Command::Problems { account: ACCOUNT })?;
    let first = first.folders.and_then(|folders| folders.problems);
    let first = first.expect("a list");
    let after = first.next.expect("a second page");
    for at in 0..COUNT {
        fs::remove_file(case.local.join(name(at)))?;
    }
    look_again(&daemon)?;
    wait(&daemon, "still blocked", |pair| pair.problems == 0)?;
    let second = daemon.call(Command::More {
        token: first.token,
        after,
    })?;
    let second = second.folders.and_then(|folders| folders.problems);
    let second = second.expect("the same list");
    assert_eq!(second.total, 1_500);
    let path = second.items[0].path.clone();
    assert_eq!(path, Some(name(after as usize).into()));
    assert!(daemon.call(Command::Problems { account: 8 }).is_err());
    Ok(())
}
