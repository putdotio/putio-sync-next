//! The client and the daemon in one folder, as an installation has them.

use crate::{Lab, Library, host};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, call};
use tempfile::TempDir;

/// The name of the login service in the lab. The one of a user is `io.put.sync`.
pub const LABEL: &str = "io.put.sync.lab";
pub const STOPPED: &str = "Stopped. Sync stays off until you run \"putio-sync start\".\n";
pub const OFF: &str = "Sync is stopped. Run \"putio-sync start\".\n";
pub const IDLE: &str = "Sync is not running. Run \"putio-sync start\".\n";

/// Both programs in one folder, as an installation has them.
pub struct Installed {
    pub lab: Lab,
    pub root: PathBuf,
    /// Short, because macOS limits the path of a socket to 104 bytes.
    pub home: TempDir,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

impl Installed {
    pub fn new(cli: &str, daemon: &str, library: Library) -> io::Result<Self> {
        let mut lab = Lab::new(daemon, library)?;
        lab.downloads = Some((2, Duration::from_secs(3600)));
        let root = lab.local("installed")?;
        let home = TempDir::new_in("/tmp")?;
        let installed = Self { lab, root, home };
        installed.place(cli, "putio-sync")?;
        installed.place(daemon, "sync-daemon")?;
        Ok(installed)
    }

    /// Link a program into the folder. Linux refuses to run a file that is open for writing, and
    /// a process that another test starts during a copy can keep it open.
    pub fn place(&self, from: impl AsRef<Path>, name: &str) -> io::Result<()> {
        let to = self.root.join(name);
        if fs::hard_link(&from, &to).is_err() {
            fs::copy(&from, &to)?;
        }
        Ok(())
    }

    pub fn command(&self, program: &str) -> Process {
        let home = self.lab.profile().with_file_name("");
        let mut command = Process::new(self.root.join(program));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env(host::ROUTE, self.lab.cloud.address().to_string())
            .env(host::CERTIFICATE, home.join("ca.der"))
            .env(host::SECRETS, home.join("secrets.json"))
            .env(host::DOWNLOADS, "2 3600000")
            .envs(self.lab.events.then_some((host::EVENTS, "1")))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub fn spawn(&self, args: &[&str]) -> io::Result<Child> {
        self.command("putio-sync").args(args).spawn()
    }

    pub fn cli(&self, args: &[&str]) -> io::Result<Answer> {
        answer(self.spawn(args)?)
    }

    /// The profile that the client chooses by itself.
    pub fn profile(&self) -> PathBuf {
        let parent = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/state"
        };
        self.home.path().join(parent).join("io.put.sync")
    }

    /// Sign the running service in, as the owner of the account would.
    pub fn sign_in(&self) -> io::Result<()> {
        let link = call(&self.profile(), Command::Login)?.link;
        let link = link.ok_or_else(|| io::Error::other("Login returned no link."))?;
        self.lab.cloud.approve(&link.code)?;
        wait("not signed in", || {
            let ticket = link.ticket.clone();
            let checked = call(&self.profile(), Command::Check { ticket })?;
            Ok(checked.account.is_some())
        })
    }

    /// Every service process of this installation.
    pub fn services(&self) -> io::Result<Vec<i32>> {
        processes(&self.root.join("sync-daemon"))
    }

    pub fn kill(&self) -> io::Result<()> {
        self.kill_once()?;
        self.settles("a killed service stays", 0)
    }

    pub fn kill_once(&self) -> io::Result<()> {
        end(&self.services()?);
        Ok(())
    }

    pub fn settles(&self, what: &str, count: usize) -> io::Result<()> {
        wait(what, || Ok(self.services()?.len() == count))
    }

    pub fn stop(&self) -> io::Result<()> {
        assert_eq!(self.cli(&["stop"])?, done(STOPPED));
        self.settles("a service stays after stop", 0)
    }

    pub fn start(&self) -> io::Result<()> {
        let started = self.cli(&["start"])?;
        assert_eq!((started.code, &*started.err), (Some(0), ""), "{started:?}");
        self.settles("not one service", 1)
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        // The folder of this lab is unique, also when a test moved the installation in it.
        let folder = self.root.parent().unwrap_or(&self.root).join("");
        if let Ok(left) = processes(&folder) {
            end(&left);
        }
    }
}

/// Every process with this path in its arguments.
fn processes(path: &Path) -> io::Result<Vec<i32>> {
    let list = Process::new("ps").args(["-axwwo", "pid=,args="]).output()?;
    assert!(list.status.success());
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    let ours = |line: &&str| line.contains(&*path.to_string_lossy());
    let id = |line: &str| line.split_whitespace().next()?.parse().ok();
    Ok(list.lines().filter(ours).filter_map(id).collect())
}

pub fn end(services: &[i32]) {
    for id in services {
        // SAFETY: kill takes no pointers, and the process belongs to this test.
        unsafe { libc::kill(*id, libc::SIGKILL) };
    }
}

pub fn answer(child: Child) -> io::Result<Answer> {
    let output = child.wait_with_output()?;
    let text = |bytes| String::from_utf8(bytes).map_err(io::Error::other);
    Ok(Answer {
        code: output.status.code(),
        out: text(output.stdout)?,
        err: text(output.stderr)?,
    })
}

pub fn done(out: &str) -> Answer {
    Answer {
        code: Some(0),
        out: out.into(),
        err: String::new(),
    }
}

pub fn off(out: &str) -> Answer {
    Answer {
        code: Some(3),
        ..done(out)
    }
}

pub fn wait(what: &str, mut ready: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready()? {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
