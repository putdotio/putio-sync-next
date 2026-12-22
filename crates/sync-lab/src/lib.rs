//! Runs the shipped daemon against a stateful put.io stand-in on loopback.
#![cfg(any(target_os = "macos", target_os = "linux"))]

mod cloud;
pub mod host;
mod library;

pub use cloud::{ACCOUNT, Cloud, Fault};
pub use library::{Content, Library};

use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Command, Snapshot};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(15);

/// One private profile, its local folders and its own put.io library.
pub struct Lab {
    pub cloud: Cloud,
    program: PathBuf,
    root: TempDir,
}

impl Lab {
    /// `program` is the `lab-daemon` executable.
    pub fn new(program: impl Into<PathBuf>, library: Library) -> io::Result<Self> {
        let lab = Self {
            cloud: Cloud::start(library)?,
            program: program.into(),
            root: TempDir::new()?,
        };
        fs::create_dir(lab.profile())?;
        fs::set_permissions(lab.profile(), Permissions::from_mode(0o700))?;
        fs::write(
            lab.profile().join("config.toml"),
            "download_limit_kib = 1024\n",
        )?;
        fs::write(lab.root.path().join("ca.der"), lab.cloud.certificate())?;
        Ok(lab)
    }

    pub fn profile(&self) -> PathBuf {
        self.root.path().join("p")
    }

    /// Create a local folder outside the profile.
    pub fn local(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.root.path().canonicalize()?.join(name);
        fs::create_dir(&path)?;
        Ok(path)
    }

    fn launch(&self, args: &[&str]) -> io::Result<Child> {
        Process::new(&self.program)
            .arg(self.profile())
            .args(args)
            .env_clear()
            .env("HOME", self.root.path())
            .env(host::ROUTE, self.cloud.address().to_string())
            .env(host::CERTIFICATE, self.root.path().join("ca.der"))
            .env(host::SECRETS, self.root.path().join("secrets.json"))
            .stdin(Stdio::piped())
            .spawn()
    }

    /// Start with the saved credential store and wait for local IPC.
    pub fn daemon(&self) -> io::Result<Daemon> {
        Daemon::ready(self.launch(&[])?, self.profile())
    }

    /// Start with one API token on standard input.
    pub fn headless(&self, token: &str) -> io::Result<Daemon> {
        let mut child = self.launch(&["--token-stdin"])?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(token.as_bytes())?;
        }
        Daemon::ready(child, self.profile())
    }
}

/// A running daemon process. Dropping it kills the process.
pub struct Daemon {
    child: Child,
    profile: PathBuf,
}

impl Daemon {
    fn ready(child: Child, profile: PathBuf) -> io::Result<Self> {
        let mut daemon = Self { child, profile };
        let deadline = Instant::now() + DEADLINE;
        while let Err(error) = daemon.call(Command::Snapshot) {
            let starting = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            );
            if let Some(status) = daemon.child.try_wait()? {
                return Err(io::Error::other(format!("Daemon exited: {status}")));
            }
            if !starting || Instant::now() >= deadline {
                return Err(error);
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(daemon)
    }

    pub fn call(&self, command: Command) -> io::Result<Snapshot> {
        sync_client::call(&self.profile, command)
    }

    /// Link this device, approving the code as the account owner would.
    pub fn sign_in(&self, cloud: &Cloud) -> io::Result<Snapshot> {
        let link = self
            .call(Command::Login)?
            .link
            .ok_or_else(|| io::Error::other("Login returned no link."))?;
        cloud.approve(&link.code)?;
        let deadline = Instant::now() + DEADLINE;
        loop {
            let snapshot = self.call(Command::Check {
                ticket: link.ticket.clone(),
            })?;
            if snapshot.account.is_some() {
                return Ok(snapshot);
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Preview and confirm one download-only folder pair.
    pub fn pair(&self, name: &str, local: &Path, remote: u64) -> io::Result<Snapshot> {
        let config = format!(
            "download_limit_kib = 1024\n[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n"
        );
        let revision = self.call(Command::Snapshot)?.revision;
        let preview = self
            .call(Command::Preview {
                account: ACCOUNT,
                revision,
                config,
            })?
            .folders
            .and_then(|folders| folders.preview)
            .ok_or_else(|| io::Error::other("Preview returned no proposal."))?;
        self.call(Command::Apply {
            token: preview.token,
        })
    }

    pub fn plan(&self, name: &str) -> io::Result<Vec<sync_client::PlanItem>> {
        self.call(Command::Plan {
            account: ACCOUNT,
            name: name.into(),
        })?
        .folders
        .and_then(|folders| folders.plan)
        .map(|plan| plan.items)
        .ok_or_else(|| io::Error::other("Plan returned no items."))
    }

    /// End the process without a chance to clean up.
    pub fn kill(mut self) -> io::Result<()> {
        self.child.kill()?;
        self.child.wait().map(drop)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
