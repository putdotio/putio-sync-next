#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, Snapshot, call};
use sync_lab::Library;
use sync_lab::installed::{IDLE, Installed, OFF, STOPPED, answer, done, end, off, wait};

fn installed(library: Library) -> io::Result<Installed> {
    let cli = env!("CARGO_BIN_EXE_lab-cli");
    Installed::new(cli, env!("CARGO_BIN_EXE_lab-daemon"), library)
}

fn mode(path: &Path) -> io::Result<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o777)
}

#[test]
fn questions_and_mistakes_never_start_a_service() -> io::Result<()> {
    let sync = installed(Library::new(1))?;
    assert_eq!(sync.cli(&["--help"])?.code, Some(0));
    assert_eq!(sync.cli(&["stop", "now"])?.code, Some(2));
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    let stop = sync.cli(&["stop"])?;
    assert_eq!(
        stop,
        done("Sync was never started here, so there is nothing to stop.\n")
    );
    assert!(!sync.profile().exists());
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn failures_say_what_to_do_without_a_system_error() -> io::Result<()> {
    let sync = installed(Library::new(2))?;
    let open = sync.root.join("open");
    fs::create_dir(&open)?;
    fs::set_permissions(&open, Permissions::from_mode(0o755))?;
    let broken = sync.root.join("broken");
    fs::create_dir(&broken)?;
    fs::set_permissions(&broken, Permissions::from_mode(0o700))?;
    fs::write(broken.join("config.toml"), "download_limit_kib = 'fast'\n")?;
    let long = sync.root.join("x".repeat(120));
    fs::create_dir(&long)?;
    fs::set_permissions(&long, Permissions::from_mode(0o700))?;
    for (profile, text) in [
        (sync.root.join("missing"), "It does not exist."),
        (open, "Try: chmod 700"),
        (broken, "Sync could not start."),
        (long, "Its path is too long."),
    ] {
        let profile = profile.to_string_lossy();
        let failed = sync.cli(&["--profile", &profile, "start"])?;
        assert_eq!((failed.code, &*failed.out), (Some(1), ""), "{failed:?}");
        assert!(failed.err.contains(text), "{}", failed.err);
        assert!(!failed.err.contains("os error"), "{}", failed.err);
    }
    let refused = sync.cli(&["operation", "commit", "7", "x"])?;
    assert_eq!(refused.code, Some(1));
    assert!(refused.err.contains("only in test builds"), "{refused:?}");
    sync.kill()?;
    let program = sync.root.join("sync-daemon");
    fs::remove_file(&program)?;
    fs::write(
        &program,
        "#!/bin/sh\n[ \"$2\" = --background ] && kill -9 $$\nexit 5\n",
    )?;
    fs::set_permissions(&program, Permissions::from_mode(0o755))?;
    let log = sync.profile().join("sync.log");
    fs::write(&log, "an earlier failure\n")?;
    let silent = sync.cli(&["start"])?;
    assert!(silent.err.contains("Sync could not start."), "{silent:?}");
    assert!(silent.err.contains("It gave no reason."), "{silent:?}");
    fs::remove_file(&log)?;
    fs::write(sync.root.join("private"), "a private line\n")?;
    symlink(sync.root.join("private"), &log)?;
    let linked = sync.cli(&["start"])?;
    let text = "Another file has the name \"sync.log\" there.";
    assert!(linked.err.contains(text), "{linked:?}");
    fs::remove_file(program)?;
    let missing = sync.cli(&["start"])?;
    assert!(missing.err.contains("Install Sync again."), "{missing:?}");
    Ok(())
}

#[test]
fn stop_holds_until_start() -> io::Result<()> {
    let sync = installed(Library::new(3))?;
    sync.start()?;
    let profile = sync.profile();
    assert_eq!(mode(&profile)?, 0o700);
    assert_eq!(mode(&profile.join("sync.log"))?, 0o600);
    assert_eq!(sync.cli(&["status"])?.code, Some(0));
    sync.start()?;

    sync.stop()?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    sync.stop()?;
    let mut service = sync.command("sync-daemon");
    let mut service = service.arg(&profile).arg("--background").spawn()?;
    wait("a stopped service stays", || {
        Ok(service.try_wait()?.is_some())
    })?;
    assert_eq!(answer(service)?.code, Some(0));
    let refused = sync.cli(&["folders"])?;
    assert_eq!((refused.code, &*refused.err), (Some(1), OFF));
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    assert!(sync.services()?.is_empty());

    sync.start()?;
    sync.kill()?;
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    assert!(sync.services()?.is_empty());
    sync.stop()?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    Ok(())
}

#[test]
fn stop_holds_in_a_damaged_profile() -> io::Result<()> {
    let sync = installed(Library::new(12))?;
    sync.start()?;
    sync.kill()?;
    fs::write(sync.profile().join("sync.db"), "damaged")?;
    sync.stop()?;
    let mut service = sync.command("sync-daemon");
    let service = service.arg(sync.profile()).arg("--background").spawn()?;
    assert_eq!(answer(service)?.code, Some(0));
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    assert_eq!(sync.cli(&["start"])?.code, Some(1));
    Ok(())
}

#[test]
fn start_and_stop_end_a_service_of_another_version() -> io::Result<()> {
    let sync = installed(Library::new(13))?;
    for command in ["start", "stop"] {
        sync.start()?;
        sync.kill()?;
        let other = other_version(&sync, "1")?;
        for asking in ["status", "folders"] {
            let refused = sync.cli(&[asking])?;
            assert_eq!(refused.code, Some(1), "{refused:?}");
            assert!(refused.err.contains("putio-sync start"), "{refused:?}");
        }
        let ended = sync.cli(&[command])?;
        assert_eq!((ended.code, &*ended.err), (Some(0), ""), "{ended:?}");
        assert_eq!(answer(other)?.code, None, "no signal");
        if command == "start" {
            assert_eq!(sync.cli(&["status"])?.code, Some(0));
        } else {
            assert_eq!(sync.cli(&["status"])?, off(OFF));
        }
        sync.settles("not one service", usize::from(command == "start"))?;
        sync.stop()?;
    }
    Ok(())
}

fn other_version(sync: &Installed, version: &str) -> io::Result<Child> {
    let mut other = sync.command("putio-sync");
    let other = other.arg("other-version").arg(sync.profile()).arg(version);
    let other = other.spawn()?;
    wait("no other version", || {
        Ok(sync.cli(&["status"])?.err.contains("version of Sync"))
    })?;
    Ok(other)
}

#[test]
fn only_stop_ends_a_newer_service() -> io::Result<()> {
    let sync = installed(Library::new(14))?;
    sync.start()?;
    sync.kill()?;
    let newer = other_version(&sync, "9999")?;
    for command in ["start", "status", "folders"] {
        let refused = sync.cli(&[command])?;
        assert_eq!(refused.code, Some(1), "{refused:?}");
        assert!(refused.err.contains("Update putio-sync"), "{refused:?}");
    }
    assert_eq!(sync.cli(&["stop"])?, done(STOPPED));
    assert_eq!(answer(newer)?.code, None, "no signal");
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    Ok(())
}

#[test]
fn stop_ends_a_frozen_service() -> io::Result<()> {
    let sync = installed(Library::new(15))?;
    sync.start()?;
    let service = sync.services()?[0];
    // SAFETY: kill takes no pointers, and the process belongs to this test.
    unsafe { libc::kill(service, libc::SIGSTOP) };
    let mut stop = sync.command("putio-sync");
    let stop = stop.env("SYNC_LAB_PATIENCE", "2").arg("stop").spawn()?;
    assert_eq!(answer(stop)?, done(STOPPED));
    sync.settles("the frozen service stays", 0)?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    sync.start()
}

#[test]
fn a_failed_test_leaves_no_process() -> io::Result<()> {
    let sync = installed(Library::new(16))?;
    sync.start()?;
    sync.kill()?;
    let mut other = other_version(&sync, "1")?;
    drop(sync);
    thread::sleep(Duration::from_secs(1));
    let ended = other.try_wait()?;
    other.kill()?;
    assert!(ended.is_some(), "a process of the lab stays");
    Ok(())
}

/// A login service starts the daemon again after each failure, so only a failure that can pass may
/// end with one.
#[test]
fn a_profile_that_cannot_open_ends_the_service_with_a_reason() -> io::Result<()> {
    const DAMAGED: &str = "Its saved state is damaged. To begin again, rename the folder";
    let sync = installed(Library::new(17))?;
    let profile = sync.profile();
    let write = |name: &str, bytes: &[u8]| fs::write(profile.join(name), bytes);
    let version = |change: i64| -> io::Result<()> {
        let db = rusqlite::Connection::open(profile.join("runtime.sqlite"));
        let db = db.map_err(io::Error::other)?;
        let now: i64 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(io::Error::other)?;
        db.pragma_update(None, "user_version", now + change)
            .map_err(io::Error::other)
    };
    let lock = |mode| {
        let mode = Permissions::from_mode(mode);
        fs::set_permissions(profile.join("owner.lock"), mode)
    };
    for case in [
        "sync.db",
        "runtime.sqlite",
        "owner.lock",
        "newer",
        "sync.log",
    ] {
        sync.start()?;
        sync.kill()?;
        let (saved, wanted) = match case {
            "owner.lock" => {
                lock(0o000)?;
                (Vec::new(), "allow it with chmod 600")
            }
            "newer" => {
                version(100)?;
                (Vec::new(), "Update Sync")
            }
            "sync.log" => {
                fs::remove_file(profile.join(case))?;
                fs::create_dir(profile.join(case))?;
                (Vec::new(), "Another file has the name \"sync.log\"")
            }
            name => {
                let saved = fs::read(profile.join(name))?;
                write(name, &[7; 5000])?;
                (saved, DAMAGED)
            }
        };
        let mut service = sync.command("sync-daemon");
        let service = service.arg(&profile).arg("--background").spawn()?;
        assert_eq!(answer(service)?.code, Some(0), "{case}");
        let status = sync.cli(&["status"])?;
        assert_eq!(status.code, Some(3), "{case}: {status:?}");
        assert!(status.out.contains(wanted), "{case}: {status:?}");
        let start = sync.cli(&["start"])?;
        assert_eq!(start.code, Some(1), "{case}: {start:?}");
        assert!(start.err.contains(wanted), "{case}: {start:?}");
        match case {
            "owner.lock" => lock(0o600)?,
            "newer" => version(-100)?,
            "sync.log" => fs::remove_dir(profile.join(case))?,
            name => write(name, &saved)?,
        }
        sync.start()?;
        sync.kill()?;
        assert_eq!(sync.cli(&["status"])?, off(IDLE), "{case}");
    }
    fs::set_permissions(&profile, Permissions::from_mode(0o755))?;
    let mut service = sync.command("sync-daemon");
    let service = service.arg(&profile).arg("--background").spawn()?;
    assert_eq!(answer(service)?.code, Some(0), "an open folder");
    fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
    let mut service = sync.command("sync-daemon");
    let service = service.arg(&profile).arg("--background").spawn()?;
    sync.settles("no service", 1)?;
    sync.kill_once()?;
    assert_ne!(answer(service)?.code, Some(0), "a crash looks like an end");
    Ok(())
}

#[test]
fn status_names_a_missing_part() -> io::Result<()> {
    let sync = installed(Library::new(18))?;
    sync.start()?;
    sync.kill()?;
    fs::remove_file(sync.root.join("sync-daemon"))?;
    let status = sync.cli(&["status"])?;
    assert_eq!(status.code, Some(3), "{status:?}");
    assert!(status.out.contains("Install Sync again."), "{status:?}");
    Ok(())
}

/// Run the client in a terminal of its own, and collect what the user sees.
fn in_terminal(sync: &Installed, args: &[&str]) -> io::Result<(Child, File, Arc<Mutex<String>>)> {
    let (mut main, mut side) = (0, 0);
    let none = std::ptr::null_mut();
    // SAFETY: openpty fills the two numbers, and accepts null for the rest.
    if unsafe { libc::openpty(&mut main, &mut side, none, none.cast(), none.cast()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty gave both descriptors, and nothing else owns them.
    let (main, side) = unsafe { (File::from_raw_fd(main), File::from_raw_fd(side)) };
    let mut client = sync.command("putio-sync");
    let client = client
        .args(args)
        .stdin(side.try_clone()?)
        .stdout(side)
        .spawn()?;
    let seen = Arc::new(Mutex::new(String::new()));
    let (mut reader, screen) = (main.try_clone()?, Arc::clone(&seen));
    thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(count @ 1..) = reader.read(&mut bytes) {
            let text = String::from_utf8_lossy(&bytes[..count]);
            screen.lock().expect("screen").push_str(&text);
        }
    });
    Ok((client, main, seen))
}

fn shows(screen: &Mutex<String>, text: &str) -> io::Result<()> {
    wait(text, || Ok(screen.lock().expect("screen").contains(text)))
}

#[test]
fn a_login_without_its_service_ends_with_a_plain_text() -> io::Result<()> {
    let sync = installed(Library::new(19))?;
    let (client, _terminal, screen) = in_terminal(&sync, &["login"])?;
    shows(&screen, "app.put.io/link")?;
    sync.kill()?;
    let login = answer(client)?;
    assert_eq!(login.code, Some(1), "{login:?}");
    assert!(login.err.starts_with("Sync ended"), "{login:?}");
    Ok(())
}

#[test]
fn the_tui_shows_a_stop_and_comes_back() -> io::Result<()> {
    let sync = installed(Library::new(20))?;
    let (client, mut terminal, screen) = in_terminal(&sync, &["tui"])?;
    shows(&screen, "Download limit")?;
    sync.stop()?;
    shows(&screen, "Sync is stopped. Run \"putio-sync start\".")?;
    screen.lock().expect("screen").clear();
    sync.start()?;
    shows(&screen, "Download limit")?;
    terminal.write_all(b"q\n")?;
    assert_eq!(answer(client)?.code, Some(0));
    Ok(())
}

#[test]
fn a_command_starts_the_service_and_it_outlives_the_terminal() -> io::Result<()> {
    let sync = installed(Library::new(4))?;
    let mut client = sync.command("putio-sync");
    let client = client.args(["set-limit", "250", "1"]).process_group(0);
    let client = client.spawn()?;
    let group = i32::try_from(client.id()).map_err(io::Error::other)?;
    let answer = answer(client)?;
    assert_eq!(answer.code, Some(0), "{answer:?}");
    // SAFETY: kill takes no pointers, and this test made the group.
    unsafe { libc::kill(-group, libc::SIGHUP) };
    thread::sleep(Duration::from_millis(100));
    let status = sync.cli(&["status"])?;
    assert!(status.out.contains("250 KiB/s"), "{status:?}");
    sync.settles("the service ended with its terminal", 1)?;
    let service = sync.services()?[0];
    // SAFETY: getsid takes no pointers.
    assert_eq!(unsafe { libc::getsid(service) }, service);
    Ok(())
}

#[test]
fn the_log_has_a_size_limit() -> io::Result<()> {
    let sync = installed(Library::new(5))?;
    sync.start()?;
    let log = sync.profile().join("sync.log");
    let full = vec![b'\n'; 1_100_000];
    for _ in 0..2 {
        OpenOptions::new()
            .append(true)
            .open(&log)?
            .write_all(&full)?;
        wait("the log stays full", || {
            sync.cli(&["status"])?;
            Ok(fs::metadata(&log).is_ok_and(|meta| meta.len() < 1_000_000))
        })?;
    }
    let mut logs = Vec::new();
    for entry in fs::read_dir(sync.profile())? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        logs.extend(name.ends_with(".log").then_some(name));
    }
    logs.sort_unstable();
    assert_eq!(logs, ["sync.log", "sync.old.log"]);
    Ok(())
}

fn received(snapshot: Snapshot) -> Option<u64> {
    let pair = snapshot.folders?.pairs.into_iter().next()?;
    Some(pair.downloads?.received)
}

#[test]
fn stop_ends_a_download_and_start_resumes_it() -> io::Result<()> {
    const SIZE: u64 = 1_600_000;
    let mut library = Library::new(6);
    let remote = library.folder(0, "Films");
    library.file(remote, "film.mkv", SIZE);
    let sync = installed(library)?;
    let films = sync.lab.local("films")?;
    let profile = sync.lab.profile();
    let path = profile.to_string_lossy().into_owned();
    let cli = |command: &str| sync.cli(&["--profile", &path, command]);
    let daemon = sync.lab.daemon()?;
    daemon.sign_in(&sync.lab.cloud)?;
    let revision = daemon.call(Command::Snapshot)?.revision;
    daemon.call(Command::SetLimit { revision, kib: 16 })?;
    daemon.pair("films", &films, remote)?;
    drop(daemon);

    assert_eq!(cli("start")?.code, Some(0));
    let mut saved = 0;
    wait("no bytes", || {
        saved = received(call(&profile, Command::Snapshot)?).unwrap_or(0);
        Ok(saved >= 40_000)
    })?;
    let start = Instant::now();
    assert_eq!(cli("stop")?, done(STOPPED));
    let took = start.elapsed();
    assert!(
        took < Duration::from_secs(4),
        "stop waits for a download: {took:?}"
    );
    let log = fs::read_to_string(profile.join("sync.log"))?;
    assert!(!log.contains("panicked"), "{log}");
    sync.settles("the service stays", 0)?;
    assert!(!films.join("film.mkv").exists());
    sync.lab.cloud.take_requests();

    assert_eq!(cli("start")?.code, Some(0));
    wait("no resume", || {
        let now = received(call(&profile, Command::Snapshot)?);
        Ok(now.is_some_and(|now| now >= saved))
    })?;
    let revision = call(&profile, Command::Snapshot)?.revision;
    let kib = 1_048_576;
    call(&profile, Command::SetLimit { revision, kib })?;
    let film = films.join("film.mkv");
    wait("no film", || Ok(film.exists()))?;
    assert_eq!(fs::metadata(film)?.len(), SIZE);
    let requests = sync.lab.cloud.take_requests();
    let media = |line: &&String| line.starts_with("GET https://s1.put.io/");
    let ranges: Vec<_> = requests.iter().filter(media).collect();
    assert!(!ranges.is_empty());
    assert!(
        ranges.iter().all(|line| !line.ends_with("bytes=0-")),
        "{ranges:?}"
    );
    assert_eq!(cli("stop")?, done(STOPPED));
    Ok(())
}

/// `SYNC_LAB_ROUNDS` asks for more rounds than the ones that every run can afford.
fn rounds(usual: u64) -> u64 {
    let wanted = std::env::var("SYNC_LAB_ROUNDS").ok();
    wanted.and_then(|text| text.parse().ok()).unwrap_or(usual)
}

#[test]
fn launchers_that_race_share_one_service() -> io::Result<()> {
    let sync = installed(Library::new(7))?;
    for round in 0..rounds(25) {
        let commands: [&[&str]; 2] = match round % 2 {
            0 => [&["start"], &["start"]],
            _ => [&["start"], &["set-limit", "250", "1"]],
        };
        if round % 2 == 1 {
            fs::remove_dir_all(sync.profile())?;
        }
        let clients = commands.map(|args| sync.spawn(args));
        for client in clients {
            let joined = answer(client?)?;
            assert_eq!((joined.code, &*joined.err), (Some(0), ""), "round {round}");
        }
        sync.settles(&format!("round {round}: not one service"), 1)?;
        sync.stop()?;
        assert_eq!(sync.cli(&["status"])?, off(OFF), "round {round}");
    }
    Ok(())
}

#[test]
fn start_and_stop_at_once_leave_one_clear_state() -> io::Result<()> {
    let sync = installed(Library::new(9))?;
    for round in 0..rounds(25) {
        let clients = [&["stop"], &["start"]].map(|args| sync.spawn(args));
        let [stop, start] = clients.map(|client| answer(client?));
        let (stop, start) = (stop?, start?);
        assert_eq!(stop.code, Some(0), "round {round}: {stop:?}");
        assert!(!start.err.contains("could not"), "round {round}: {start:?}");
        let status = sync.cli(&["status"])?;
        let count = usize::from(status.code == Some(0));
        assert!(count == 1 || status.out == OFF, "round {round}: {status:?}");
        sync.settles(&format!("round {round}: {status:?}"), count)?;
        if round % 2 == 0 {
            sync.start()?;
        }
    }
    Ok(())
}

#[test]
fn a_kill_during_start_or_stop_keeps_the_choice_of_the_user() -> io::Result<()> {
    let sync = installed(Library::new(8))?;
    let interrupted = sync.cli(&["start"])?;
    assert_eq!(interrupted.code, Some(0), "{interrupted:?}");
    sync.kill()?;
    fs::write(sync.profile().join("runtime.sqlite"), "")?;
    fs::write(sync.profile().join("owner.lock"), "")?;
    fs::remove_file(sync.profile().join("sync.db"))?;
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    sync.start()?;
    for round in 0..rounds(25) {
        let delay = Duration::from_millis(round * 3 % 120);
        let start = sync.spawn(&["start"])?;
        thread::sleep(delay);
        sync.kill_once()?;
        let start = answer(start)?;
        assert!(!start.err.contains("os error"), "round {round}: {start:?}");
        sync.start()?;

        let running = sync.services()?;
        let stop = sync.spawn(&["stop"])?;
        thread::sleep(delay / 4);
        end(&running);
        assert_eq!(answer(stop)?, done(STOPPED), "round {round}");
        assert_eq!(sync.cli(&["status"])?, off(OFF), "round {round}");
        sync.settles("a service stays after stop", 0)?;
    }
    Ok(())
}
