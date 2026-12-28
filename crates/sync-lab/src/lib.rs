//! Runs the shipped daemon against a stateful put.io stand-in on loopback.
#![cfg(any(target_os = "macos", target_os = "linux"))]

mod cloud;
mod events;
pub mod host;
mod https;
pub mod installed;
mod library;
pub mod live;
pub mod meter;
mod timeline;

pub use cloud::{ACCOUNT, Cloud, Fault, Frame, Link, WINDOW};
pub use https::Https;
pub use library::{Item, Library};

use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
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
/// What `status` says during an automatic sign-in.
const SIGNING_IN: &str = "Signing in.";
const POLL: Duration = Duration::from_millis(10);
const DEADLINE: Duration = Duration::from_secs(15);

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
    /// Listen for messages about changes on put.io.
    pub events: bool,
    /// Items and folders of a new folder pair, then of a synced one. `None` keeps the shipped ones.
    pub limits: Option<[usize; 4]>,
    /// Optional fifth limit: bytes of paths in a synced folder pair.
    pub synced_paths: Option<usize>,
    /// Each open of this folder or a descendant takes an extra 150 ms.
    pub slow: Option<PathBuf>,
    program: PathBuf,
    root: TempDir,
}

impl Lab {
    /// `program` is the `lab-daemon` executable.
    pub fn new(program: impl Into<PathBuf>, library: Library) -> io::Result<Self> {
        Self::new_in(std::env::temp_dir(), program, library)
    }

    /// Keep the profile and the local folders in a new directory below `parent`.
    pub fn new_in(
        parent: impl AsRef<Path>,
        program: impl Into<PathBuf>,
        library: Library,
    ) -> io::Result<Self> {
        let lab = Self {
            cloud: Cloud::start(library)?,
            downloads: None,
            events: false,
            limits: None,
            synced_paths: None,
            slow: None,
            program: program.into(),
            root: TempDir::new_in(parent)?,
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

    /// Change how the credential store answers, also for a running daemon.
    pub fn set_store(&self, store: host::Store) -> io::Result<()> {
        store.save(&self.root.path().join("secrets.json"))
    }

    /// Whether the credential store holds the sign-in of any profile.
    pub fn has_secret(&self) -> io::Result<bool> {
        let secrets = fs::read_to_string(self.root.path().join("secrets.json"))?;
        Ok(secrets.contains("io.put.sync"))
    }

    /// Let this time pass for downloads that wait. A daemon notices it at its next check.
    pub fn pass(&self, time: Duration) -> io::Result<()> {
        host::pass(&self.root.path().join("secrets.json"), time)
    }

    /// Let no open of `folder`, or of a folder below it, come back before `release`. The first
    /// `after` of them still do.
    pub fn hold(&self, folder: &Path, after: usize) -> io::Result<()> {
        host::hold(&self.root.path().join("secrets.json"), folder, after)
    }

    pub fn release(&self) -> io::Result<()> {
        host::release(&self.root.path().join("secrets.json"))
    }

    /// Create a local folder outside the profile.
    pub fn local(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.root.path().canonicalize()?.join(name);
        fs::create_dir(&path)?;
        Ok(path)
    }

    fn launch(&self, args: &[&str]) -> io::Result<Daemon> {
        let route = self.cloud.address().to_string();
        launch(
            &self.program,
            self.root.path(),
            &route,
            self.downloads,
            Some(self),
            None,
            args,
        )
    }

    /// Start with the saved credential store and wait for the end of the first sign-in.
    pub fn daemon(&self) -> io::Result<Daemon> {
        self.launch(&[])?.ready(POLL)
    }

    /// Start with one API token on standard input and wait for the end of the first sign-in.
    pub fn headless(&self, token: &str) -> io::Result<Daemon> {
        self.signing_in(token)?.ready(POLL)
    }

    /// Like [`Self::headless`], without any call to the daemon. It may not answer yet.
    pub fn signing_in(&self, token: &str) -> io::Result<Daemon> {
        self.launch(&["--token-stdin"])?.enter(token)
    }
}

/// Start `program` with only the private files below `home`. A daemon with its own `log` ends when
/// this process does.
fn launch(
    program: &Path,
    home: &Path,
    route: &str,
    downloads: Option<(usize, Duration)>,
    lab: Option<&Lab>,
    log: Option<(fs::File, bool)>,
    args: &[&str],
) -> io::Result<Daemon> {
    let downloads = downloads.map(|(at_once, every)| {
        let every = every.as_millis();
        format!("{at_once} {every}")
    });
    let profile = home.join("p");
    let alone = LAUNCH.lock().unwrap_or_else(PoisonError::into_inner);
    let mut command = Process::new(program);
    command
        .arg(&profile)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env(host::ROUTE, route)
        .env(host::CERTIFICATE, home.join("ca.der"))
        .env(host::SECRETS, home.join("secrets.json"))
        .env(host::DOWNLOADS, downloads.unwrap_or_default())
        .env(meter::METER, home.join("meter"))
        .stdin(Stdio::piped());
    if let Some(lab) = lab
        && let Some(limits) = lab.limits
    {
        let mut text = limits.map(|limit| limit.to_string()).join(" ");
        if let Some(paths) = lab.synced_paths {
            text.push_str(&format!(" {paths}"));
        }
        command.env(host::LIMITS, text);
    }
    // The live check also needs notifications when it runs against a stand-in.
    if lab.is_none_or(|lab| lab.events) {
        command.env(host::EVENTS, "1");
    }
    if let Some(folder) = lab.and_then(|lab| lab.slow.as_deref()) {
        command.env(host::SLOW, folder);
    }
    let lease = match log {
        Some((log, timeline)) => {
            if timeline {
                command.env(host::TIMELINE, "1");
            }
            let (ours, theirs) = UnixStream::pair()?;
            command
                .env(host::LEASE, "1")
                .stdout(OwnedFd::from(theirs))
                .stderr(log);
            Some(ours)
        }
        None => None,
    };
    let child = command
        .spawn()
        .map_err(|error| during("start the daemon", error))?;
    drop(alone);
    Ok(Daemon {
        child,
        profile,
        lease,
    })
}

/// A running daemon process. Dropping it kills the process.
pub struct Daemon {
    child: Child,
    profile: PathBuf,
    /// The daemon ends when this closes.
    lease: Option<UnixStream>,
}

impl Daemon {
    fn enter(mut self, token: &str) -> io::Result<Self> {
        if let Some(mut input) = self.child.stdin.take() {
            input.write_all(token.as_bytes())?;
        }
        Ok(self)
    }

    /// Fail when the process has ended.
    pub fn check_running(&mut self) -> io::Result<()> {
        match self.child.try_wait()? {
            Some(status) => Err(io::Error::other(format!("Daemon exited: {status}"))),
            None => Ok(()),
        }
    }

    fn ready(self, poll: Duration) -> io::Result<Self> {
        let deadline = Instant::now() + DEADLINE;
        self.ready_unless(poll, || Instant::now() >= deadline)
    }

    fn ready_unless(mut self, poll: Duration, late: impl Fn() -> bool) -> io::Result<Self> {
        let start = Instant::now();
        while let Err(error) = self.call(Command::Snapshot) {
            let starting = matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            );
            self.check_running()?;
            if !starting {
                return Err(error);
            }
            if late() {
                let text = format!("Daemon not ready after {:?}: {error}", start.elapsed());
                return Err(io::Error::new(io::ErrorKind::TimedOut, text));
            }
            thread::sleep(POLL);
        }
        while self
            .call(Command::Snapshot)?
            .warning
            .is_some_and(|text| text.lines().any(|line| line == SIGNING_IN))
        {
            if late() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, SIGNING_IN));
            }
            thread::sleep(poll);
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
        pair(|command| self.call(command), ACCOUNT, name, local, remote)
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
        let changes = items.iter().filter(|item| !item.action.restorable());
        if changes.count() as u64 != plan.total {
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

fn pair(
    call: impl Fn(Command) -> io::Result<Snapshot>,
    account: u64,
    name: &str,
    local: &Path,
    remote: u64,
) -> io::Result<Snapshot> {
    let current = call(Command::Snapshot)?;
    let config = format!(
        "download_limit_kib = {}\n[folders.{account}.pairs.{name}]\nlocal = {local:?}\nremote = {remote}\nmode = 'download'\n",
        current.download_limit_kib,
    );
    let preview = call(Command::Preview {
        account,
        revision: current.revision,
        config,
    })?
    .folders
    .and_then(|folders| folders.preview)
    .ok_or_else(|| io::Error::other("Preview returned no proposal."))?;
    call(Command::Apply {
        token: preview.token,
    })
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
