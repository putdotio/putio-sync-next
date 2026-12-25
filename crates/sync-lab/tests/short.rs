#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::PermissionsExt;
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io, thread};
use sync_client::{Command, Problem, Reason, State};
use sync_lab::installed::{Answer, Installed, OFF, answer, done};
use sync_lab::{ACCOUNT, Daemon, Fault, Lab, Library};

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
    let advice = "Nothing with ID 999 was deleted on this computer. To list deleted files, run \"putio-sync plan films\".\n";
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
    let reaches = |daemon: &Daemon, wanted: State, text: Option<&str>| -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let seen = daemon.call(Command::Snapshot)?;
            let state = seen.folders.as_ref().and_then(|all| all.pairs[0].state);
            if state == Some(wanted) && seen.warning.as_deref() == text {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{seen:?}, not {text:?}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    let arrives = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !local.join(name).exists() {
            assert!(Instant::now() < deadline, "{name} did not arrive");
            thread::sleep(Duration::from_millis(10));
        }
    };
    arrives("a.mkv");

    lab.cloud.library(|library| {
        library.rename(remote, "Movies")?;
        library.move_to(remote, shelf)?;
        library.file(remote, "b.mkv", 1_000);
        Ok::<_, io::Error>(())
    })?;
    arrives("b.mkv");
    reaches(&daemon, State::UpToDate, None)?;

    lab.cloud.library(|library| library.remove(remote))?;
    let advice = "is gone. Restore it there, or run \"putio-sync remove films\".";
    let known = format!("films: The folder /Shelf/Movies on put.io {advice}");
    reaches(&daemon, State::Unavailable, Some(&known))?;
    lab.cloud.library(|library| library.restore(remote))?;
    reaches(&daemon, State::UpToDate, None)?;

    lab.cloud.library(|library| {
        library.remove(remote)?;
        let other = library.folder(shelf, "Movies");
        library.file(other, "c.mkv", 1_000);
        Ok::<_, io::Error>(())
    })?;
    reaches(&daemon, State::Unavailable, Some(&known))?;
    let unknown = format!("The put.io folder of films {advice}");
    assert_eq!(cli(&["plan", "films"])?, failed(&format!("{unknown}\n")));
    drop(daemon);
    daemon = lab.headless(&lab.cloud.token())?;
    let after = format!("films: {unknown}");
    reaches(&daemon, State::Unavailable, Some(&after))?;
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
