#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, Snapshot, call};
use sync_lab::{Lab, Library, host};
use tempfile::TempDir;

const DAEMON: &str = env!("CARGO_BIN_EXE_lab-daemon");
const CLI: &str = env!("CARGO_BIN_EXE_lab-cli");
const STOPPED: &str = "Stopped. Sync stays off until you run \"putio-sync start\".\n";
const OFF: &str = "Sync is stopped. Run \"putio-sync start\".\n";
const IDLE: &str = "Sync is not running. Run \"putio-sync start\".\n";

/// Both programs in one folder, as an installation has them.
struct Installed {
    lab: Lab,
    root: PathBuf,
    /// Short, because macOS limits the path of a socket to 104 bytes.
    home: TempDir,
}

#[derive(Debug, PartialEq, Eq)]
struct Answer {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Installed {
    fn new(library: Library) -> io::Result<Self> {
        let mut lab = Lab::new(DAEMON, library)?;
        lab.downloads = Some((2, Duration::from_secs(3600)));
        let root = lab.local("installed")?;
        for (from, name) in [(CLI, "putio-sync"), (DAEMON, "sync-daemon")] {
            let to = root.join(name);
            if fs::hard_link(from, &to).is_err() {
                fs::copy(from, &to)?;
            }
        }
        let home = TempDir::new_in("/tmp")?;
        Ok(Self { lab, root, home })
    }

    fn command(&self, program: &str) -> Process {
        let home = self.lab.profile().with_file_name("");
        let mut command = Process::new(self.root.join(program));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env(host::ROUTE, self.lab.cloud.address().to_string())
            .env(host::CERTIFICATE, home.join("ca.der"))
            .env(host::SECRETS, home.join("secrets.json"))
            .env(host::DOWNLOADS, "2 3600000")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn spawn(&self, args: &[&str]) -> io::Result<Child> {
        self.command("putio-sync").args(args).spawn()
    }

    fn cli(&self, args: &[&str]) -> io::Result<Answer> {
        answer(self.spawn(args)?)
    }

    /// The profile that the client chooses by itself.
    fn profile(&self) -> PathBuf {
        let parent = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/state"
        };
        self.home.path().join(parent).join("io.put.sync")
    }

    /// Every service process of this installation.
    fn services(&self) -> io::Result<Vec<i32>> {
        let program = self.root.join("sync-daemon");
        let list = Process::new("ps").args(["-axwwo", "pid=,args="]).output()?;
        assert!(list.status.success());
        let list = String::from_utf8_lossy(&list.stdout).into_owned();
        let ours = |line: &&str| line.contains(&*program.to_string_lossy());
        let id = |line: &str| line.split_whitespace().next()?.parse().ok();
        Ok(list.lines().filter(ours).filter_map(id).collect())
    }

    fn kill(&self) -> io::Result<()> {
        self.kill_once()?;
        self.settles("a killed service stays", 0)
    }

    fn kill_once(&self) -> io::Result<()> {
        end(&self.services()?);
        Ok(())
    }

    fn settles(&self, what: &str, count: usize) -> io::Result<()> {
        wait(what, || Ok(self.services()?.len() == count))
    }

    fn stop(&self) -> io::Result<()> {
        assert_eq!(self.cli(&["stop"])?, done(STOPPED));
        self.settles("a service stays after stop", 0)
    }

    fn start(&self) -> io::Result<()> {
        let started = self.cli(&["start"])?;
        assert_eq!((started.code, &*started.err), (Some(0), ""), "{started:?}");
        self.settles("not one service", 1)
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

fn end(services: &[i32]) {
    for id in services {
        // SAFETY: kill takes no pointers, and the process belongs to this test.
        unsafe { libc::kill(*id, libc::SIGKILL) };
    }
}

fn answer(child: Child) -> io::Result<Answer> {
    let output = child.wait_with_output()?;
    let text = |bytes| String::from_utf8(bytes).map_err(io::Error::other);
    Ok(Answer {
        code: output.status.code(),
        out: text(output.stdout)?,
        err: text(output.stderr)?,
    })
}

fn done(out: &str) -> Answer {
    Answer {
        code: Some(0),
        out: out.into(),
        err: String::new(),
    }
}

fn off(out: &str) -> Answer {
    Answer {
        code: Some(3),
        ..done(out)
    }
}

fn wait(what: &str, mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready()? {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn mode(path: &Path) -> io::Result<u32> {
    Ok(fs::metadata(path)?.permissions().mode() & 0o777)
}

#[test]
fn help_and_mistakes_never_start_a_service() -> io::Result<()> {
    let sync = Installed::new(Library::new(1))?;
    for args in [&["--help"][..], &["help"], &["stop", "--help"]] {
        let help = sync.cli(args)?;
        assert_eq!((help.code, &*help.err), (Some(0), ""));
        assert!(
            help.out
                .contains("Usage: putio-sync [--profile DIR] COMMAND")
        );
    }
    assert!(sync.cli(&["--version"])?.out.starts_with("putio-sync "));
    for (args, text) in [
        (&["sotp"][..], "Unknown command \"sotp\"."),
        (&["--verbose"], "Unknown option \"--verbose\"."),
        (&["stop", "now"], "\"stop\" takes no arguments."),
        (&["plan", "x", "films"], "putio-sync plan ACCOUNT NAME"),
        (&["folders", "remove"], "Use folders [list"),
        (&["--profile"], "\"--profile\" needs a folder."),
        (&[], "Usage: putio-sync"),
    ] {
        let wrong = sync.cli(args)?;
        assert_eq!((wrong.code, &*wrong.out), (Some(2), ""), "{args:?}");
        assert!(wrong.err.contains(text), "{args:?}: {}", wrong.err);
        assert!(!wrong.err.contains("operation"), "{}", wrong.err);
    }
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
    let sync = Installed::new(Library::new(2))?;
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
    fs::remove_file(sync.root.join("sync-daemon"))?;
    sync.kill()?;
    let missing = sync.cli(&["start"])?;
    assert!(missing.err.contains("Install Sync again."), "{missing:?}");
    Ok(())
}

#[test]
fn stop_holds_until_start() -> io::Result<()> {
    let sync = Installed::new(Library::new(3))?;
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
fn a_command_starts_the_service_and_it_outlives_the_terminal() -> io::Result<()> {
    let sync = Installed::new(Library::new(4))?;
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
    sync.settles("the service ended with its terminal", 1)
}

#[test]
fn the_log_has_a_size_limit() -> io::Result<()> {
    let sync = Installed::new(Library::new(5))?;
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
            Ok(fs::metadata(&log)?.len() < 1_000_000)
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
    let sync = Installed::new(library)?;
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
    assert_eq!(cli("stop")?, done(STOPPED));
    assert_eq!(sync.lab.cloud.open(), 0);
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
    let sync = Installed::new(Library::new(7))?;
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
    let sync = Installed::new(Library::new(9))?;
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
    let sync = Installed::new(Library::new(8))?;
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
