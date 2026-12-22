use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use std::fs::Permissions;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{fs, thread};

pub const BUILD_SECONDS: u64 = 300;
pub const RUN_SECONDS: u64 = 60;
pub use crate::capabilities::DISK_MIB;
pub const WORKERS: usize = 2;

pub fn reexec() -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    let program = Path::new("/proc/self/exe");
    #[cfg(target_os = "macos")]
    let program = std::env::current_exe()?;
    Ok(Command::new(program))
}

pub(crate) fn stop_group(child: &mut Child) -> io::Result<()> {
    // SAFETY: the unreaped direct child reserves its PID and leads this private group.
    let group = Pid::from_raw(i32::try_from(child.id()).map_err(io::Error::other)?);
    match killpg(group, Signal::SIGKILL) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => (),
        Err(error) => return Err(error.into()),
    }
    child.wait()?;
    Ok(())
}

pub fn check_disk(root: &Path, limit_mib: u64) -> io::Result<()> {
    let mut remaining = limit_mib.saturating_mul(2048);
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let directory = match fs::read_dir(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && path != root => continue,
            result => result?,
        };
        for entry in directory {
            let entry = entry?;
            let meta = match entry.metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            remaining = remaining
                .checked_sub(meta.blocks())
                .ok_or_else(|| io::Error::other("Scratch disk budget exceeded."))?;
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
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
        let mut guardian = reexec()?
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

    fn request(&mut self, action: &str) -> io::Result<String> {
        let stdin = self
            .guardian
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("Guardian stopped."))?;
        writeln!(stdin, "{action}")?;
        let mut line = String::new();
        self.replies.read_line(&mut line)?;
        Ok(line.trim().to_owned())
    }

    pub fn build(&mut self, control: bool) -> io::Result<()> {
        self.compile(if control { "control" } else { "build" })
    }

    pub fn build_release(&mut self) -> io::Result<()> {
        self.compile("release")
    }

    fn compile(&mut self, action: &str) -> io::Result<()> {
        if self.request(action)? != "built" {
            return Err(io::Error::other("Fixture build failed."));
        }
        Ok(())
    }

    pub fn run(&mut self, seed: u64) -> io::Result<bool> {
        match self.request(&seed.to_string())?.as_str() {
            "passed" => Ok(true),
            "failed" => Ok(false),
            _ => Err(io::Error::other("Fixture runner stopped.")),
        }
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
        for action in io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(action).is_err() {
                break;
            }
        }
    });
    writeln!(io::stdout(), "{}", serde_json::to_string(root)?)?;
    io::stdout().flush()?;
    while let Ok(action) = rx.recv_timeout(Duration::from_secs(600)) {
        let building = matches!(action.as_str(), "control" | "build" | "release");
        let mut command = if building {
            let mut cmd = build(root, action == "control")?;
            if action == "release" {
                cmd.arg("--release");
            }
            cmd.env("CARGO_BUILD_JOBS", WORKERS.to_string())
                .stdout(io::stderr());
            cmd
        } else {
            let seed = action.parse::<u64>().map_err(io::Error::other)?;
            let mut cmd = Command::new(root.join("debug/sync-testkit"));
            cmd.args(["shared-state", &seed.to_string()])
                .env_clear()
                .env("TMPDIR", root)
                .stdout(fs::File::create(root.join("observations"))?)
                .stderr(fs::File::create(root.join("diagnostics"))?);
            cmd
        };
        let mut child = command.stdin(Stdio::null()).process_group(0).spawn()?;
        let deadline = Instant::now()
            + Duration::from_secs(if building { BUILD_SECONDS } else { RUN_SECONDS });
        let mut next_check = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(status) = child.try_wait()? {
                if building && !status.success() {
                    return Err(io::Error::other(format!(
                        "Fixture build exited with {status}."
                    )));
                }
                check_disk(root, DISK_MIB)?;
                let reply = if building {
                    "built"
                } else if status.success() {
                    "passed"
                } else {
                    "failed"
                };
                writeln!(io::stdout(), "{reply}")?;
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
                stop_group(&mut child)?;
                if Instant::now() >= deadline {
                    return Err(io::Error::other("Fixture deadline exceeded."));
                }
                return budget;
            }
        }
    }
    Ok(())
}
