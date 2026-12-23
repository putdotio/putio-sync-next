//! Runs the shipped daemon against a stateful put.io stand-in on loopback.
#![cfg(any(target_os = "macos", target_os = "linux"))]

mod cloud;
pub mod host;
mod library;
pub mod meter;

pub use cloud::{ACCOUNT, Cloud, Fault, Link, WINDOW};
pub use library::{Item, Library};

use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use sync_client::{Action, Command, Snapshot};
use tempfile::TempDir;

/// macOS opens a pipe before it marks it private, so a daemon that starts at that moment can keep
/// the token input of another one open.
static LAUNCH: Mutex<()> = Mutex::new(());
const DEADLINE: Duration = Duration::from_secs(6);

/// Name the step that hit an operating system error. Keep the service's own messages.
fn during(step: &str, error: io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(_) => io::Error::new(error.kind(), format!("Cannot {step}: {error}")),
        None => error,
    }
}

/// One private profile, its local folders and its own put.io library.
pub struct Lab {
    pub cloud: Cloud,
    /// Files at once and the time between checks. `None` keeps folder pairs plan-only.
    pub downloads: Option<(usize, Duration)>,
    program: PathBuf,
    root: TempDir,
}

impl Lab {
    /// `program` is the `lab-daemon` executable.
    pub fn new(program: impl Into<PathBuf>, library: Library) -> io::Result<Self> {
        let lab = Self {
            cloud: Cloud::start(library)?,
            downloads: None,
            program: program.into(),
            root: TempDir::new()?,
        };
        fs::create_dir(lab.profile())?;
        fs::set_permissions(lab.profile(), Permissions::from_mode(0o700))?;
        fs::write(lab.root.path().join("ca.der"), lab.cloud.certificate())?;
        Ok(lab)
    }

    pub fn profile(&self) -> PathBuf {
        self.root.path().join("p")
    }

    /// The socket that reports the memory use of the running daemon.
    pub fn meter(&self) -> PathBuf {
        self.root.path().join("meter")
    }

    /// Create a local folder outside the profile.
    pub fn local(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.root.path().canonicalize()?.join(name);
        fs::create_dir(&path)?;
        Ok(path)
    }

    fn launch(&self, args: &[&str]) -> io::Result<Daemon> {
        let downloads = self.downloads.map(|(at_once, every)| {
            let every = every.as_millis();
            format!("{at_once} {every}")
        });
        let alone = LAUNCH.lock().unwrap_or_else(PoisonError::into_inner);
        let child = Process::new(&self.program)
            .arg(self.profile())
            .args(args)
            .env_clear()
            .env("HOME", self.root.path())
            .env(host::ROUTE, self.cloud.address().to_string())
            .env(host::CERTIFICATE, self.root.path().join("ca.der"))
            .env(host::SECRETS, self.root.path().join("secrets.json"))
            .env(host::DOWNLOADS, downloads.unwrap_or_default())
            .env(meter::METER, self.meter())
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|error| during("start the daemon", error))?;
        drop(alone);
        Ok(Daemon {
            child,
            profile: self.profile(),
        })
    }

    /// Start with the saved credential store and wait for local IPC.
    pub fn daemon(&self) -> io::Result<Daemon> {
        self.launch(&[])?.ready()
    }

    /// Start with one API token on standard input.
    pub fn headless(&self, token: &str) -> io::Result<Daemon> {
        let mut daemon = self.launch(&["--token-stdin"])?;
        if let Some(mut input) = daemon.child.stdin.take() {
            input.write_all(token.as_bytes())?;
        }
        daemon.ready()
    }
}

/// A running daemon process. Dropping it kills the process.
pub struct Daemon {
    child: Child,
    profile: PathBuf,
}

impl Daemon {
    fn ready(mut self) -> io::Result<Self> {
        let deadline = Instant::now() + DEADLINE;
        while let Err(error) = self.call(Command::Snapshot) {
            let starting = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            );
            if let Some(status) = self.child.try_wait()? {
                return Err(io::Error::other(format!("Daemon exited: {status}")));
            }
            if !starting {
                return Err(error);
            }
            if Instant::now() >= deadline {
                let _ = Process::new("/usr/bin/sample")
                    .args([
                        &self.child.id().to_string(),
                        "1",
                        "-file",
                        &format!("/tmp/stuck-{}.txt", self.child.id()),
                    ])
                    .status();
                let text = format!("Daemon not ready after {DEADLINE:?}: {error}");
                return Err(io::Error::new(io::ErrorKind::TimedOut, text));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(self)
    }

    pub fn call(&self, command: Command) -> io::Result<Snapshot> {
        sync_client::call(&self.profile, command).map_err(|error| during("reach the daemon", error))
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
        let current = self.call(Command::Snapshot)?;
        let config = format!(
            "download_limit_kib = {}\n[folders.{ACCOUNT}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n",
            current.download_limit_kib,
        );
        let preview = self
            .call(Command::Preview {
                account: ACCOUNT,
                revision: current.revision,
                config,
            })?
            .folders
            .and_then(|folders| folders.preview)
            .ok_or_else(|| io::Error::other("Preview returned no proposal."))?;
        self.call(Command::Apply {
            token: preview.token,
        })
    }

    /// Every item of one plan, fetched page by page.
    pub fn plan(&self, name: &str) -> io::Result<Vec<sync_client::PlanItem>> {
        let page = |command| {
            self.call(command)?
                .folders
                .and_then(|folders| folders.plan)
                .ok_or_else(|| io::Error::other("Plan returned no items."))
        };
        let mut plan = page(Command::Plan {
            account: ACCOUNT,
            name: name.into(),
        })?;
        let mut items = std::mem::take(&mut plan.items);
        while let Some(after) = plan.next {
            plan = page(Command::More {
                token: plan.token,
                after,
            })?;
            items.append(&mut plan.items);
        }
        if items.len() as u64 != plan.total {
            return Err(io::Error::other("Plan pages do not add up to the total."));
        }
        Ok(items)
    }

    /// The plan after every existing file that may match has been read.
    pub fn settled_plan(&self, name: &str) -> io::Result<Vec<sync_client::PlanItem>> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let items = self.plan(name)?;
            let checking = |item: &sync_client::PlanItem| item.action == Action::Checking;
            if !items.iter().any(checking) {
                return Ok(items);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("Existing files are still being read."));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The process ID.
    pub fn id(&self) -> u32 {
        self.child.id()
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
