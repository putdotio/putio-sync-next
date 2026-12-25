//! Find, start, join and end the service of one profile. The service owns every decision.

use crate::failure::{Failure, reason};
use std::fs::{self, DirBuilder};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};
use sync_client::{Command, LOG, OWNED, STOPPED, Snapshot, UNUSED, call, check_profile};

const STOPPED_TEXT: &str = "Sync is stopped. Run \"putio-sync start\".";
const POLL: Duration = Duration::from_millis(20);
const DEADLINE: Duration = Duration::from_secs(30);

/// This name differs from the folders of the earlier `putio-sync` and of its desktop app.
const NAME: &str = "io.put.sync";

pub struct Service {
    profile: PathBuf,
}

enum Saved {
    Stopped,
    Allowed,
    /// No service ever ran with this profile.
    Unused,
    /// A service starts or ends at this moment.
    Busy,
}

fn home() -> Result<PathBuf, Failure> {
    let absolute = |name| {
        let path = env::var_os(name).map(PathBuf::from);
        path.filter(|path| path.is_absolute())
    };
    if cfg!(target_os = "linux")
        && let Some(state) = absolute("XDG_STATE_HOME")
    {
        return Ok(state.join(NAME));
    }
    let home = absolute("HOME").ok_or_else(|| {
        Failure::Failed("HOME is not set, so Sync has no place for its settings. Set HOME, or use \"--profile DIR\".".into())
    })?;
    let parent = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else {
        ".local/state"
    };
    Ok(home.join(parent).join(NAME))
}

/// No service took the connection.
fn unreached(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// The service does not answer, because none runs or because it ends now.
fn absent(error: &io::Error) -> bool {
    let ended = [io::ErrorKind::ConnectionReset, io::ErrorKind::UnexpectedEof];
    unreached(error) || ended.contains(&error.kind())
}

impl Service {
    /// Use this profile, or the one of the user.
    pub fn new(profile: Option<PathBuf>) -> Result<Self, Failure> {
        let own = profile.is_none();
        let profile = profile.map_or_else(home, Ok)?;
        let service = Self { profile };
        match fs::symlink_metadata(&service.profile) {
            Err(error) if own && error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(service.unusable(&reason(&error))),
            Ok(_) => service.check()?,
        }
        Ok(service)
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    fn unusable(&self, why: &str) -> Failure {
        let path = self.profile.display();
        Failure::Failed(format!("Sync cannot use the folder \"{path}\". {why}"))
    }

    fn check(&self) -> Result<(), Failure> {
        check_profile(&self.profile).map_err(|_| {
            let path = self.profile.display();
            self.unusable(&format!(
                "It must be a folder that is yours and that nobody else can open. Try: chmod 700 \"{path}\""
            ))
        })
    }

    fn create(&self) -> Result<(), Failure> {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        let created = builder.create(&self.profile);
        created.map_err(|error| self.unusable(&reason(&error)))?;
        self.check()
    }

    /// `None` when no service answers.
    fn ask(&self, command: Command) -> Result<Option<Snapshot>, Failure> {
        match call(&self.profile, command) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(error) if absent(&error) => Ok(None),
            Err(error) => Err(self.explain(error)),
        }
    }

    fn explain(&self, error: io::Error) -> Failure {
        if error.kind() == io::ErrorKind::InvalidInput {
            return self
                .unusable("Its path is too long. Use a shorter one with \"--profile DIR\".");
        }
        error.into()
    }

    /// The daemon next to this program. A link of a package manager outlives an update, so it goes
    /// before the file behind it.
    fn program(&self) -> Result<PathBuf, Failure> {
        let own = env::current_exe().map_err(|error| {
            let why = reason(&error);
            Failure::Failed(format!("Cannot find the putio-sync program. {why}"))
        })?;
        let linked = own.with_file_name("sync-daemon");
        if linked.is_file() {
            return Ok(linked);
        }
        let real = fs::canonicalize(&own).unwrap_or(own);
        let program = real.with_file_name("sync-daemon");
        if program.is_file() {
            return Ok(program);
        }
        Err(Failure::Failed(format!(
            "A part of Sync is missing: \"{}\". Install Sync again.",
            program.display()
        )))
    }

    fn command(&self, flag: &str) -> Result<Process, Failure> {
        let program = self.program()?;
        let profile = fs::canonicalize(&self.profile);
        let profile = profile.map_err(|error| self.unusable(&reason(&error)))?;
        let mut command = Process::new(program);
        command
            .arg(profile)
            .arg(flag)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        Ok(command)
    }

    /// Read or change the saved stop without a service.
    fn saved(&self, flag: &str) -> Result<Saved, Failure> {
        if !self.profile.is_dir() {
            return Ok(Saved::Unused);
        }
        let output = self.command(flag)?.stderr(Stdio::piped()).output();
        let output = output.map_err(|error| failed(&reason(&error)))?;
        match output.status.code() {
            Some(0) => Ok(Saved::Allowed),
            Some(STOPPED) => Ok(Saved::Stopped),
            Some(UNUSED) => Ok(Saved::Unused),
            Some(OWNED) => Ok(Saved::Busy),
            _ => Err(failed(&last_line(&output.stderr))),
        }
    }

    fn launch(&self) -> Result<Child, Failure> {
        use std::os::unix::process::CommandExt;
        let mut command = self.command("--background")?;
        command.stderr(Stdio::null()).process_group(0);
        command.spawn().map_err(|error| failed(&reason(&error)))
    }

    fn ended(&self, status: ExitStatus) -> Result<(), Failure> {
        match status.code() {
            Some(OWNED) => Ok(()),
            Some(0) => Err(Failure::Failed(STOPPED_TEXT.into())),
            _ => {
                let path = self.profile.join(LOG);
                let line = last_line(&tail(&path).unwrap_or_default());
                Err(failed(&format!("{line}\nMore: \"{}\"", path.display())))
            }
        }
    }

    /// Join the service, or start it. Of several that start together, one stays.
    pub fn join(&self) -> Result<Snapshot, Failure> {
        self.create()?;
        let deadline = Instant::now() + DEADLINE;
        let mut child: Option<Child> = None;
        while Instant::now() < deadline {
            if let Some(snapshot) = self.ask(Command::Snapshot)? {
                return Ok(snapshot);
            }
            let status = match &mut child {
                Some(child) => child.try_wait().map_err(|error| failed(&reason(&error)))?,
                None => {
                    child = Some(self.launch()?);
                    None
                }
            };
            if let Some(status) = status {
                self.ended(status)?;
                child = None;
            }
            thread::sleep(POLL);
        }
        Err(slow())
    }

    /// Send one command, and start the service if none runs. A command that may have arrived is
    /// never sent again.
    pub fn send(&self, command: Command) -> Result<Snapshot, Failure> {
        match call(&self.profile, command.clone()) {
            Err(error) if unreached(&error) => {
                self.join()?;
                Ok(call(&self.profile, command)?)
            }
            Err(error) => Err(self.explain(error)),
            Ok(snapshot) => Ok(snapshot),
        }
    }

    pub fn start(&self) -> Result<(), Failure> {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            if self.ask(Command::Start)?.is_some() {
                return Ok(());
            }
            match self.saved("--clear-stopped")? {
                Saved::Busy => thread::sleep(POLL),
                _ => return self.join().map(drop),
            }
        }
        Err(slow())
    }

    /// Whether Sync ever ran here. It is off after this, also when it was off before.
    pub fn stop(&self) -> Result<bool, Failure> {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            if self.ask(Command::End)?.is_some() {
                return Ok(true);
            }
            match self.saved("--set-stopped")? {
                Saved::Busy => thread::sleep(POLL),
                Saved::Unused => return Ok(false),
                _ => return Ok(true),
            }
        }
        Err(slow())
    }

    pub fn status(&self) -> Result<Snapshot, Failure> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(snapshot) = self.ask(Command::Snapshot)? {
                return Ok(snapshot);
            }
            let text = match self.saved("--is-stopped") {
                Ok(Saved::Stopped) => STOPPED_TEXT,
                Ok(Saved::Busy) if Instant::now() < deadline => {
                    thread::sleep(POLL);
                    continue;
                }
                Ok(Saved::Busy) => "Sync starts or ends now. Try again in a moment.",
                _ => "Sync is not running. Run \"putio-sync start\".",
            };
            return Err(Failure::NotRunning(text.into()));
        }
    }
}

fn failed(why: &str) -> Failure {
    Failure::Failed(format!("Sync could not start. {why}"))
}

fn slow() -> Failure {
    Failure::Failed("Sync takes longer than usual to start or end. Try again in a moment.".into())
}

fn tail(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(4096);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn last_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().rfind(|line| !line.trim().is_empty());
    line.unwrap_or("It gave no reason.").to_owned()
}
