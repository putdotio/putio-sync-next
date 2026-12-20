use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use std::fs::Permissions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

pub const BUILD_SECONDS: u64 = 300;
pub const DISK_MIB: u64 = 2048;
pub const WORKERS: usize = 2;

pub fn check_disk(root: &Path, limit_mib: u64) -> io::Result<()> {
    let used = Command::new("du").args(["-sk"]).arg(root).output()?;
    if !used.status.success()
        || !String::from_utf8_lossy(&used.stdout)
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|kb| kb <= limit_mib * 1024)
    {
        return Err(io::Error::other(
            "Scratch disk budget exceeded or unavailable.",
        ));
    }
    Ok(())
}

pub struct Scratch {
    guardian: Child,
    replies: BufReader<ChildStdout>,
    path: PathBuf,
}

impl Scratch {
    pub fn open() -> io::Result<Self> {
        let mut guardian = Command::new(env::current_exe()?)
            .arg("__scratch")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let pipe = guardian
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing guardian pipe."))?;
        let mut replies = BufReader::new(pipe);
        let mut path = String::new();
        replies.read_line(&mut path)?;
        let path = serde_json::from_str(&path)?;
        Ok(Self {
            guardian,
            replies,
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn build(&mut self, control: bool) -> io::Result<()> {
        let stdin = self
            .guardian
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("Guardian stopped."))?;
        stdin.write_all(if control { b"C" } else { b"B" })?;
        let mut line = String::new();
        self.replies.read_line(&mut line)?;
        if line.trim() != "built" {
            return Err(io::Error::other("Fixture build failed."));
        }
        Ok(())
    }

    pub fn close(mut self) -> io::Result<()> {
        self.release()
    }

    fn release(&mut self) -> io::Result<()> {
        self.guardian.stdin.take();
        if !self.guardian.wait()?.success() || self.path.try_exists()? {
            return Err(io::Error::other("Fixture cleanup failed."));
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.guardian.stdin.is_some() {
            let _ = self.release();
        }
    }
}

pub fn serve(build: impl Fn(&Path, bool) -> io::Result<Command>) -> io::Result<()> {
    let dir = tempfile::Builder::new()
        .prefix("sync-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let handle = fs::File::open(dir.path())?;
    let original = handle.metadata()?;
    let result = supervise(dir.path(), build);
    let current = fs::symlink_metadata(dir.path());
    if !current.is_ok_and(|meta| (meta.dev(), meta.ino()) == (original.dev(), original.ino())) {
        let _ = dir.keep();
        return Err(io::Error::other("Scratch directory identity changed."));
    }
    dir.close()?;
    result
}

fn supervise(root: &Path, build: impl Fn(&Path, bool) -> io::Result<Command>) -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        for byte in io::stdin().lock().bytes().map_while(Result::ok) {
            if tx.send(byte).is_err() {
                break;
            }
        }
    });
    writeln!(io::stdout(), "{}", serde_json::to_string(root)?)?;
    io::stdout().flush()?;
    while let Ok(action @ (b'B' | b'C')) = rx.recv_timeout(Duration::from_secs(600)) {
        let mut child = build(root, action == b'C')?
            .env("CARGO_BUILD_JOBS", WORKERS.to_string())
            .stdin(Stdio::null())
            .stdout(io::stderr())
            .process_group(0)
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(BUILD_SECONDS);
        let mut next_check = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "Fixture build exited with {status}."
                    )));
                }
                check_disk(root, DISK_MIB)?;
                writeln!(io::stdout(), "built")?;
                io::stdout().flush()?;
                break;
            }
            let mut budget = Ok(());
            if Instant::now() >= next_check {
                budget = check_disk(root, DISK_MIB);
                next_check = Instant::now() + Duration::from_secs(1);
            }
            if budget.is_err()
                || Instant::now() >= deadline
                || !matches!(
                    rx.recv_timeout(Duration::from_millis(20)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                )
            {
                // SAFETY: the unreaped direct child reserves its PID and leads this private group.
                let group = Pid::from_raw(i32::try_from(child.id()).map_err(io::Error::other)?);
                killpg(group, Signal::SIGKILL)?;
                child.wait()?;
                return budget;
            }
        }
    }
    Ok(())
}
