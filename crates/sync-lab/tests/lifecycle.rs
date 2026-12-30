#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, REFUSED, Snapshot, State, call};
use sync_lab::host::Store;
use sync_lab::installed::{Answer, IDLE, Installed, OFF, STOPPED, answer, done, end, off, wait};
use sync_lab::{ACCOUNT, Library};

const SIGNED_OUT: &str = "Signed out. Folder pairs are paused.\n";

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
        #[allow(unused_mut)]
        let mut other = other_version(&sync, "1")?;
        for asking in ["status", "folders"] {
            let refused = sync.cli(&[asking])?;
            assert_eq!(refused.code, Some(1), "{refused:?}");
            assert!(refused.err.contains("putio-sync start"), "{refused:?}");
        }
        #[cfg(target_os = "macos")]
        let original = fs::read(sync.profile().join("owner.lock"))?;
        let ended = sync.cli(&[command])?;
        #[cfg(target_os = "linux")]
        {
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
        #[cfg(target_os = "macos")]
        {
            assert_eq!(ended.code, Some(1), "{command}: {ended:?}");
            assert!(
                ended.err.contains("Transfers may continue"),
                "{command}: {ended:?}"
            );
            assert!(
                ended.err.contains("Activity Monitor"),
                "{command}: {ended:?}"
            );
            assert!(
                other.try_wait()?.is_none(),
                "{command}: the unverified old service was signaled"
            );
            assert_eq!(
                fs::read(sync.profile().join("owner.lock"))?,
                original,
                "{command}: the unverified service marker changed"
            );
            let _ = other.kill();
            let _ = other.wait();
            sync.stop()?;
        }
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

#[cfg(target_os = "linux")]
fn saved_stopped(profile: &Path) -> io::Result<bool> {
    let db =
        rusqlite::Connection::open(profile.join("runtime.sqlite")).map_err(io::Error::other)?;
    db.query_row("SELECT stopped FROM runtime", [], |row| row.get(0))
        .map_err(io::Error::other)
}

/// Create a profile at the usual path, leave the wanted saved state and park it.
#[cfg(target_os = "linux")]
fn park_profile(sync: &Installed, stopped: bool) -> io::Result<PathBuf> {
    let profile = sync.profile();
    let parked = profile.with_extension("parked");
    sync.start()?;
    if stopped {
        sync.stop()?;
    } else {
        sync.kill()?;
    }
    fs::rename(&profile, &parked)?;
    Ok(parked)
}

/// Replace the profile at the usual path as the named daemon flag starts.
#[cfg(target_os = "linux")]
fn swap_profile_on_daemon(
    sync: &Installed,
    flag: &str,
    parked: &Path,
) -> io::Result<(PathBuf, PathBuf)> {
    let program = sync.root.join("sync-daemon");
    let real = sync.root.join("sync-daemon-real");
    let profile = sync.profile();
    let moved = profile.with_extension("moved");
    let swapped = sync.root.join("swapped");
    fs::rename(&program, &real)?;
    let script = format!(
        r#"#!/bin/sh
if [ "$2" = {flag} ] && [ ! -e '{}' ]; then
 touch '{}'
 for fd in /proc/$PPID/fd/*; do
  [ "$fd" -ef "$1" ] && touch "$1/held-directory"
  [ "$fd" -ef "$1/owner.lock" ] && touch "$1/held-lock"
 done
 mv '{}' '{}'
 mv '{}' '{}'
 if [ "$2" = --background ]; then
  '{}' "$@"
  status=$?
  touch '{}'
  exit $status
 fi
fi
exec '{}' "$@"
"#,
        swapped.display(),
        swapped.display(),
        profile.display(),
        moved.display(),
        parked.display(),
        profile.display(),
        real.display(),
        sync.root.join("launch-ended").display(),
        real.display(),
    );
    fs::write(&program, script)?;
    fs::set_permissions(&program, Permissions::from_mode(0o755))?;
    Ok((moved, real))
}

#[cfg(target_os = "linux")]
fn assert_held(moved: &Path) {
    // Without a live descriptor, unlinking the old lock can recycle its inode.
    assert!(
        moved.join("held-directory").exists(),
        "released the profile"
    );
    assert!(moved.join("held-lock").exists(), "released the owner lock");
}

fn kernel_mode(command: &mut Process, mode: &str) {
    match mode {
        "old" => {
            command.env("SYNC_LAB_OLD_KERNEL", "1");
        }
        "no-open" => {
            command.env("SYNC_LAB_NO_PIDFD_OPEN", "1");
        }
        _ => {}
    }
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
    for mode in ["current", "old", "no-open"] {
        let sync = installed(Library::new(15))?;
        sync.start()?;
        let service = sync.services()?[0];
        // SAFETY: kill takes no pointers, and the process belongs to this test.
        unsafe { libc::kill(service, libc::SIGSTOP) };
        let mut stop = sync.command("putio-sync");
        kernel_mode(&mut stop, mode);
        let stop = stop.env("SYNC_LAB_PATIENCE", "2").arg("stop").spawn()?;
        assert_eq!(answer(stop)?, done(STOPPED), "{mode}");
        sync.settles("the frozen service stays", 0)?;
        assert_eq!(sync.cli(&["status"])?, off(OFF), "{mode}");
        sync.start()?;
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn an_older_service_ends_through_the_older_kernel_path() -> io::Result<()> {
    for mode in ["current", "old", "no-open"] {
        let sync = installed(Library::new(28))?;
        sync.start()?;
        sync.kill()?;
        let other = other_version(&sync, "1")?;
        let mut stop = sync.command("putio-sync");
        kernel_mode(&mut stop, mode);
        let stop = stop.arg("stop").spawn()?;
        assert_eq!(answer(stop)?, done(STOPPED), "{mode}");
        assert_eq!(answer(other)?.code, None, "{mode}");
        assert_eq!(sync.cli(&["status"])?, off(OFF), "{mode}");
        let lock = fs::read(sync.profile().join("owner.lock"))?;
        assert_eq!(lock.len(), 33, "the pending Stop mark stays: {mode}");
        assert_eq!(&lock[32..], [0], "{mode}");
        // A stopped owner starts off after a restart until Start clears the mark.
        assert_eq!(background(&sync, &sync.profile())?, Some(0), "{mode}");
        assert_eq!(sync.cli(&["status"])?, off(OFF), "{mode}");
        sync.start()?;
        assert_eq!(
            fs::read(sync.profile().join("owner.lock"))?.len(),
            32,
            "{mode}"
        );
        sync.stop()?;
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn start_replaces_an_older_service_through_the_older_kernel_path() -> io::Result<()> {
    for mode in ["current", "old", "no-open"] {
        let sync = installed(Library::new(29))?;
        sync.start()?;
        sync.kill()?;
        let other = other_version(&sync, "1")?;
        let mut start = sync.command("putio-sync");
        kernel_mode(&mut start, mode);
        let start = start.arg("start").spawn()?;
        let started = answer(start)?;
        assert_eq!(
            (started.code, &*started.err),
            (Some(0), ""),
            "{mode}: {started:?}"
        );
        assert_eq!(answer(other)?.code, None, "{mode}");
        assert_eq!(sync.cli(&["status"])?.code, Some(0), "{mode}");
        assert_eq!(
            fs::read(sync.profile().join("owner.lock"))?.len(),
            32,
            "{mode}"
        );
        sync.stop()?;
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_kernel_without_pidfd_send_signal_refuses_to_end_a_service() -> io::Result<()> {
    let sync = installed(Library::new(33))?;
    sync.start()?;
    sync.kill()?;
    let mut other = other_version(&sync, "1")?;
    let stop = sync
        .command("putio-sync")
        .env("SYNC_LAB_NO_PIDFD_SIGNAL", "1")
        .arg("stop")
        .spawn()?;
    let stop = answer(stop)?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.err.contains("pidfd_send_signal"), "{stop:?}");
    assert!(stop.err.contains("5.1 or newer"), "{stop:?}");
    assert!(
        other.try_wait()?.is_none(),
        "the earlier service was signaled"
    );
    assert_eq!(
        fs::read(sync.profile().join("owner.lock"))?.len(),
        32,
        "the lock was marked without a safe kernel path"
    );
    let _ = other.kill();
    let _ = other.wait();
    Ok(())
}

#[test]
fn an_older_service_is_not_signaled_when_the_owner_lock_was_replaced() -> io::Result<()> {
    let sync = installed(Library::new(30))?;
    sync.start()?;
    sync.kill()?;
    let mut other = other_version(&sync, "1")?;
    let profile = sync.profile();
    let lock = profile.join("owner.lock");
    let moved = profile.join("old.lock");
    fs::rename(&lock, &moved)?;
    fs::copy(&moved, &lock)?;
    let original = fs::read(&lock)?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(
        other.try_wait()?.is_none(),
        "the earlier service was signaled"
    );
    assert_eq!(fs::read(&lock)?, original);
    assert_eq!(fs::read(&moved)?, original);
    let _ = other.kill();
    let _ = other.wait();
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn stop_does_not_mark_another_owners_lock_for_a_replacement_peer() -> io::Result<()> {
    if let Some(profile) = std::env::var_os("SYNC_LAB_OLD_PEER") {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        let profile = Path::new(&profile);
        let socket = profile.join(sync_client::SOCKET);
        let _ = fs::remove_file(&socket);
        let _lock = File::open(profile.join("owner.lock"))?;
        let listener = UnixListener::bind(&socket)?;
        let (mut stream, _) = listener.accept()?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        writeln!(stream, "[1,{{\"Err\":\"Restart the service.\"}}]")?;
        return wait("the replacement peer survived Stop", || Ok(false));
    }

    let sync = installed(Library::new(32))?;
    sync.start()?;
    let profile = sync.profile();
    let snapshot = call(&profile, Command::Snapshot)?;
    assert!(!snapshot.stopped);
    let socket = profile.join(sync_client::SOCKET);
    let real = socket.with_extension("real");
    fs::rename(&socket, &real)?;
    fs::copy(std::env::current_exe()?, sync.root.join("peer"))?;
    let mut peer = sync
        .command("peer")
        .env("SYNC_LAB_OLD_PEER", &profile)
        .args([
            "--exact",
            "stop_does_not_mark_another_owners_lock_for_a_replacement_peer",
        ])
        .spawn()?;
    wait("no replacement peer", || socket.try_exists())?;
    let original = fs::read(profile.join("owner.lock"))?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.err.contains("could not verify"), "{stop:?}");
    assert!(stop.err.contains("not signaled"), "{stop:?}");
    assert!(
        peer.try_wait()?.is_none(),
        "the replacement peer was signaled"
    );
    assert_eq!(
        fs::read(profile.join("owner.lock"))?,
        original,
        "another owner's lock was marked"
    );
    let _ = peer.kill();
    let _ = peer.wait();
    fs::rename(&real, &socket)?;
    assert!(!call(&profile, Command::Snapshot)?.stopped);
    sync.stop()
}

#[test]
#[cfg(target_os = "linux")]
fn mark_stop_refuses_a_missing_or_invalid_peer() -> io::Result<()> {
    let sync = installed(Library::new(34))?;
    sync.start()?;
    let profile = sync.profile();
    let original = fs::read(profile.join("owner.lock"))?;
    let profile_text = profile.to_string_lossy().into_owned();
    let mark = |envs: &[(&str, String)]| -> io::Result<Answer> {
        let mut command = sync.command("sync-daemon");
        command.args([profile_text.as_str(), "--mark-stopped"]);
        for (name, value) in envs {
            command.env(name, value);
        }
        answer(command.spawn()?)
    };
    let missing = mark(&[])?;
    assert_eq!(missing.code, Some(1), "{missing:?}");
    assert_eq!(fs::read(profile.join("owner.lock"))?, original);
    let profile_meta = fs::metadata(&profile)?;
    let lock_meta = fs::metadata(profile.join("owner.lock"))?;
    #[allow(unused_mut)]
    let mut expected = vec![
        ("SYNC_MARK_PEER_PID", "1".to_string()),
        ("SYNC_MARK_PEER_START", "0".to_string()),
        ("SYNC_MARK_PROFILE_DEV", profile_meta.dev().to_string()),
        ("SYNC_MARK_PROFILE_INO", profile_meta.ino().to_string()),
        ("SYNC_MARK_LOCK_DEV", lock_meta.dev().to_string()),
        ("SYNC_MARK_LOCK_INO", lock_meta.ino().to_string()),
    ];
    #[cfg(target_os = "macos")]
    expected.push(("SYNC_MARK_PEER_TOKEN", "0,0,0,0,0,1,0,0".to_string()));
    let invalid = mark(&expected)?;
    assert_eq!(invalid.code, Some(1), "{invalid:?}");
    assert_eq!(fs::read(profile.join("owner.lock"))?, original);
    assert!(!call(&profile, Command::Snapshot)?.stopped);
    sync.stop()
}

#[test]
fn a_refused_retry_sends_no_end_to_the_connected_replacement() -> io::Result<()> {
    let sync = installed(Library::new(410))?;
    sync.start()?;
    let profile = sync.profile();
    let replacement = sync.services()?;
    let result = sync_client::call_or_end(
        &profile,
        Command::End,
        |_, _| false,
        |_| Err::<(), _>(io::Error::other("profile changed before retry")),
        |_, ()| unreachable!(),
        |_, (), _| unreachable!(),
    );
    assert!(result.is_err_and(|e| e.to_string() == "profile changed before retry"));
    assert!(!call(&profile, Command::Snapshot)?.stopped);
    assert_eq!(sync.services()?, replacement);
    sync.stop()
}

#[test]
#[cfg(target_os = "linux")]
fn ownership_verification_refuses_a_fifo_in_place_of_the_profile() -> io::Result<()> {
    let sync = installed(Library::new(410))?;
    sync.start()?;
    let profile = sync.profile();
    let folder = profile.metadata()?;
    let lock = profile.join("owner.lock").metadata()?;
    let pid = sync.services()?[0];
    let moved = profile.with_extension("original");
    fs::rename(&profile, &moved)?;
    assert!(Process::new("mkfifo").arg(&profile).status()?.success());
    let mut helper = sync
        .command("sync-daemon")
        .arg(&profile)
        .arg("--verify-owner")
        .env("SYNC_MARK_PEER_PID", pid.to_string())
        .env("SYNC_MARK_PROFILE_DEV", folder.dev().to_string())
        .env("SYNC_MARK_PROFILE_INO", folder.ino().to_string())
        .env("SYNC_MARK_LOCK_DEV", lock.dev().to_string())
        .env("SYNC_MARK_LOCK_INO", lock.ino().to_string())
        .spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while helper.try_wait()?.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let blocked = helper.try_wait()?.is_none();
    if blocked {
        helper.kill()?;
    }
    let reply = answer(helper)?;
    fs::remove_file(&profile)?;
    fs::rename(&moved, &profile)?;
    assert!(!blocked, "ownership verification blocked on the FIFO");
    assert_eq!(reply.code, Some(1), "{reply:?}");
    assert!(reply.err.contains("Nothing was signaled"), "{reply:?}");
    assert_eq!(sync.services()?, [pid]);
    sync.stop()
}

fn mark_helper(sync: &Installed, other: &Child) -> io::Result<Child> {
    let profile = sync.profile();
    let pid = i32::try_from(other.id()).map_err(io::Error::other)?;
    let mut command = sync.command("sync-daemon");
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let (_, fields) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
        let start = fields
            .split_whitespace()
            .nth(19)
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        command.env("SYNC_MARK_PEER_START", start.to_string());
    }
    #[cfg(target_os = "macos")]
    sync_client::call_or_end(
        &profile,
        Command::Snapshot,
        |_, _| false,
        |peer| {
            assert_eq!(peer.pid, pid);
            command.env(
                "SYNC_MARK_PEER_TOKEN",
                peer.token.map(|n| n.to_string()).join(","),
            );
            Ok(())
        },
        |_, ()| unreachable!(),
        |_, (), _| unreachable!(),
    )?;
    let profile_meta = fs::metadata(&profile)?;
    let lock_meta = fs::metadata(profile.join("owner.lock"))?;
    command
        .arg(&profile)
        .arg("--mark-stopped")
        .stdin(std::process::Stdio::piped())
        .env("SYNC_MARK_PEER_PID", pid.to_string())
        .env("SYNC_MARK_PROFILE_DEV", profile_meta.dev().to_string())
        .env("SYNC_MARK_PROFILE_INO", profile_meta.ino().to_string())
        .env("SYNC_MARK_LOCK_DEV", lock_meta.dev().to_string())
        .env("SYNC_MARK_LOCK_INO", lock_meta.ino().to_string())
        .spawn()
}

#[test]
#[cfg(target_os = "macos")]
fn stop_waits_for_the_verified_owner_to_exit_after_go() -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    let sync = installed(Library::new(410))?;
    sync.start()?;
    sync.kill()?;
    let mut other = other_version(&sync, "9999")?;
    let mut helper = mark_helper(&sync, &other)?;
    let stdout = helper.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    assert_eq!(line, "ready\n");
    // Force the gap between closing owner.lock and NOTE_EXIT. Acquiring the
    // released lock alone must not let the helper skip the exit notification.
    fs::write(sync.profile().join("release-before-exit"), [])?;
    assert!(call(&sync.profile(), Command::Snapshot).is_err());
    assert!(sync.profile().join("released").try_exists()?);
    helper.stdin.take().unwrap().write_all(b"go\n")?;
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        assert!(helper.try_wait()?.is_none(), "marked Stop before exit");
        thread::sleep(Duration::from_millis(10));
    }
    let lock = sync.profile().join("owner.lock");
    assert_eq!(lock.metadata()?.len(), 32);
    other.kill()?;
    other.wait()?;
    wait("the helper missed the owner's exit", || {
        Ok(helper.try_wait()?.is_some())
    })?;
    assert!(helper.wait()?.success());
    line.clear();
    reader.read_line(&mut line)?;
    assert_eq!(line, "done\n");
    assert_eq!(lock.metadata()?.len(), 33);
    Ok(())
}

#[test]
fn a_replacement_owner_is_not_marked_after_the_old_service_ends() -> io::Result<()> {
    let sync = installed(Library::new(41))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    #[cfg(target_os = "macos")]
    let mut other = other_version(&sync, "9999")?;
    #[cfg(target_os = "linux")]
    let mut other = other_version(&sync, "1")?;
    let mut helper = mark_helper(&sync, &other)?;
    let mut input = helper.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let stdout = helper.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let (line_tx, line_rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let mut line = String::new();
        let read = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = line_tx.send(read);
    });
    let ready = line_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| io::Error::other("the mark helper did not verify"))??;
    assert_eq!(ready.trim(), "ready");
    // Stop the helper after verification; let the old owner end and a new one own
    // the profile before the helper can mark it.
    // SAFETY: kill takes no pointers, and the process belongs to this test.
    assert_eq!(unsafe { libc::kill(helper.id() as i32, libc::SIGSTOP) }, 0);
    let _ = other.kill();
    let _ = other.wait();
    let started = sync.cli(&["start"])?;
    assert_eq!(started.code, Some(0), "{started:?}");
    let helper_pid = i32::try_from(helper.id()).map_err(io::Error::other)?;
    let services = || -> io::Result<Vec<i32>> {
        Ok(sync
            .services()?
            .into_iter()
            .filter(|&id| id != helper_pid)
            .collect())
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while services()?.len() != 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let service = services()?;
    assert_eq!(service.len(), 1);
    let lock = profile.join("owner.lock");
    let original = fs::read(&lock)?;
    assert_eq!(original.len(), 32);
    input.write_all(b"go\n")?;
    input.flush()?;
    drop(input);
    // SAFETY: the helper is still stopped and belongs to this test.
    assert_eq!(unsafe { libc::kill(helper.id() as i32, libc::SIGCONT) }, 0);
    let status = helper.wait()?;
    let _ = reader.join();
    let mut error = String::new();
    if let Some(mut stderr) = helper.stderr.take() {
        let _ = stderr.read_to_string(&mut error);
    }
    assert_eq!(status.code(), Some(1), "{error}");
    assert!(error.contains("No Stop was saved"), "{error}");
    assert_eq!(
        fs::read(&lock)?,
        original,
        "the replacement owner was marked"
    );
    assert_eq!(services()?, service, "the replacement owner was signaled");
    assert!(!call(&profile, Command::Snapshot)?.stopped);
    sync.stop()
}

#[test]
#[cfg(target_os = "linux")]
fn a_mark_helper_waits_for_the_signal_acknowledgment() -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    let sync = installed(Library::new(51))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let mut other = other_version(&sync, "1")?;
    let pid = i32::try_from(other.id()).map_err(io::Error::other)?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
    let start = fields
        .split_whitespace()
        .nth(19)
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    let profile_meta = fs::metadata(&profile)?;
    let lock_meta = fs::metadata(profile.join("owner.lock"))?;
    let mut command = sync.command("sync-daemon");
    command.args([profile.to_string_lossy().as_ref(), "--mark-stopped"]);
    command
        .stdin(std::process::Stdio::piped())
        .env("SYNC_MARK_PEER_PID", pid.to_string())
        .env("SYNC_MARK_PEER_START", start.to_string())
        .env("SYNC_MARK_PROFILE_DEV", profile_meta.dev().to_string())
        .env("SYNC_MARK_PROFILE_INO", profile_meta.ino().to_string())
        .env("SYNC_MARK_LOCK_DEV", lock_meta.dev().to_string())
        .env("SYNC_MARK_LOCK_INO", lock_meta.ino().to_string());
    let mut helper = command.spawn()?;
    let stdout = helper.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    assert_eq!(line, "ready\n");
    let _ = other.kill();
    let _ = other.wait();
    drop(helper.stdin.take());
    let status = helper.wait()?;
    let mut rest = String::new();
    reader.read_to_string(&mut rest)?;
    assert_eq!(status.code(), Some(0), "{rest}");
    assert!(rest.is_empty(), "the helper reported {rest:?}");
    assert_eq!(
        fs::metadata(profile.join("owner.lock"))?.len(),
        32,
        "the helper marked Stop without the acknowledgment"
    );
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_failed_signal_leaves_no_stop_marker() -> io::Result<()> {
    let sync = installed(Library::new(46))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let original = fs::read(profile.join("owner.lock"))?;
    let mut other = other_version(&sync, "1")?;
    let mut stop = sync.command("putio-sync");
    stop.env("SYNC_LAB_SIGNAL_FAILURE", "1").arg("stop");
    let began = Instant::now();
    let stop = answer(stop.spawn()?)?;
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "Stop waited after the signal failed"
    );
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.err.contains("could not signal"), "{stop:?}");
    assert!(stop.err.contains("signal was refused"), "{stop:?}");
    assert!(other.try_wait()?.is_none(), "the old service was signaled");
    assert!(sync.services()?.is_empty(), "the mark helper stayed behind");
    assert_eq!(fs::read(profile.join("owner.lock"))?, original);
    let _ = other.kill();
    let _ = other.wait();
    assert_eq!(fs::read(profile.join("owner.lock"))?, original);
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_signal_that_finds_the_service_gone_still_ends_it() -> io::Result<()> {
    let sync = installed(Library::new(47))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let other = other_version(&sync, "1")?;
    let mut stop = sync.command("putio-sync");
    stop.env("SYNC_LAB_SIGNAL_GONE", "1").arg("stop");
    let stop = answer(stop.spawn()?)?;
    assert_eq!(stop, done(STOPPED));
    assert_eq!(answer(other)?.code, None, "the old service stayed running");
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    let lock = fs::read(profile.join("owner.lock"))?;
    assert_eq!(lock.len(), 33, "the pending Stop mark stays");
    assert_eq!(&lock[32..], [0]);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_stop_after_the_old_service_is_not_saved_in_a_replacement_profile() -> io::Result<()> {
    let sync = installed(Library::new(48))?;
    let profile = sync.profile();
    let parked = park_profile(&sync, false)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(!saved_stopped(&parked)?);
    sync.start()?;
    sync.kill()?;
    let other = other_version(&sync, "1")?;
    let (moved, _) = swap_profile_on_daemon(&sync, "--set-stopped", &parked)?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert_held(&moved);
    assert_eq!(
        answer(other)?.code,
        None,
        "the old service was not signaled"
    );
    assert_eq!(fs::read(profile.join("owner.lock"))?, parked_lock);
    assert!(
        !saved_stopped(&profile)?,
        "the replacement profile was stopped"
    );
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 33);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_start_after_the_old_service_does_not_start_a_replacement_profile() -> io::Result<()> {
    let sync = installed(Library::new(49))?;
    let profile = sync.profile();
    let parked = park_profile(&sync, true)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(saved_stopped(&parked)?);
    sync.start()?;
    sync.kill()?;
    let other = other_version(&sync, "1")?;
    let (moved, _) = swap_profile_on_daemon(&sync, "--clear-stopped", &parked)?;
    let start = sync.cli(&["start"])?;
    assert_eq!(start.code, Some(1), "{start:?}");
    assert_held(&moved);
    assert_eq!(
        answer(other)?.code,
        None,
        "the old service was not signaled"
    );
    assert_eq!(fs::read(profile.join("owner.lock"))?, parked_lock);
    assert!(
        saved_stopped(&profile)?,
        "the replacement profile was started"
    );
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 33);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_start_after_clearing_stop_does_not_launch_a_replacement_profile() -> io::Result<()> {
    let sync = installed(Library::new(52))?;
    let profile = sync.profile();
    let parked = park_profile(&sync, true)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(saved_stopped(&parked)?);
    sync.start()?;
    sync.kill()?;
    let other = other_version(&sync, "1")?;
    let (moved, _) = swap_profile_on_daemon(&sync, "--background", &parked)?;
    let start = sync.cli(&["start"])?;
    assert_eq!(start.code, Some(1), "{start:?}");
    // Start may detect the missing profile between the wrapper's two renames.
    // Check the replacement only after the launched daemon has refused it.
    wait("the background launch did not end", || {
        sync.root.join("launch-ended").try_exists()
    })?;
    assert_eq!(
        answer(other)?.code,
        None,
        "the old service was not signaled"
    );
    assert_eq!(fs::read(profile.join("owner.lock"))?, parked_lock);
    assert!(saved_stopped(&profile)?);
    assert_eq!(fs::read(moved.join("owner.lock"))?.len(), 32);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_v24_stop_verification_stays_with_the_pinned_profile() -> io::Result<()> {
    let sync = installed(Library::new(50))?;
    let profile = sync.profile();
    let parked = park_profile(&sync, true)?;
    let parked_lock = fs::read(parked.join("owner.lock"))?;
    assert!(saved_stopped(&parked)?);
    sync.start()?;
    sync.kill()?;
    let other = other_version(&sync, "24-unsaved")?;
    let (moved, _) = swap_profile_on_daemon(&sync, "--is-stopped", &parked)?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert_held(&moved);
    assert_eq!(answer(other)?.code, Some(0));
    assert_eq!(fs::read(profile.join("owner.lock"))?, parked_lock);
    assert!(saved_stopped(&profile)?);
    assert!(!saved_stopped(&moved)?);
    assert!(sync.services()?.is_empty());
    Ok(())
}

#[test]
fn a_service_is_not_signaled_when_the_profile_moves_during_the_exchange() -> io::Result<()> {
    if let Some(profile) = std::env::var_os("SYNC_LAB_MOVING_PEER") {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        let profile = Path::new(&profile);
        let moved = profile.with_extension("away");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(profile.join("owner.lock"))?;
        lock.lock()?;
        let socket = profile.join(sync_client::SOCKET);
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;
        let (mut stream, _) = listener.accept()?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        fs::write(profile.with_extension("got"), b"")?;
        wait("the profile did not move", || {
            Ok(!profile.is_dir() && moved.is_dir())
        })?;
        writeln!(stream, "[1,{{\"Err\":\"Restart the service.\"}}]")?;
        stream.flush()?;
        return wait("the earlier service survived Stop", || Ok(false));
    }

    let sync = installed(Library::new(35))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let moved = profile.with_extension("away");
    let got = profile.with_extension("got");
    let socket = profile.join(sync_client::SOCKET);
    let _ = fs::remove_file(&socket);
    fs::copy(std::env::current_exe()?, sync.root.join("peer"))?;
    let mut peer = sync
        .command("peer")
        .env("SYNC_LAB_MOVING_PEER", &profile)
        .args([
            "--exact",
            "a_service_is_not_signaled_when_the_profile_moves_during_the_exchange",
        ])
        .spawn()?;
    wait("no earlier service", || socket.try_exists())?;
    let stop = sync.command("putio-sync").arg("stop").spawn()?;
    wait("the Stop request did not arrive", || got.try_exists())?;
    fs::rename(&profile, &moved)?;
    let stop = answer(stop)?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.err.contains("Nothing was signaled"), "{stop:?}");
    assert!(
        peer.try_wait()?.is_none(),
        "the earlier service was signaled after its profile moved"
    );
    assert_eq!(
        fs::read(moved.join("owner.lock"))?.len(),
        32,
        "the moved profile was marked without being signaled"
    );
    let _ = peer.kill();
    let _ = peer.wait();
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn stop_never_asks_the_named_login_service_to_end() -> io::Result<()> {
    for (version, patience) in [("1", None), ("silent", Some("2"))] {
        let sync = installed(Library::new(31))?;
        sync.start()?;
        sync.kill()?;
        let profile = sync.profile();
        let socket = profile.join(sync_client::SOCKET);
        let _ = fs::remove_file(&socket);
        let other = sync
            .command("putio-sync")
            .args(["other-version", profile.to_string_lossy().as_ref(), version])
            .spawn()?;
        wait("no other version", || Ok(socket.exists()))?;
        let unit = sync.home.path().join(format!(
            ".config/systemd/user/{}.service",
            sync_lab::installed::LABEL
        ));
        fs::create_dir_all(unit.parent().ok_or(io::ErrorKind::NotFound)?)?;
        fs::write(&unit, "an earlier unit")?;
        let tools = sync.root.join("tools");
        fs::create_dir_all(&tools)?;
        let calls = sync.home.path().join("calls");
        let systemctl = tools.join("systemctl");
        fs::write(
            &systemctl,
            format!("#!/bin/sh\necho \"$2\" >> '{}'\nexit 0\n", calls.display()),
        )?;
        fs::set_permissions(&systemctl, Permissions::from_mode(0o755))?;
        let mut stop = sync.command("putio-sync");
        stop.env("PATH", format!("{}:/usr/bin:/bin", tools.display()));
        if let Some(seconds) = patience {
            stop.env("SYNC_LAB_PATIENCE", seconds);
        }
        let stop = answer(stop.arg("stop").spawn()?)?;
        let _ = answer(other);
        assert_eq!(stop, done(STOPPED));
        assert!(
            !calls.try_exists()?,
            "stop asked the named login service to end"
        );
        assert_eq!(fs::read_to_string(unit)?, "an earlier unit");
    }
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn a_running_reply_to_stop_only_ends_the_same_service() -> io::Result<()> {
    // Use a child for the peer: a correct client will signal it in the first case.
    if let Some(profile) = std::env::var_os("SYNC_LAB_RUNNING_REPLY") {
        let profile = Path::new(&profile);
        let socket = profile.join(sync_client::SOCKET);
        let real = socket.with_extension("real");
        let snapshot: Snapshot = serde_json::from_slice(&fs::read(profile.join("reply"))?)?;
        let lock = File::open(profile.join("owner.lock"))?;
        if !real.try_exists()? {
            lock.lock()?;
        }
        let listener = std::os::unix::net::UnixListener::bind(&socket)?;
        let (command, response) = sync_client::request(listener.accept()?.0)?;
        assert!(matches!(command, Command::End));
        if real.try_exists()? {
            // A new owner answers before the client can check who is still running.
            fs::rename(real, socket)?;
            return response.reply(Ok(snapshot));
        }
        response.reply(Ok(snapshot.clone()))?;
        let (command, response) = sync_client::request(listener.accept()?.0)?;
        assert!(matches!(command, Command::Snapshot));
        response.reply(Ok(snapshot))?;
        return wait("the earlier service survived Stop", || Ok(false));
    }

    for replaced in [false, true] {
        let sync = installed(Library::new(22))?;
        sync.start()?;
        let profile = sync.profile();
        let snapshot = call(&profile, Command::Snapshot)?;
        assert!(!snapshot.stopped);
        fs::write(profile.join("reply"), serde_json::to_vec(&snapshot)?)?;
        let socket = profile.join(sync_client::SOCKET);
        if replaced {
            fs::rename(&socket, socket.with_extension("real"))?;
        } else {
            sync.kill()?;
            fs::remove_file(&socket)?;
        }
        fs::copy(std::env::current_exe()?, sync.root.join("peer"))?;
        let peer = sync
            .command("peer")
            .env("SYNC_LAB_RUNNING_REPLY", &profile)
            .args([
                "--exact",
                "a_running_reply_to_stop_only_ends_the_same_service",
            ])
            .spawn()?;
        wait("no service", || socket.try_exists())?;
        let stop = sync.cli(&["stop"])?;
        if replaced {
            assert_eq!(stop.code, Some(1), "{stop:?}");
            assert!(stop.err.contains("Sync did not confirm Stop."), "{stop:?}");
            assert_eq!(answer(peer)?.code, Some(0));
            assert!(!call(&profile, Command::Snapshot)?.stopped);
            sync.stop()?;
        } else {
            assert_eq!(stop, done(STOPPED));
            assert_eq!(answer(peer)?.code, None);
            assert_eq!(sync.cli(&["status"])?, off(OFF));
        }
    }
    Ok(())
}

#[test]
fn stop_and_start_end_a_v24_service_through_its_protocol() -> io::Result<()> {
    for command in ["stop", "start"] {
        let sync = installed(Library::new(36))?;
        sync.start()?;
        sync.kill()?;
        let other = other_version(&sync, "24")?;
        let ended = sync.cli(&[command])?;
        assert_eq!(
            (ended.code, &*ended.err),
            (Some(0), ""),
            "{command}: {ended:?}"
        );
        assert_eq!(answer(other)?.code, Some(0), "{command}: no signal");
        assert_eq!(
            fs::read(sync.profile().join("owner.lock"))?.len(),
            32,
            "{command}: a saved Stop needs no marker"
        );
        if command == "start" {
            assert_eq!(sync.cli(&["status"])?.code, Some(0));
            sync.settles("not one service", 1)?;
            sync.stop()?;
        } else {
            assert_eq!(sync.cli(&["status"])?, off(OFF));
            sync.settles("the service stays", 0)?;
        }
    }
    Ok(())
}

#[test]
fn a_v24_service_that_does_not_save_stop_is_not_trusted() -> io::Result<()> {
    let sync = installed(Library::new(37))?;
    sync.start()?;
    sync.kill()?;
    let other = other_version(&sync, "24-unsaved")?;
    let original = fs::read(sync.profile().join("owner.lock"))?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.err.contains("did not save Stop"), "{stop:?}");
    assert!(stop.err.contains("Transfers may continue"), "{stop:?}");
    assert_eq!(answer(other)?.code, Some(0));
    assert_eq!(fs::read(sync.profile().join("owner.lock"))?, original);
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    Ok(())
}

#[test]
fn a_v24_refusal_follows_the_platform_rule() -> io::Result<()> {
    for mode in ["24-refuse", "24-stay"] {
        let sync = installed(Library::new(38))?;
        sync.start()?;
        sync.kill()?;
        #[allow(unused_mut)]
        let mut other = other_version(&sync, mode)?;
        #[cfg(target_os = "macos")]
        let original = fs::read(sync.profile().join("owner.lock"))?;
        let mut stop = sync.command("putio-sync");
        stop.env("SYNC_LAB_PATIENCE", "2").arg("stop");
        let stop = answer(stop.spawn()?)?;
        #[cfg(target_os = "linux")]
        {
            assert_eq!(stop, done(STOPPED), "{mode}");
            assert_eq!(answer(other)?.code, None, "{mode}: Linux signal fallback");
            assert_eq!(
                fs::read(sync.profile().join("owner.lock"))?.len(),
                33,
                "{mode}"
            );
            assert_eq!(sync.cli(&["status"])?, off(OFF), "{mode}");
            sync.start()?;
            sync.stop()?;
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(stop.code, Some(1), "{mode}: {stop:?}");
            assert!(
                stop.err.contains("Transfers may continue"),
                "{mode}: {stop:?}"
            );
            assert!(stop.err.contains("Activity Monitor"), "{mode}: {stop:?}");
            assert!(
                other.try_wait()?.is_none(),
                "{mode}: the old service was signaled"
            );
            assert_eq!(fs::read(sync.profile().join("owner.lock"))?, original);
            let _ = other.kill();
            let _ = other.wait();
        }
    }
    Ok(())
}

#[test]
fn a_v24_service_is_not_ended_through_a_replacement_peer() -> io::Result<()> {
    if let Some(profile) = std::env::var_os("SYNC_LAB_REPLACEMENT_PEER") {
        use std::os::unix::net::UnixListener;
        let profile = Path::new(&profile);
        let socket = profile.join(sync_client::SOCKET);
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        fs::write(profile.join("peer-ready"), b"")?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut buf = [0_u8; 512];
                    if let Ok(count @ 1..) = stream.read(&mut buf) {
                        fs::write(profile.join("peer-got"), &buf[..count])?;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() > deadline {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
    let sync = installed(Library::new(39))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    #[cfg(target_os = "macos")]
    let original = fs::read(profile.join("owner.lock"))?;
    let unlinked = sync.root.join("yield-unlinked");
    let go = sync.root.join("yield-go");
    let ready = profile.join("peer-ready");
    let got = profile.join("peer-got");
    #[allow(unused_mut)]
    let mut other = sync
        .command("putio-sync")
        .args([
            "other-version",
            profile.to_string_lossy().as_ref(),
            "24-yield",
        ])
        .env("SYNC_LAB_YIELD_UNLINKED", &unlinked)
        .env("SYNC_LAB_YIELD_GO", &go)
        .spawn()?;
    wait("no v24 peer", || {
        profile.join(sync_client::SOCKET).try_exists()
    })?;
    let stop = sync
        .command("putio-sync")
        .env("SYNC_LAB_PATIENCE", "2")
        .arg("stop")
        .spawn()?;
    wait("the v24 peer did not yield its socket", || {
        unlinked.try_exists()
    })?;
    fs::copy(std::env::current_exe()?, sync.root.join("peer"))?;
    let mut replacement = sync
        .command("peer")
        .env("SYNC_LAB_REPLACEMENT_PEER", &profile)
        .args([
            "--exact",
            "a_v24_service_is_not_ended_through_a_replacement_peer",
        ])
        .spawn()?;
    wait("no replacement peer", || ready.try_exists())?;
    fs::write(&go, b"")?;
    let stop = answer(stop)?;
    assert!(
        !got.try_exists()?,
        "the replacement peer received {:?}",
        fs::read(&got).unwrap_or_default()
    );
    #[cfg(target_os = "linux")]
    {
        assert_eq!(stop, done(STOPPED));
        assert_eq!(answer(other)?.code, None);
        assert_eq!(fs::read(profile.join("owner.lock"))?.len(), 33);
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(stop.code, Some(1), "{stop:?}");
        assert!(stop.err.contains("Transfers may continue"), "{stop:?}");
        assert!(
            other.try_wait()?.is_none(),
            "the original old service was signaled"
        );
        assert_eq!(fs::read(profile.join("owner.lock"))?, original);
        let _ = other.kill();
        let _ = other.wait();
    }
    let _ = replacement.kill();
    let _ = replacement.wait();
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn a_frozen_older_service_without_claim_is_left_alone() -> io::Result<()> {
    let sync = installed(Library::new(44))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let socket = profile.join(sync_client::SOCKET);
    let _ = fs::remove_file(&socket);
    let mut other = sync
        .command("putio-sync")
        .args([
            "other-version",
            profile.to_string_lossy().as_ref(),
            "silent",
        ])
        .spawn()?;
    wait("no silent service", || socket.try_exists())?;
    let original = fs::read(profile.join("owner.lock"))?;
    let stop = sync
        .command("putio-sync")
        .env("SYNC_LAB_PATIENCE", "2")
        .arg("stop")
        .spawn()?;
    let stop = answer(stop)?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.err.contains("Transfers may continue"), "{stop:?}");
    assert!(stop.err.contains("Activity Monitor"), "{stop:?}");
    assert!(
        other.try_wait()?.is_none(),
        "the frozen service was signaled"
    );
    assert_eq!(fs::read(profile.join("owner.lock"))?, original);
    let _ = other.kill();
    let _ = other.wait();
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn a_macos_service_locks_its_claim_for_its_lifetime() -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let sync = installed(Library::new(43))?;
    sync.start()?;
    let service = sync.services()?[0];
    let profile = sync.profile();
    let locked_by = |path: &Path| -> io::Result<(i16, i32)> {
        let file = File::open(path)?;
        let mut lock = libc::flock {
            l_start: 0,
            l_len: 0,
            l_pid: 0,
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
        };
        // SAFETY: the file is open and lock is a writable flock value.
        let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
        assert_eq!(result, 0);
        Ok((lock.l_type, lock.l_pid))
    };
    let claim = profile.join("owner.claim");
    assert_eq!(
        locked_by(&claim)?,
        (libc::F_WRLCK as libc::c_short, service)
    );
    assert_eq!(sync.cli(&["status"])?.code, Some(0));
    assert_eq!(sync.cli(&["start"])?.code, Some(0));
    assert_eq!(
        locked_by(&claim)?,
        (libc::F_WRLCK as libc::c_short, service),
        "a request closed the claim descriptor"
    );
    sync.stop()?;
    Ok(())
}

#[test]
#[ignore = "needs SYNC_LAB_PREVIOUS_DAEMON, the earlier daemon build"]
#[cfg(target_os = "linux")]
fn a_previous_daemon_ends_through_a_version_24_end() -> io::Result<()> {
    let Some(previous) = std::env::var_os("SYNC_LAB_PREVIOUS_DAEMON") else {
        return Ok(());
    };
    let previous = Path::new(&previous);
    for command in ["stop", "start"] {
        let sync = installed(Library::new(40))?;
        sync.start()?;
        sync.kill()?;
        let programs = [("sync-daemon", "lab-daemon"), ("putio-sync", "lab-cli")];
        for (name, binary) in programs {
            let installed = sync.root.join(name);
            fs::rename(&installed, installed.with_extension("current"))?;
            fs::copy(previous.with_file_name(binary), &installed)?;
        }
        let started = sync.cli(&["start"])?;
        assert_eq!(
            (started.code, &*started.err),
            (Some(0), ""),
            "{command}: {started:?}"
        );
        sync.settles("the previous service did not start", 1)?;
        for (name, _) in programs {
            let installed = sync.root.join(name);
            fs::rename(installed.with_extension("current"), &installed)?;
        }
        let ended = sync.cli(&[command])?;
        assert_eq!(
            (ended.code, &*ended.err),
            (Some(0), ""),
            "{command}: {ended:?}"
        );
        assert_eq!(
            fs::read(sync.profile().join("owner.lock"))?.len(),
            32,
            "{command}: a saved Stop needs no marker"
        );
        if command == "start" {
            assert_eq!(sync.cli(&["status"])?.code, Some(0), "{command}");
            sync.settles("not one service", 1)?;
            sync.stop()?;
        } else {
            assert_eq!(sync.cli(&["status"])?, off(OFF), "{command}");
            sync.settles("the previous service stayed", 0)?;
        }
    }
    Ok(())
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

fn background(sync: &Installed, profile: &Path) -> io::Result<Option<i32>> {
    let mut service = sync.command("sync-daemon");
    let mut service = service.arg(profile).arg("--background").spawn()?;
    wait("background service stayed", || {
        Ok(service.try_wait()?.is_some())
    })?;
    Ok(answer(service)?.code)
}

fn sql(profile: &Path, text: &str) -> io::Result<()> {
    let db = rusqlite::Connection::open(profile.join("runtime.sqlite"));
    db.and_then(|db| db.execute_batch(text))
        .map_err(io::Error::other)
}

/// The files of a profile, to undo what a test did to them.
fn saved_files(profile: &Path) -> io::Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(profile)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push((entry.path(), fs::read(entry.path())?));
        }
    }
    Ok(files)
}

fn restore(profile: &Path, files: &[(std::path::PathBuf, Vec<u8>)]) -> io::Result<()> {
    for entry in fs::read_dir(profile)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    for (path, bytes) in files {
        fs::write(path, bytes)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// A login service starts the daemon again after each failure.
#[test]
fn a_cause_that_stays_ends_the_service_with_a_reason() -> io::Result<()> {
    let sync = installed(Library::new(17))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let folder = profile.display();
    let file = |name: &str| profile.join(name);
    let write = |name: &str, bytes: &[u8]| fs::write(file(name), bytes);
    let mode = |name: &str, mode| fs::set_permissions(file(name), Permissions::from_mode(mode));
    let instead = |name: &str| {
        let _ = fs::remove_file(file(name));
        fs::create_dir(file(name))
    };
    let damaged = format!("The saved state of Sync in \"{folder}\" is damaged.");
    let closed = |name: &str| {
        format!("Sync has no access to \"{folder}/{name}\". Run: chmod 600 \"{folder}/{name}\"")
    };
    let taken = |name: &str| format!("Another file has the name \"{name}\"");
    let newer = "A newer version of Sync saved this profile.".to_owned();
    type Break<'a> = &'a dyn Fn() -> io::Result<()>;
    let cases: [(&str, Break, String); 16] = [
        (
            "broken sync.db",
            &|| write("sync.db", b"x"),
            damaged.clone(),
        ),
        (
            "no text",
            &|| write("sync.db", &[0xff; 50]),
            damaged.clone(),
        ),
        (
            "broken journal",
            &|| write("runtime.sqlite", &[7; 5000]),
            damaged.clone(),
        ),
        (
            "no journal",
            &|| fs::remove_file(file("runtime.sqlite")),
            damaged.clone(),
        ),
        (
            "no table",
            &|| sql(&profile, "DROP TABLE deadlines"),
            damaged.clone(),
        ),
        (
            "other owner",
            &|| write("owner.lock", &[b'0'; 32]),
            damaged.clone(),
        ),
        (
            "long owner",
            &|| write("owner.lock", &[b'0'; 99]),
            damaged.clone(),
        ),
        (
            "closed lock",
            &|| mode("owner.lock", 0o000),
            closed("owner.lock"),
        ),
        (
            "closed sync.db",
            &|| mode("sync.db", 0o000),
            closed("sync.db"),
        ),
        (
            "closed sync.db beside a file of the user",
            &|| {
                write("a-note.txt", b"mine")?;
                mode("a-note.txt", 0o444)?;
                mode("sync.db", 0o000)
            },
            closed("sync.db"),
        ),
        (
            "closed journal beside a file of the user",
            &|| {
                write("a-note.txt", b"mine")?;
                mode("a-note.txt", 0o444)?;
                mode("runtime.sqlite", 0o000)
            },
            closed("runtime.sqlite"),
        ),
        (
            "read-only log",
            &|| mode("sync.log", 0o400),
            closed("sync.log"),
        ),
        ("taken log", &|| instead("sync.log"), taken("sync.log")),
        (
            "taken socket",
            &|| instead("owner.sock"),
            taken("owner.sock"),
        ),
        (
            "newer",
            &|| sql(&profile, "PRAGMA user_version=100"),
            newer.clone(),
        ),
        (
            "newer with other files",
            &|| {
                write("sync.db", b"another format")?;
                sql(&profile, "PRAGMA user_version=100")
            },
            newer,
        ),
    ];
    let files = saved_files(&profile)?;
    for (case, damage, wanted) in &cases {
        damage()?;
        assert_eq!(background(&sync, &profile)?, Some(0), "{case}");
        let status = sync.cli(&["status"])?;
        if *case != "taken socket" {
            same_reason(&sync, &status)?;
        }
        let start = sync.cli(&["start"])?;
        assert_eq!(start.code, Some(1), "{case}: {start:?}");
        for text in [start.err, format!("{}{}", status.out, status.err)] {
            // macOS has two names for this folder.
            let text = text.replace("/private/tmp/", "/tmp/");
            assert!(text.contains(wanted), "{case}: {text}");
            assert!(!text.contains("is stopped"), "{case}: {text}");
            let folders = |text: &str| text.matches(&*folder.to_string()).count().max(1);
            assert_eq!(folders(&text), folders(wanted), "{case}: {text}");
        }
        if *case != "taken socket" {
            assert_eq!(status.code, Some(3), "{case}: {status:?}");
            let end = "Then run \"putio-sync start\".\n";
            assert!(status.out.ends_with(end), "{case}: {status:?}");
        }
        restore(&profile, &files)?;
        sync.start()?;
        sync.kill()?;
        restore(&profile, &files)?;
    }
    for mode in [0o755, 0o500, 0o600, 0o000] {
        fs::set_permissions(&profile, Permissions::from_mode(mode))?;
        let code = background(&sync, &profile);
        fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
        assert_eq!(code?, Some(0), "{mode:o}");
    }
    Ok(())
}

/// `remove` and `stop` work without a service, so they meet the same causes themselves.
#[test]
fn a_command_for_a_stopped_sync_names_the_cause_once() -> io::Result<()> {
    let sync = installed(Library::new(24))?;
    sync.start()?;
    sync.stop()?;
    let profile = sync.profile();
    let folder = profile.display().to_string();
    let files = saved_files(&profile)?;
    let closed = format!("Run: chmod 600 \"{folder}/sync.db\"");
    let damage = || fs::write(profile.join("sync.db"), "x");
    let close = || fs::set_permissions(profile.join("sync.db"), Permissions::from_mode(0o000));
    let newer = || sql(&profile, "PRAGMA user_version=100");
    type Break<'a> = &'a dyn Fn() -> io::Result<()>;
    let cases: [(Break, &str, usize); 3] = [
        (&damage, "is damaged.", 1),
        (&close, &closed, 2),
        (&newer, "Update Sync.", 1),
    ];
    for (change, wanted, folders) in cases {
        change()?;
        let remove = sync.cli(&["remove", "films", "--yes"])?;
        assert_eq!(remove.code, Some(1), "{remove:?}");
        let text = remove.err.replace("/private/tmp/", "/tmp/");
        assert!(text.contains(wanted), "{text}");
        assert!(!text.contains("putio-sync start"), "{text}");
        assert_eq!(text.matches(&folder).count(), folders, "{text}");
        restore(&profile, &files)?;
        assert_eq!(sync.cli(&["status"])?, off(OFF));
    }
    fs::write(profile.join("runtime.sqlite"), [7; 5000])?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(!stop.err.contains("putio-sync start"), "{stop:?}");
    restore(&profile, &files)?;

    let mut newer = other_version(&sync, "9999")?;
    let remove = sync.cli(&["remove", "films", "--yes"])?;
    assert!(remove.err.contains("Update putio-sync"), "{remove:?}");
    assert!(newer.try_wait()?.is_none(), "remove ended a newer service");
    newer.kill()?;
    newer.wait()?;

    sync.start()?;
    let frozen = sync.services()?[0];
    // SAFETY: kill takes no pointers, and the process belongs to this test.
    unsafe { libc::kill(frozen, libc::SIGSTOP) };
    let mut remove = sync.command("putio-sync");
    let remove = remove.env("SYNC_LAB_PATIENCE", "2");
    let remove = answer(remove.args(["remove", "films", "--yes"]).spawn()?)?;
    assert!(
        remove.err.contains("Run \"putio-sync stop\", then"),
        "{remove:?}"
    );
    assert_eq!(sync.services()?, [frozen]);
    Ok(())
}

/// `problems` and both JSON forms tell why Sync ended, as `status` does.
fn same_reason(sync: &Installed, status: &Answer) -> io::Result<()> {
    assert_eq!(sync.cli(&["problems"])?, *status);
    for command in ["status", "problems"] {
        let answer = sync.cli(&[command, "--json"])?;
        assert_eq!(answer.code, Some(3), "{answer:?}");
        let json: serde_json::Value = serde_json::from_str(&answer.out)?;
        assert_eq!(json["sync"], "not_running");
        assert_eq!(json["message"], status.out.trim_end());
    }
    Ok(())
}

/// A backup tool can leave a link, and a user can make a folder with the same name.
#[test]
fn a_link_or_a_folder_in_the_place_of_a_file_ends_the_service() -> io::Result<()> {
    let sync = installed(Library::new(25))?;
    let profile = sync.profile();
    let away = profile.with_file_name("moved away");
    let folder = |path: &Path| fs::create_dir(path);
    let link = |path: &Path| {
        fs::rename(path, &away)?;
        std::os::unix::fs::symlink(&away, path)
    };
    let broken_link = |path: &Path| std::os::unix::fs::symlink("/nowhere/at/all", path);
    let check = |name: &str, what: &str| -> io::Result<()> {
        assert_eq!(background(&sync, &profile)?, Some(0), "{name}: {what}");
        let status = sync.cli(&["status"])?;
        assert_eq!(status.code, Some(3), "{name}, {what}: {status:?}");
        same_reason(&sync, &status)?;
        let start = sync.cli(&["start"])?;
        assert_eq!(start.code, Some(1), "{name}, {what}: {start:?}");
        // `stop` saves its choice in these two.
        if ["owner.lock", "runtime.sqlite"].contains(&name) {
            let stop = sync.cli(&["stop"])?;
            assert_eq!(stop.code, Some(1), "{name}, {what}: {stop:?}");
            assert!(stop.err.contains("a link or a folder"), "{stop:?}");
            assert!(!stop.err.contains("putio-sync start"), "{stop:?}");
        }
        for text in [status.out, start.err] {
            if name == "sync.log" {
                let wanted = "Another file has the name \"sync.log\"";
                assert!(text.contains(wanted), "{what}: {text}");
                continue;
            }
            let text = text.replace("/private/tmp/", "/tmp/");
            let path = format!("\"{}\"", profile.join(name).display());
            assert_eq!(text.matches(&path).count(), 1, "{name}, {what}: {text}");
            assert!(
                text.contains("a link or a folder"),
                "{name}, {what}: {text}"
            );
            assert!(text.ends_with("Then run \"putio-sync start\".\n"), "{text}");
        }
        Ok(())
    };

    // Only the first start needs the settings file.
    fs::create_dir_all(&profile)?;
    fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
    let config = profile.join("config.toml");
    folder(&config)?;
    check("config.toml", "a folder")?;
    fs::remove_dir(&config)?;
    broken_link(&config)?;
    check("config.toml", "a broken link")?;
    fs::remove_file(&config)?;
    for name in ["owner.lock", "runtime.sqlite", "sync.log"] {
        fs::remove_file(profile.join(name))?;
    }

    sync.start()?;
    sync.kill()?;
    let files = saved_files(&profile)?;
    for name in ["sync.db", "owner.lock", "runtime.sqlite", "sync.log"] {
        let path = profile.join(name);
        link(&path)?;
        check(name, "a link")?;
        fs::remove_file(&path)?;
        broken_link(&path)?;
        check(name, "a broken link")?;
        fs::remove_file(&path)?;
        folder(&path)?;
        check(name, "a folder")?;
        restore(&profile, &files)?;
        sync.start()?;
        sync.kill()?;
        restore(&profile, &files)?;
    }

    link(&config)?;
    sync.start()?;
    let status = sync.cli(&["status"])?;
    assert!(status.out.contains("a link or a folder"), "{status:?}");
    Ok(())
}

/// Each limit stops the start at another place.
#[test]
fn a_start_without_free_file_handles_gives_a_reason_and_fails() -> io::Result<()> {
    let sync = installed(Library::new(26))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let log = profile.join("sync.log");
    let script = sync.root.join("limited");
    fs::write(
        &script,
        "#!/bin/sh\nulimit -n \"$1\"\nexec \"$(dirname \"$0\")/sync-daemon\" \"$2\" --background\n",
    )?;
    fs::set_permissions(&script, Permissions::from_mode(0o755))?;
    let mut reasons = 0;
    for limit in 5..40 {
        fs::write(&log, "")?;
        let mut shell = sync.command("limited");
        let mut service = shell.arg(limit.to_string()).arg(&profile).spawn()?;
        let mut code = None;
        wait("the service neither ends nor starts", || {
            code = service.try_wait()?;
            Ok(code.is_some() || fs::read_to_string(&log)?.contains("Sync starts."))
        })?;
        let Some(code) = code else {
            service.kill()?;
            service.wait()?;
            break;
        };
        assert_ne!(code.code(), Some(0), "{limit}");
        let text = fs::read_to_string(&log)?;
        if text.is_empty() {
            continue;
        }
        let last = text.lines().last().unwrap_or_default();
        assert!(last.starts_with(REFUSED), "{limit}: {text}");
        assert!(
            last.contains("Sync cannot use the folder"),
            "{limit}: {text}"
        );
        assert!(!last.contains("os error"), "{limit}: {text}");
        let status = sync.cli(&["status"])?;
        assert!(
            status.out.contains(&last[REFUSED.len()..]),
            "{limit}: {status:?}"
        );
        reasons += 1;
    }
    assert!(reasons > 2, "only {reasons} starts were refused");
    Ok(())
}

/// A stop that another command took back can end a daemon without a failure.
#[test]
fn a_service_that_ends_without_a_failure_is_not_called_stopped() -> io::Result<()> {
    let sync = installed(Library::new(27))?;
    sync.start()?;
    sync.kill()?;
    let program = sync.root.join("sync-daemon");
    let real = sync.root.join("real");
    fs::create_dir(&real)?;
    fs::rename(&program, real.join("sync-daemon"))?;
    fs::write(
        &program,
        "#!/bin/sh\nhere=$(dirname \"$0\")\nif [ \"$2\" = --background ] && mkdir \"$here/ended\"; then exit 0; fi\nexec \"$here/real/sync-daemon\" \"$@\"\n",
    )?;
    fs::set_permissions(&program, Permissions::from_mode(0o755))?;
    let start = sync.cli(&["start"])?;
    assert!(sync.root.join("ended").exists());
    assert_eq!((start.code, &*start.err), (Some(0), ""), "{start:?}");
    assert_eq!(sync.cli(&["status"])?.code, Some(0));
    Ok(())
}

#[test]
fn a_cause_that_can_pass_ends_the_service_with_a_failure() -> io::Result<()> {
    let sync = installed(Library::new(23))?;
    let missing = sync.root.join("not mounted");
    assert_eq!(background(&sync, &missing)?, Some(1));
    fs::create_dir(&missing)?;
    fs::set_permissions(&missing, Permissions::from_mode(0o755))?;
    assert_eq!(
        background(&sync, &missing)?,
        Some(1),
        "an empty mount point"
    );

    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let files = saved_files(&profile)?;
    sql(&profile, "UPDATE runtime SET location=x'00'")?;
    assert_eq!(background(&sync, &profile)?, Some(1), "another disk");
    for text in [sync.cli(&["status"])?.out, sync.cli(&["start"])?.err] {
        assert!(text.contains("does not recognize the folder"), "{text}");
        assert!(text.ends_with("Then run \"putio-sync start\".\n"), "{text}");
        assert!(!text.contains("damaged"), "{text}");
        assert!(!text.contains("restart"), "{text}");
    }

    // A copy, as from a backup. The text names the way out.
    let earlier = profile.with_file_name("earlier");
    fs::rename(&profile, &earlier)?;
    fs::create_dir(&profile)?;
    fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
    restore(&profile, &files)?;
    assert_eq!(background(&sync, &profile)?, Some(1), "a copy");
    let start = sync.cli(&["start"])?;
    assert!(
        start
            .err
            .contains("is a copy or comes from a backup, rename it"),
        "{start:?}"
    );
    fs::rename(&profile, profile.with_file_name("the copy"))?;
    sync.start()?;
    sync.kill()?;
    fs::remove_dir_all(&profile)?;
    fs::rename(&earlier, &profile)?;
    restore(&profile, &files)?;

    let mut service = sync.command("sync-daemon");
    let service = service.arg(&profile).arg("--background").spawn()?;
    sync.settles("no service", 1)?;
    sync.kill_once()?;
    assert_ne!(answer(service)?.code, Some(0), "a crash looks like an end");
    Ok(())
}

#[test]
fn a_folder_without_access_never_gets_the_advice_for_a_file() -> io::Result<()> {
    let sync = installed(Library::new(21))?;
    sync.start()?;
    sync.kill()?;
    let profile = sync.profile();
    let wanted = format!("chmod 700 \"{}\"", profile.display());
    for mode in [0o000, 0o400, 0o500, 0o600] {
        fs::set_permissions(&profile, Permissions::from_mode(mode))?;
        let answers = [sync.cli(&["start"])?, sync.cli(&["status"])?];
        fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
        for answer in answers {
            assert!(answer.err.contains(&wanted), "{mode:o}: {answer:?}");
            assert!(!answer.err.contains("600"), "{mode:o}: {answer:?}");
        }
    }
    sync.start()
}

/// The text for a damaged profile promises this.
#[test]
fn a_renamed_profile_keeps_the_sign_in_and_the_files() -> io::Result<()> {
    let mut library = Library::new(22);
    let remote = library.folder(0, "Films");
    library.file(remote, "film.mkv", 100);
    let sync = installed(library)?;
    let films = sync.lab.local("films")?;
    let profile = sync.lab.profile();
    let path = profile.to_string_lossy().into_owned();
    let cli = |command: &str| sync.cli(&["--profile", &path, command]);
    let daemon = sync.lab.daemon()?;
    daemon.sign_in(&sync.lab.cloud)?;
    daemon.pair("films", &films, remote)?;
    wait("the film is not recorded", || {
        let folders = daemon.call(Command::Snapshot)?.folders;
        let pairs = folders.map(|folders| folders.pairs).unwrap_or_default();
        Ok(pairs.iter().any(|pair| pair.state == Some(State::UpToDate)))
    })?;
    drop(daemon);
    let healthy = fs::read(profile.join("sync.db"))?;
    fs::write(profile.join("sync.db"), "damaged")?;
    let start = cli("start")?;
    for promise in [
        "keeps your sign-in and your files",
        "add your folders again",
    ] {
        assert!(start.err.contains(promise), "{start:?}");
    }
    // The daemon of a signed-in user writes no other line.
    fs::write(profile.join("sync.db"), healthy)?;
    assert_eq!(cli("start")?.code, Some(0));
    end(&sync.services()?);
    sync.settles("the service stays", 0)?;
    assert_eq!(cli("status")?, off(IDLE), "an old reason is back");
    fs::write(profile.join("sync.db"), "damaged")?;

    fs::rename(&profile, profile.with_file_name("renamed"))?;
    fs::create_dir(&profile)?;
    fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
    let daemon = sync.lab.daemon()?;
    let mut now = daemon.call(Command::Snapshot)?;
    wait("the sign-in is gone", || {
        now = daemon.call(Command::Snapshot)?;
        Ok(now.account == Some(ACCOUNT))
    })?;
    assert!(now.folders.is_none_or(|folders| folders.pairs.is_empty()));
    assert!(films.join("film.mkv").exists());
    sync.lab.cloud.library(|library| {
        library.file(remote, "second.mkv", 100);
    });
    daemon.pair("films", &films, remote)?;
    wait("no second film", || Ok(films.join("second.mkv").exists()))?;
    assert!(films.join("film.mkv").exists());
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
    shows(&screen, "Open put.io/link")?;
    sync.kill()?;
    let login = answer(client)?;
    assert_eq!(login.code, Some(1), "{login:?}");
    assert!(login.err.starts_with("Sync ended"), "{login:?}");
    Ok(())
}

#[test]
fn the_tui_sets_and_clears_one_folder_limit() -> io::Result<()> {
    let mut library = Library::new(292);
    let films = library.folder(0, "Films");
    let sync = installed(library)?;
    let lab = &sync.lab;
    let daemon = lab.headless(&lab.cloud.token())?;
    daemon.pair("Films", &lab.local("films")?, films)?;
    let profile = lab.profile().to_string_lossy().into_owned();
    let (client, mut terminal, screen) = in_terminal(&sync, &["--profile", &profile, "tui"])?;
    shows(&screen, "Inherited:")?;
    for (value, expected, label) in [
        ("64", Some(64), "Effective: 64 KiB/s"),
        ("inherit", None, "Inherited:"),
    ] {
        let revision = daemon.call(Command::Snapshot)?.revision;
        screen.lock().expect("screen").clear();
        writeln!(terminal, "folders limit {ACCOUNT} {revision} Films {value}")?;
        wait(label, || {
            let text = screen.lock().expect("screen");
            assert!(!text.contains("Wrong arguments"), "{text}");
            Ok(text.contains(label) && text.contains(&format!("Revision {} |", revision + 1)))
        })?;
        let snapshot = daemon.call(Command::Snapshot)?;
        assert_eq!(snapshot.revision, revision + 1);
        assert_eq!(
            snapshot.folders.unwrap().pairs[0].download_limit_kib,
            expected
        );
    }
    terminal.write_all(b"q\n")?;
    assert_eq!(answer(client)?.code, Some(0));
    Ok(())
}

#[test]
fn the_tui_shows_a_stop_and_comes_back() -> io::Result<()> {
    let sync = installed(Library::new(20))?;
    let (client, mut terminal, screen) = in_terminal(&sync, &["tui"])?;
    shows(&screen, "Download limit")?;
    sync.stop()?;
    shows(&screen, "Sync is stopped. Run \"putio-sync start\".")?;
    terminal.write_all(b"folders\n")?;
    shows(&screen, "This command was not sent")?;
    screen.lock().expect("screen").clear();
    sync.start()?;
    shows(&screen, "Download limit")?;
    thread::sleep(Duration::from_millis(500));
    let shown = screen.lock().expect("screen").clone();
    let (_, shown) = shown.rsplit_once("\u{1b}[2J").expect("a screen");
    assert!(!shown.contains("not sent"), "{shown}");
    sync.kill()?;
    fs::write(sync.profile().join("sync.db"), "damaged")?;
    assert_eq!(sync.cli(&["start"])?.code, Some(1));
    shows(&screen, "is damaged.")?;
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
    let status = call(&sync.profile(), Command::Snapshot)?;
    assert_eq!(status.download_limit_kib, 250);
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
            Ok(fs::metadata(&log).is_ok_and(|log| log.len() < 1_000_000))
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
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn stop_on_a_full_profile_drive_holds_across_restart() -> io::Result<()> {
    full_profile(None, false)?;
    if let Some(previous) = std::env::var_os("SYNC_LAB_PREVIOUS_DAEMON") {
        for locked in [false, true] {
            full_profile(Some(Path::new(&previous)), locked)?;
        }
    }
    Ok(())
}

fn full_profile(previous: Option<&Path>, locked: bool) -> io::Result<()> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    let mut library = Library::new(227);
    let remote = library.folder(0, "Films");
    let movie = library.file(remote, "film.mkv", 500_000);
    let expected = library.bytes(movie)?;
    let mut sync = installed(library)?;
    sync.home = tempfile::tempdir_in(drive)?;
    let profile = sync.profile();
    let films = sync.lab.local("films")?;
    let film = films.join("film.mkv");
    let cloud = &sync.lab.cloud;
    sync.start()?;
    sync.sign_in()?;
    let programs = [("sync-daemon", "lab-daemon"), ("putio-sync", "lab-cli")];
    if let Some(previous) = previous {
        sync.stop()?;
        for (name, binary) in programs {
            let installed = sync.root.join(name);
            fs::rename(&installed, installed.with_extension("current"))?;
            fs::copy(previous.with_file_name(binary), installed)?;
        }
        sync.start()?;
    }
    cloud.hold();
    let add = sync.cli(&["add", "/Films", &films.to_string_lossy(), "--yes"])?;
    assert_eq!(add.code, Some(0), "{add:?}");
    const PREFIX: u64 = 16 * 1024;
    let mut stage = None;
    wait("no prefix", || {
        for entry in fs::read_dir(&films)? {
            let entry = entry?;
            if !entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b".putio-sync-stage-")
            {
                continue;
            }
            for file in fs::read_dir(entry.path())? {
                let path = file?.path();
                if path.extension().is_some_and(|ext| ext == "stage")
                    && fs::metadata(&path)?.len() == PREFIX
                {
                    stage = Some(path);
                    return Ok(true);
                }
            }
        }
        Ok(false)
    })?;
    let stage = stage.expect("partial film");
    let partial = File::open(&stage)?;
    let inode = partial.metadata()?.ino();
    assert_eq!(partial.metadata()?.len(), PREFIX);
    if previous.is_some() {
        // Upgrade the installation while the previous daemon owns the profile.
        for (name, _) in programs {
            let installed = sync.root.join(name);
            fs::rename(installed.with_extension("current"), installed)?;
        }
    }
    let running = sync.services()?;
    assert_eq!(running.len(), 1);
    let lock = if locked {
        let db =
            rusqlite::Connection::open(profile.join("runtime.sqlite")).map_err(io::Error::other)?;
        db.execute_batch("BEGIN EXCLUSIVE")
            .map_err(io::Error::other)?;
        Some(db)
    } else {
        None
    };
    let filler = fill(&sync)?;
    cloud.take_requests();
    let stop = sync.spawn(&["stop"])?;
    if let Some(db) = lock {
        // Do not unlock until the earlier daemon has gone. It could otherwise
        // resume the open request without any new traffic.
        wait("the earlier daemon stayed during the database lock", || {
            Ok(!sync.services()?.contains(&running[0]))
        })?;
        db.execute_batch("COMMIT").map_err(io::Error::other)?;
    }
    assert_eq!(answer(stop)?, done(STOPPED));
    sync.settles("a service stays after stop", 0)?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    fs::remove_file(filler)?;
    cloud.release();
    let next = cloud.library(|lib| {
        let id = lib.file(remote, "next.mkv", 300);
        lib.bytes(id)
    })?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    assert_eq!(background(&sync, &profile)?, Some(0));
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    assert!(cloud.take_requests().is_empty());
    assert!(!film.try_exists()?);
    assert!(!films.join("next.mkv").try_exists()?);
    assert_eq!(fs::metadata(&stage)?.ino(), inode);
    assert_eq!(
        fs::read(stage)?,
        expected[..usize::try_from(PREFIX).unwrap()]
    );
    sync.start()?;
    wait("no resume", || {
        Ok(film.try_exists()? && films.join("next.mkv").try_exists()?)
    })?;
    assert_eq!(fs::metadata(&film)?.ino(), inode);
    assert_eq!(fs::read(film)?, expected);
    assert_eq!(fs::read(films.join("next.mkv"))?, next);
    let requests = cloud.take_requests();
    let media: Vec<_> = requests
        .iter()
        .filter(|line| line.starts_with("GET https://s1.put.io/"))
        .collect();
    assert_eq!(media.len(), 2, "{media:?}");
    assert!(
        media
            .iter()
            .any(|line| line.ends_with(&format!("bytes={PREFIX}-"))),
        "{media:?}"
    );
    sync.stop()
}

fn fill(sync: &Installed) -> io::Result<PathBuf> {
    let filler = sync.home.path().join("filler");
    let mut file = File::create_new(&filler)?;
    let error = file.write_all(&vec![1; 4 << 20]).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    Ok(filler)
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn stop_on_a_full_profile_drive_without_a_service() -> io::Result<()> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    let mut sync = installed(Library::new(22))?;
    sync.home = tempfile::tempdir_in(drive)?;
    sync.start()?;
    sync.sign_in()?;
    sync.kill()?;
    sync.lab.cloud.take_requests();
    let filler = fill(&sync)?;
    sync.stop()?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    fs::remove_file(filler)?;
    assert_eq!(background(&sync, &sync.profile())?, Some(0));
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    // A foreground owner also has to see Stop before attempting sign-in.
    let profile = sync.profile();
    let service = sync.command("sync-daemon").arg(&profile).spawn()?;
    wait("no foreground service", || {
        Ok(call(&profile, Command::Snapshot).is_ok_and(|snapshot| snapshot.stopped))
    })?;
    sync.kill_once()?;
    assert_ne!(answer(service)?.code, Some(0));
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    assert!(sync.lab.cloud.take_requests().is_empty());
    sync.start()?;
    let filler = fill(&sync)?;
    assert!(call(&profile, Command::Stop)?.stopped);
    sync.settles("service stayed after Stop on a full drive", 0)?;
    fs::remove_file(filler)?;
    assert_eq!(sync.cli(&["status"])?, off(OFF));
    Ok(())
}

#[test]
#[ignore = "needs SYNC_LAB_SMALL_DRIVE, an empty drive of 4 MiB"]
fn a_replaced_lock_cannot_confirm_stop_on_a_full_profile_drive() -> io::Result<()> {
    let drive = std::env::var_os("SYNC_LAB_SMALL_DRIVE").ok_or(io::ErrorKind::NotFound)?;
    let mut sync = installed(Library::new(22))?;
    sync.home = tempfile::tempdir_in(drive)?;
    sync.start()?;
    let profile = sync.profile();
    let lock = profile.join("owner.lock");
    let moved = profile.join("old.lock");
    fs::rename(&lock, &moved)?;
    fs::copy(&moved, &lock)?;
    let original = fs::read(&lock)?;
    let filler = fill(&sync)?;
    let stop = sync.cli(&["stop"])?;
    assert_eq!(stop.code, Some(1), "{stop:?}");
    assert!(stop.out.is_empty(), "{stop:?}");
    sync.settles("service stayed after failed stop", 0)?;
    assert_eq!(fs::read(&lock)?, original);
    assert_eq!(fs::read(&moved)?, original);
    fs::remove_file(filler)?;
    assert_eq!(sync.cli(&["status"])?, off(IDLE));
    Ok(())
}

#[test]
fn an_unsaved_stop_ends_the_service_without_promising_a_restart_will_hold() -> io::Result<()> {
    let sync = installed(Library::new(22))?;
    sync.start()?;
    sql(
        &sync.profile(),
        "CREATE TRIGGER ignore_stop BEFORE UPDATE OF stopped ON runtime BEGIN SELECT RAISE(IGNORE); END;",
    )?;
    for _ in 0..2 {
        let stop = sync.cli(&["stop"])?;
        assert_eq!(stop.code, Some(1), "{stop:?}");
        assert!(stop.out.is_empty(), "{stop:?}");
        assert!(
            stop.err
                .contains("Sync could not save the requested state."),
            "{stop:?}"
        );
        sync.settles("service stayed after failed stop", 0)?;
        assert_eq!(sync.cli(&["status"])?, off(IDLE));
    }
    Ok(())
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

#[test]
fn headless_logout_clears_only_the_selected_profile() -> io::Result<()> {
    let sync = installed(Library::new(10))?;
    let lab = &sync.lab;
    assert_eq!(sync.cli(&["start"])?.code, Some(0));
    sync.sign_in()?;
    sync.kill()?;
    let daemon = lab.daemon()?;
    daemon.sign_in(&lab.cloud)?;
    daemon.kill()?;
    let piped = lab.headless(&lab.cloud.token())?;
    assert_eq!(piped.call(Command::Snapshot)?.account, Some(ACCOUNT));
    let result = sync.cli(&["--profile", &lab.profile().to_string_lossy(), "logout"])?;
    assert_eq!(result, done(SIGNED_OUT));
    assert_eq!(piped.call(Command::Snapshot)?.account, None);
    piped.kill()?;
    let restarted = lab.daemon()?;
    assert_eq!(restarted.call(Command::Snapshot)?.account, None);
    restarted.kill()?;
    assert_eq!(sync.cli(&["start"])?.code, Some(0));
    wait("other profile lost its sign-in", || {
        Ok(call(&sync.profile(), Command::Snapshot)?.account == Some(ACCOUNT))
    })?;
    sync.kill()?;
    assert_eq!(sync.cli(&["logout"])?, done(SIGNED_OUT));
    assert!(!lab.has_secret()?);
    Ok(())
}

#[test]
fn a_service_outlasts_a_command_that_reads_the_stop() -> io::Result<()> {
    let sync = installed(Library::new(10))?;
    let lab = &sync.lab;
    lab.headless(&lab.cloud.token())?.kill()?;
    let lock = File::open(lab.profile().join("owner.lock"))?;
    lock.try_lock()?;
    let mut starting = lab.signing_in(&lab.cloud.token())?;
    thread::sleep(Duration::from_millis(300));
    starting.check_running()?;
    drop(lock);
    wait("the service did not start", || {
        starting.check_running()?;
        Ok(starting
            .call(Command::Snapshot)
            .is_ok_and(|seen| seen.account == Some(ACCOUNT)))
    })
}

#[test]
fn headless_logout_with_an_empty_store_is_repeatable() -> io::Result<()> {
    let sync = installed(Library::new(10))?;
    let lab = &sync.lab;
    let piped = lab.headless(&lab.cloud.token())?;
    assert_eq!(piped.call(Command::Snapshot)?.account, Some(ACCOUNT));
    for _ in 0..2 {
        let result = sync.cli(&["--profile", &lab.profile().to_string_lossy(), "logout"])?;
        assert_eq!(result, done(SIGNED_OUT));
        assert_eq!(piped.call(Command::Snapshot)?.account, None);
    }
    Ok(())
}

#[test]
fn headless_logout_blocks_restore_until_removal_can_finish() -> io::Result<()> {
    for (store, retry) in [
        (Store::Locked, true),
        (Store::Missing, true),
        (Store::Locked, false),
        (Store::Missing, false),
    ] {
        let sync = installed(Library::new(10))?;
        let lab = &sync.lab;
        let daemon = lab.daemon()?;
        daemon.sign_in(&lab.cloud)?;
        daemon.kill()?;
        lab.set_store(store)?;
        let piped = lab.headless(&lab.cloud.token())?;
        assert_eq!(piped.call(Command::Snapshot)?.account, Some(ACCOUNT));
        lab.cloud.take_requests();
        let result = sync.cli(&["--profile", &lab.profile().to_string_lossy(), "logout"])?;
        assert_eq!(result.code, Some(1), "{result:?}");
        assert!(result.err.contains("Session stopped."));
        assert!(result.err.contains("Run \"putio-sync logout\" again."));
        let stopped = piped.call(Command::Snapshot)?;
        assert_eq!(stopped.account, None);
        let warning = stopped.warning.unwrap_or_default();
        assert!(warning.contains("Run \"putio-sync logout\" again."));
        assert!(lab.has_secret()?);
        lab.set_store(Store::Open)?;
        for command in [Command::Restore, Command::Login] {
            assert!(piped.call(command).is_err());
            let status = piped.call(Command::Snapshot)?;
            assert_eq!(status.account, None);
            assert_eq!(status.warning.as_deref(), Some(warning.as_str()));
        }
        if retry {
            piped.call(Command::Logout)?;
            let status = piped.call(Command::Snapshot)?;
            assert_eq!(status.account, None);
            assert!(!status.warning.unwrap_or_default().contains("logout"));
            assert!(!lab.has_secret()?);
            assert!(lab.cloud.take_requests().is_empty());
            continue;
        }
        piped.kill()?;
        lab.set_store(store)?;
        let blocked = lab.daemon()?;
        let status = blocked.call(Command::Snapshot)?;
        assert_eq!(status.account, None);
        assert!(status.warning.unwrap_or_default().contains("logout"));
        blocked.kill()?;
        assert!(lab.has_secret()?);
        lab.set_store(Store::Open)?;
        let restarted = lab.daemon()?;
        assert_eq!(restarted.call(Command::Snapshot)?.account, None);
        assert!(!lab.has_secret()?);
        assert!(lab.cloud.take_requests().is_empty());
    }
    Ok(())
}

#[test]
fn a_sign_out_without_a_service_sends_nothing_and_resumes_nothing() -> io::Result<()> {
    let mut library = Library::new(10);
    let remote = library.folder(0, "Films");
    library.file(remote, "film.mkv", 1_600_000);
    let sync = installed(library)?;
    let films = sync.lab.local("films")?;
    let path = sync.lab.profile().to_string_lossy().into_owned();
    let cli = |command: &str| sync.cli(&["--profile", &path, command]);
    let daemon = sync.lab.daemon()?;
    daemon.sign_in(&sync.lab.cloud)?;
    let revision = daemon.call(Command::Snapshot)?.revision;
    daemon.call(Command::SetLimit { revision, kib: 16 })?;
    daemon.pair("films", &films, remote)?;
    drop(daemon);
    for stopped in [true, false] {
        assert_eq!(cli("start")?.code, Some(0));
        wait("not signed in", || {
            Ok(cli("status")?.out.contains("Signed in"))
        })?;
        if stopped {
            assert_eq!(cli("stop")?, done(STOPPED));
        } else {
            sync.kill()?;
        }
        let before = cli("status")?;
        assert_eq!(before, off(if stopped { OFF } else { IDLE }));
        sync.lab.cloud.take_requests();

        sync.lab.set_store(Store::Locked)?;
        let kept = cli("logout")?;
        assert_eq!(kept.code, Some(1), "{kept:?}");
        assert!(
            kept.err.contains("Run \"putio-sync logout\" again."),
            "{kept:?}"
        );
        sync.lab.set_store(Store::Open)?;
        assert!(sync.lab.has_secret()?);
        assert_eq!(cli("logout")?, done(SIGNED_OUT));
        assert!(!sync.lab.has_secret()?, "the token is still saved");
        assert_eq!(cli("status")?, before);
        assert!(sync.services()?.is_empty());

        assert_eq!(cli("start")?.code, Some(0));
        wait("still signed in", || {
            Ok(cli("status")?
                .out
                .contains("Not signed in. Run \"putio-sync login\"."))
        })?;
        assert_eq!(cli("stop")?, done(STOPPED));
        assert_eq!(sync.lab.cloud.take_requests(), [""; 0]);
        assert!(!films.join("film.mkv").exists());

        let daemon = sync.lab.daemon()?;
        daemon.call(Command::Start)?;
        daemon.sign_in(&sync.lab.cloud)?;
    }
    Ok(())
}

/// The saved sign-in belongs to the path of the profile, so it outlives the folder.
fn sign_out_without_a_profile(store: Store) -> io::Result<()> {
    for renamed in [true, false] {
        let sync = installed(Library::new(11))?;
        let profile = if renamed {
            sync.lab.profile()
        } else {
            sync.profile()
        };
        let path = profile.to_string_lossy().into_owned();
        let args = |command| match renamed {
            true => vec!["--profile", &*path, command],
            false => vec![command],
        };
        let cli = |command| sync.cli(&args(command));
        assert_eq!(cli("start")?.code, Some(0));
        let link = call(&profile, Command::Login)?.link.expect("a code");
        sync.lab.cloud.approve(&link.code)?;
        wait("not signed in", || {
            let ticket = link.ticket.clone();
            Ok(call(&profile, Command::Check { ticket })?.account.is_some())
        })?;
        assert_eq!(cli("stop")?, done(STOPPED));
        assert!(sync.lab.has_secret()?);
        if renamed {
            fs::rename(&profile, profile.with_file_name("renamed"))?;
            fs::create_dir(&profile)?;
            fs::set_permissions(&profile, Permissions::from_mode(0o700))?;
        } else {
            fs::remove_dir_all(&profile)?;
        }

        sync.lab.set_store(store)?;
        sync.lab.cloud.take_requests();
        let out = cli("logout")?;
        assert_eq!(cli("status")?, off(IDLE), "{out:?}");
        assert!(sync.services()?.is_empty());
        if store == Store::Open {
            assert_eq!(out, done(SIGNED_OUT));
            assert!(!sync.lab.has_secret()?, "the token is still saved");
        } else {
            assert_eq!(out.code, Some(1), "{out:?}");
            assert!(
                out.err.contains("Run \"putio-sync logout\" again."),
                "{out:?}"
            );
            sync.lab.set_store(Store::Open)?;
            assert!(sync.lab.has_secret()?);
        }
        assert_eq!(cli("start")?.code, Some(0));
        wait("signed in again", || {
            Ok(cli("status")?
                .out
                .contains("Not signed in. Run \"putio-sync login\"."))
        })?;
        wait("the token stays", || Ok(!sync.lab.has_secret()?))?;
        assert_eq!(sync.lab.cloud.take_requests(), [""; 0]);
    }
    Ok(())
}

#[test]
fn a_sign_out_without_a_profile_removes_the_saved_sign_in() -> io::Result<()> {
    sign_out_without_a_profile(Store::Open)
}

#[test]
fn a_sign_out_without_a_profile_reports_a_locked_store() -> io::Result<()> {
    sign_out_without_a_profile(Store::Locked)
}

/// The store waits like an open password dialog.
#[test]
fn a_sign_out_that_the_user_leaves_does_not_hold_the_profile() -> io::Result<()> {
    let sync = installed(Library::new(12))?;
    let daemon = sync.lab.daemon()?;
    daemon.sign_in(&sync.lab.cloud)?;
    drop(daemon);
    let store = sync.lab.profile().with_file_name("secrets.json");
    let kept = store.with_extension("kept");
    fs::rename(&store, &kept)?;
    assert!(Process::new("mkfifo").arg(&store).status()?.success());
    let path = sync.lab.profile().to_string_lossy().into_owned();
    let mut client = sync.spawn(&["--profile", &path, "logout"])?;
    let mark = sync.lab.profile().join("signed-out");
    wait("no sign-out", || Ok(mark.exists()))?;
    thread::sleep(Duration::from_millis(500));
    assert_eq!(client.try_wait()?, None);
    assert_eq!(sync.services()?.len(), 1);
    client.kill()?;
    client.wait()?;
    let left = sync.settles("the sign-out holds the profile", 0);
    fs::rename(&kept, &store)?;
    left?;
    assert_eq!(sync.cli(&["--profile", &path, "stop"])?, done(STOPPED));
    let out = sync.cli(&["--profile", &path, "logout"])?;
    assert_eq!(out, done(SIGNED_OUT));
    assert!(!sync.lab.has_secret()?);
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
