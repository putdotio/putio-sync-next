#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, thread};
use sync_client::{Command, Problem, Reason, Snapshot, State};
use sync_lab::installed::{Answer, IDLE, Installed, OFF, answer, done, off};
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library, Link};

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");

fn failed(err: &str) -> Answer {
    Answer {
        code: Some(1),
        out: String::new(),
        err: err.into(),
    }
}

#[test]
fn a_short_command_starts_sync_unless_the_user_stopped_it() -> io::Result<()> {
    let sync = Installed::new(CLI, DAEMON, Library::new(1))?;
    sync.start()?;
    sync.stop()?;
    let commands = [
        &["folders", "retry", "films"][..],
        &["folders", "pause", "films"],
        &["folders", "resume", "films"],
        &["folders", "restore", "films", "5"],
        &["plan", "films"],
    ];
    for args in commands {
        assert_eq!(sync.cli(args)?, failed(OFF), "{args:?}");
        assert!(sync.services()?.is_empty());
    }
    for args in [
        &["plan", "--json"][..],
        &["folders", "retry", "--json"],
        &["folders", "restore", "--json", "5"],
    ] {
        assert_eq!(sync.cli(args)?.code, Some(2), "{args:?}");
        assert!(sync.services()?.is_empty());
    }
    sync.start()?;
    sync.kill()?;
    for args in [&["plan", "-x"][..], &["folders", "retry", "-x"]] {
        assert_eq!(sync.cli(args)?, off(IDLE), "{args:?}");
        assert!(sync.services()?.is_empty());
    }
    sync.start()?;
    for args in commands {
        sync.kill()?;
        let login = failed("Not signed in. Run \"putio-sync login\".\n");
        assert_eq!(sync.cli(args)?, login, "{args:?}");
        sync.settles("the command did not start Sync", 1)?;
    }
    Ok(())
}

#[test]
fn a_folder_name_is_enough_for_every_folder_command() -> io::Result<()> {
    let mut library = Library::new(24);
    let remote = library.folder(0, "Films");
    let film = library.file(remote, "a.mkv", 1_000);
    library.file(remote, "b.mkv", 1_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let cli = |args: &[&str]| -> io::Result<Answer> {
        let mut command = Process::new(CLI);
        let command = command.arg("--profile").arg(lab.profile()).args(args);
        let command = command.env_clear().stdin(Stdio::null());
        answer(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        )
    };
    let missing = "There is no folder named films.\n";
    assert_eq!(cli(&["folders", "pause", "films"])?, failed(missing));
    daemon.pair("films", &local, remote)?;
    let reaches = |wanted: State| -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let folders = daemon.call(Command::Snapshot)?.folders.expect("folders");
            if folders.pairs[0].state == Some(wanted) {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{folders:?}, not {wanted:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    reaches(State::UpToDate)?;
    for args in [
        &["folders", "retry", "Moveis"][..],
        &["folders", "restore", "Moveis", "5"],
        &["plan", "Moveis"],
    ] {
        let missing = "There is no folder named Moveis. Your folders: films.\n";
        assert_eq!(cli(args)?, failed(missing));
    }
    let paused = cli(&["folders", "pause", "films"])?;
    assert_eq!(paused, done("films is paused.\n"));
    reaches(State::Paused)?;
    let paused = "films is paused. First run \"putio-sync folders resume films\".\n";
    for args in [
        &["folders", "retry", "films"][..],
        &["folders", "restore", "films", "5"],
        &["plan", "films"],
    ] {
        assert_eq!(cli(args)?, failed(paused), "{args:?}");
    }
    let resumed = cli(&["folders", "resume", "films"])?;
    assert_eq!(resumed, done("films is on again.\n"));
    reaches(State::UpToDate)?;
    assert_eq!(cli(&["plan", "films"])?, done("No changes for films.\n"));

    fs::remove_file(local.join("a.mkv"))?;
    fs::write(local.join("new.mkv"), "mine")?;
    lab.cloud
        .library(|library| library.file(remote, "new.mkv", 1_000));
    let looks = done("Sync tries the failed downloads of films again.\n");
    assert_eq!(cli(&["folders", "retry", "films"])?, looks);
    let plan = format!(
        "1 change for films. This only shows them.\n  Conflict   new.mkv\n\nDeleted here, kept on put.io:\n{film:>10}   a.mkv\nTo download one again: putio-sync folders restore films ID\n"
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while cli(&["plan", "films"])? != done(&plan) {
        assert!(Instant::now() < deadline, "{:?}", cli(&["plan", "films"]));
    }
    let restored = cli(&["folders", "restore", "films", &film.to_string()])?;
    assert_eq!(restored, done("Sync downloads it again.\n"));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !local.join("a.mkv").exists() {
        assert!(Instant::now() < deadline, "the file did not return");
        thread::sleep(Duration::from_millis(10));
    }
    let unknown = cli(&["folders", "restore", "films", "999"])?;
    let advice = "Nothing with ID 999 can be restored. To list files and updates you can restore, run \"putio-sync plan films\".\n";
    assert_eq!(unknown, failed(advice));
    let wrong = cli(&["folders", "restore", "films", "a.mkv"])?;
    assert_eq!((wrong.code, &*wrong.out), (Some(2), ""));
    Ok(())
}

#[test]
fn a_put_io_folder_that_is_gone_says_which_one_and_what_helps() -> io::Result<()> {
    let mut library = Library::new(25);
    let remote = library.folder(0, "Films");
    library.file(remote, "a.mkv", 1_000);
    let shelf = library.folder(0, "Shelf");
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_millis(100)));
    let local = lab.local("films")?;
    let mut daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;
    let cli = |args: &[&str]| -> io::Result<Answer> {
        let mut command = Process::new(CLI);
        let command = command.arg("--profile").arg(lab.profile()).args(args);
        let command = command.env_clear().stdin(Stdio::null());
        answer(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        )
    };
    fn reaches(
        daemon: &Daemon,
        wanted: State,
        text: Option<&str>,
        path: Option<&Path>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let seen = daemon.call(Command::Snapshot)?;
            if let Some(pair) = seen.folders.as_ref().and_then(|all| all.pairs.first())
                && pair.state == Some(wanted)
                && pair.remote_path.as_deref() == path
                && seen.warning.as_deref() == text
            {
                return Ok(());
            }
            assert!(
                Instant::now() < deadline,
                "{seen:?}, not {wanted:?} at {path:?} with {text:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    let arrives = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !local.join(name).exists() {
            assert!(Instant::now() < deadline, "{name} did not arrive");
            thread::sleep(Duration::from_millis(10));
        }
    };
    arrives("a.mkv");

    // The root listing still says Films, but the listing of its children will include b.mkv.
    let (listed, release) = lab.cloud.hold_listing(0);
    listed
        .recv_timeout(Duration::from_secs(5))
        .map_err(io::Error::other)?;
    lab.cloud.library(|library| {
        library.rename(remote, "Movies")?;
        library.move_to(remote, shelf)?;
        library.file(remote, "b.mkv", 1_000);
        Ok::<_, io::Error>(())
    })?;
    drop(release);
    arrives("b.mkv");
    let moved = Some(Path::new("/Shelf/Movies"));
    reaches(&daemon, State::UpToDate, None, moved)?;

    lab.cloud.library(|library| library.remove(remote))?;
    let advice = "is gone. Restore it there, or run \"putio-sync remove films\".";
    let known = format!("films: The folder /Shelf/Movies on put.io {advice}");
    reaches(&daemon, State::Unavailable, Some(&known), moved)?;
    lab.cloud.library(|library| library.restore(remote))?;
    reaches(&daemon, State::UpToDate, None, moved)?;

    lab.cloud.library(|library| {
        library.remove(remote)?;
        let other = library.folder(shelf, "Movies");
        library.file(other, "c.mkv", 1_000);
        Ok::<_, io::Error>(())
    })?;
    reaches(&daemon, State::Unavailable, Some(&known), moved)?;
    let unknown = format!("The put.io folder of films {advice}");
    let plan = format!("The folder /Shelf/Movies on put.io {advice}\n");
    assert_eq!(cli(&["plan", "films"])?, failed(&plan));
    drop(daemon);
    daemon = lab.headless(&lab.cloud.token())?;
    let after = format!("films: {unknown}");
    reaches(&daemon, State::Unavailable, Some(&after), None)?;
    let other = lab.local("other")?;
    let added = cli(&["add", "/Shelf/Movies", &other.to_string_lossy(), "--yes"])?;
    let refused = format!("Sync cannot check the folder pair films. {unknown}\n");
    assert_eq!(added, failed(&refused));
    cli(&["folders", "pause", "films"])?;
    let resumed = cli(&["folders", "resume", "films"])?;
    assert_eq!(resumed, failed(&format!("{unknown}\n")));
    let removed = cli(&["remove", "films", "--yes"])?;
    assert_eq!(removed.code, Some(0), "{removed:?}");
    assert!(local.join("a.mkv").exists() && !local.join("c.mkv").exists());
    Ok(())
}

fn settled(daemon: &Daemon) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let folders = daemon.call(Command::Snapshot)?.folders;
        if folders.is_some_and(|all| all.pairs[0].state == Some(State::UpToDate)) {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "not up to date");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The one problem of `daemon`, once it has this reason.
fn problem(daemon: &Daemon, reason: Reason) -> io::Result<Problem> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let account = ACCOUNT;
        let seen = daemon.call(Command::Problems { account })?;
        let mut items = seen.folders.unwrap().problems.expect("a list").items;
        if items.len() == 1 && items[0].reason == reason {
            return Ok(items.remove(0));
        }
        assert!(Instant::now() < deadline, "{items:?}, not {reason:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_folder_without_access_is_not_a_missing_one() -> io::Result<()> {
    for (mode, reason, text) in [
        (
            0o000,
            Reason::Unreadable,
            "Sync cannot open {}. Restore access to it.",
        ),
        (
            0o555,
            Reason::ReadOnly,
            "Sync cannot write to {}. Restore write access to it.",
        ),
    ] {
        let mut library = Library::new(26);
        let remote = library.folder(0, "Films");
        library.file(remote, "a.mkv", 1_000);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, Duration::from_secs(3600)));
        let local = lab.local("films")?;
        let daemon = lab.headless(&lab.cloud.token())?;
        daemon.pair("films", &local, remote)?;
        settled(&daemon)?;
        let text = text.replace("{}", &local.to_string_lossy());
        fs::set_permissions(&local, fs::Permissions::from_mode(mode))?;
        let account = ACCOUNT;
        let seen = daemon.call(Command::Problems { account });
        let retried = daemon.call(Command::Retry {
            account,
            name: "films".into(),
        });
        thread::sleep(Duration::from_secs(1));
        let later = daemon.call(Command::Problems { account });
        fs::set_permissions(&local, fs::Permissions::from_mode(0o755))?;
        retried?;
        for seen in [seen?, later?] {
            let items = seen.folders.unwrap().problems.expect("a list").items;
            let found: Vec<_> = items.iter().map(|one| (one.reason, &*one.text)).collect();
            assert_eq!(found, [(reason, &*text)]);
        }
    }
    Ok(())
}

#[test]
fn a_long_api_limit_shows_its_real_end() -> io::Result<()> {
    let mut library = Library::new(27);
    let remote = library.folder(0, "Films");
    library.file(remote, "a.mkv", 1_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_millis(200)));
    let local = lab.local("films")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;
    settled(&daemon)?;
    lab.cloud.fail(0, Fault::Limited(600));
    let start = SystemTime::now();
    let found = problem(&daemon, Reason::Limited)?;
    let text = "Downloads wait. put.io asked for a pause of 10 min.";
    assert_eq!((&*found.text, &found.pair), (text, &None));
    let wait = found.again.unwrap().duration_since(start).unwrap();
    assert!((500..=700).contains(&wait.as_secs()), "{wait:?}");
    let plan = daemon.plan("films").unwrap_err().to_string();
    assert_eq!(plan, "put.io asked for a pause of 10 min.");
    Ok(())
}

struct Gone {
    lab: Lab,
    local: std::path::PathBuf,
    remote: u64,
}

impl Gone {
    /// One folder that is up to date. Sync checks put.io again after `every`.
    fn new(every: Duration) -> io::Result<(Self, Daemon)> {
        let mut library = Library::new(26);
        let remote = library.folder(0, "Films");
        library.file(remote, "a.mkv", 1_000);
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, every));
        let local = lab.local("films")?;
        let case = Self { lab, local, remote };
        let daemon = case.start()?;
        daemon.pair("films", &case.local, remote)?;
        settled(&daemon)?;
        Ok((case, daemon))
    }

    fn start(&self) -> io::Result<Daemon> {
        self.lab.headless(&self.lab.cloud.token())
    }

    /// Wait for this state, and return what Sync said on the way.
    fn reaches(daemon: &Daemon, wanted: State) -> io::Result<Vec<String>> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut said = Vec::new();
        loop {
            let seen = daemon.call(Command::Snapshot)?;
            said.extend(seen.warning.clone());
            let pair = seen.folders.as_ref().map(|all| &all.pairs[0]);
            if pair.and_then(|pair| pair.state) == Some(wanted) {
                return Ok(said);
            }
            assert!(Instant::now() < deadline, "{seen:?}, not {wanted:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn plan(&self) -> io::Result<Answer> {
        let mut command = Process::new(CLI);
        let command = command.arg("--profile").arg(self.lab.profile());
        let command = command.args(["plan", "films"]).env_clear();
        let command = command.stdin(Stdio::null()).stdout(Stdio::piped());
        answer(command.stderr(Stdio::piped()).spawn()?)
    }
}

const GONE: &str = "on put.io is gone. Restore it there, or run \"putio-sync remove films\".";

#[test]
fn a_folder_that_returns_is_never_called_gone() -> io::Result<()> {
    let (case, daemon) = Gone::new(Duration::from_millis(100))?;
    drop(daemon);
    case.lab
        .cloud
        .library(|library| library.remove(case.remote))?;
    let daemon = case.start()?;
    Gone::reaches(&daemon, State::Unavailable)?;
    case.lab.cloud.library(|library| {
        library.restore(case.remote)?;
        library.file(case.remote, "b.mkv", 1_000);
        Ok::<_, io::Error>(())
    })?;
    Gone::reaches(&daemon, State::UpToDate)?;
    assert_eq!(daemon.call(Command::Snapshot)?.problems, 0);
    let files = ["a.mkv", "b.mkv"].map(|name| case.local.join(name).exists());
    assert_eq!(files, [true, true]);

    case.lab
        .cloud
        .library(|library| library.remove(case.remote))?;
    let said = Gone::reaches(&daemon, State::Unavailable)?;
    let known = format!("films: The folder /Films {GONE}");
    assert_eq!(said.last(), Some(&known));
    let files = ["a.mkv", "b.mkv"].map(|name| case.local.join(name).exists());
    assert_eq!(files, [true, true]);
    Ok(())
}

#[test]
fn only_put_io_can_say_that_a_folder_is_gone() -> io::Result<()> {
    let (case, mut daemon) = Gone::new(Duration::from_millis(100))?;
    // The first checks of the session and the folder, and those of the next listing.
    for skip in 1..=8 {
        drop(daemon);
        case.lab.cloud.take_requests();
        case.lab.cloud.fail_call(skip, Fault::NoPage);
        daemon = case.start()?;
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut asked = 0;
        while asked <= skip {
            asked += case.lab.cloud.take_requests().len();
            assert!(Instant::now() < deadline, "the fault did not come");
            thread::sleep(Duration::from_millis(10));
        }
        let said = Gone::reaches(&daemon, State::UpToDate)?;
        assert!(
            !said.iter().any(|text| text.contains("gone")),
            "{skip}: {said:?}"
        );
    }
    Ok(())
}

#[test]
fn a_failed_command_keeps_the_folders() -> io::Result<()> {
    let (case, daemon) = Gone::new(Duration::from_secs(3600))?;
    for fault in [Fault::NoPage, Fault::Unavailable, Fault::LostReply] {
        for command in [
            Command::Plan {
                account: ACCOUNT,
                name: "films".into(),
            },
            Command::RestoreDeleted {
                account: ACCOUNT,
                name: "films".into(),
                remote: 5,
            },
        ] {
            case.lab.cloud.fail_call(1, fault);
            daemon.call(command).unwrap_err();
            let seen = daemon.call(Command::Snapshot)?;
            let pair = &seen.folders.as_ref().expect("folders").pairs[0];
            assert_eq!(pair.state, Some(State::UpToDate), "{seen:?}");
            assert_eq!(seen.warning, None);
        }
    }
    let answer = case.plan()?;
    assert_eq!(answer, done("No changes for films.\n"));

    case.lab
        .cloud
        .library(|library| library.remove(case.remote))?;
    let text = format!("The folder /Films {GONE}\n");
    case.lab.cloud.set_link(Link {
        delay: Duration::from_millis(200),
        ..Link::default()
    });
    assert_eq!(case.plan()?, failed(&text));
    let seen = daemon.call(Command::Snapshot)?;
    let pair = &seen.folders.as_ref().expect("folders").pairs[0];
    assert_eq!(pair.state, Some(State::Unavailable), "{seen:?}");
    case.lab
        .cloud
        .library(|library| library.restore(case.remote))?;
    Gone::reaches(&daemon, State::UpToDate)?;
    assert!(case.local.join("a.mkv").exists());
    Ok(())
}

#[test]
fn a_deleted_folder_does_not_stop_the_others() -> io::Result<()> {
    let mut library = Library::new(27);
    let [films, shows] = ["Films", "shows"].map(|name| library.folder(0, name));
    library.file(films, "a.mkv", 1_000);
    library.file(shows, "b.mkv", 1_000);
    let mut lab = Lab::new(DAEMON, library)?;
    lab.downloads = Some((2, Duration::from_millis(100)));
    let mut daemon = lab.headless(&lab.cloud.token())?;
    let (deleted, healthy) = (lab.local("films")?, lab.local("shows")?);
    daemon.pair("films", &deleted, films)?;
    let added = daemon.call(Command::Add {
        account: ACCOUNT,
        remote: shows,
        local: healthy.clone(),
    })?;
    let Some(sync_client::Answer::Add(added)) = added.answer else {
        panic!("{added:?}");
    };
    daemon.call(Command::Apply { token: added.token })?;
    let waits = |daemon: &Daemon, wanted: [State; 2]| -> io::Result<Snapshot> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let seen = daemon.call(Command::Snapshot)?;
            let pairs = seen.folders.iter().flat_map(|all| &all.pairs);
            let states: Vec<_> = pairs.map(|pair| pair.state).collect();
            if states == wanted.map(Some) {
                return Ok(seen);
            }
            assert!(Instant::now() < deadline, "{seen:?}, not {wanted:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    waits(&daemon, [State::UpToDate; 2])?;

    lab.cloud.library(|library| library.remove(films))?;
    for (restart, name) in [(false, "c.mkv"), (true, "d.mkv")] {
        if restart {
            drop(daemon);
            daemon = lab.headless(&lab.cloud.token())?;
        }
        waits(&daemon, [State::Unavailable, State::UpToDate])?;
        lab.cloud
            .library(|library| library.file(shows, name, 1_000));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !healthy.join(name).exists() {
            assert!(Instant::now() < deadline, "{name} did not arrive");
            thread::sleep(Duration::from_millis(10));
        }
        let seen = waits(&daemon, [State::Unavailable, State::UpToDate])?;
        let warning = seen.warning.expect("a problem");
        let advice = "is gone. Restore it there, or run \"putio-sync remove films\".";
        assert!(warning.ends_with(advice), "{warning}");
        assert_eq!(seen.problems, 1);
        assert!(deleted.join("a.mkv").exists() && healthy.join("b.mkv").exists());
    }
    assert!(healthy.join("c.mkv").exists());
    Ok(())
}

/// A sandbox stands in for the privacy settings: both refuse to open a folder with `EPERM`.
#[cfg(target_os = "macos")]
#[test]
fn a_folder_that_macos_refuses_has_its_own_advice() -> io::Result<()> {
    use sync_client::{Answer, Refusal};
    const CLOSED: &str = "macOS does not let Sync open {}. If \"sync-daemon\" is in System Settings > Privacy & Security > Files & Folders, allow it there.";
    const LOCKED: &str =
        "macOS does not let Sync change {}. If it is locked in Finder, unlock it there.";
    const LOCKED_FILE: &str = "macOS does not let Sync change a.mkv or its folder. If one of them is locked in Finder, unlock it there.";
    let tools = tempfile::tempdir()?;
    let program = tools.path().join("sync-daemon");
    let guard = tools.path().join("guard");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\n[ -e '{}' ] || exec '{DAEMON}' \"$@\"\nexec /usr/bin/sandbox-exec -p '(version 1)(allow default)(deny file-read-data (regex #\"/closed[a-z]*$\"))' '{DAEMON}' \"$@\"\n",
            guard.display()
        ),
    )?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;

    let mut library = Library::new(27);
    let remote = library.folder(0, "Films");
    let other = library.folder(0, "Music");
    let film = library.file(remote, "a.mkv", 1_000);
    let mut lab = Lab::new(&program, library)?;
    lab.downloads = Some((2, Duration::from_secs(3600)));
    let local = lab.local("closed")?;
    let new = lab.local("closednew")?;
    let text = |text: &str, path: &std::path::Path| text.replace("{}", &path.to_string_lossy());
    let flag = |flag: &str, path: &std::path::Path| {
        let mut change = Process::new("/usr/bin/chflags");
        change
            .arg(flag)
            .arg(path)
            .status()
            .map(|status| assert!(status.success()))
    };
    let add = |daemon: &Daemon| -> io::Result<Option<Answer>> {
        let command = Command::Add {
            account: ACCOUNT,
            remote: other,
            local: new.clone(),
        };
        Ok(daemon.call(command)?.answer)
    };
    let retry = || Command::Retry {
        account: ACCOUNT,
        name: "films".into(),
    };

    fs::write(&guard, "")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let reason = text(CLOSED, &new);
    let refusal = Refusal::Contents { reason };
    assert_eq!(add(&daemon)?, Some(Answer::Refused(refusal)));
    daemon.kill()?;
    fs::remove_file(&guard)?;

    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("films", &local, remote)?;
    settled(&daemon)?;
    assert!(matches!(add(&daemon)?, Some(Answer::Add(_))));
    flag("uchg", &local)?;
    let seen = daemon
        .call(retry())
        .and_then(|_| problem(&daemon, Reason::ReadOnly));
    flag("nouchg", &local)?;
    assert_eq!(seen?.text, text(LOCKED, &local));

    let file = local.join("a.mkv");
    lab.cloud
        .library(|library| library.overwrite(film, 2_000))?;
    flag("uchg", &file)?;
    let seen = daemon.call(retry()).and_then(|_| {
        let seen = problem(&daemon, Reason::ReadOnly);
        seen.map(|seen| (seen, fs::metadata(&file).map(|meta| meta.len())))
    });
    flag("nouchg", &file)?;
    let (seen, size) = seen?;
    assert_eq!((seen.text.as_str(), size?), (LOCKED_FILE, 1_000));
    daemon.call(retry())?;
    settled(&daemon)?;
    assert_eq!(fs::metadata(&file)?.len(), 2_000);
    daemon.kill()?;

    fs::write(&guard, "")?;
    let daemon = lab.headless(&lab.cloud.token())?;
    let seen = problem(&daemon, Reason::Unreadable)?;
    assert_eq!(seen.text, text(CLOSED, &local));
    let pair = "films".into();
    let reason = text(CLOSED, &local);
    let refusal = Refusal::OtherPair { pair, reason };
    assert_eq!(add(&daemon)?, Some(Answer::Refused(refusal)));
    Ok(())
}
