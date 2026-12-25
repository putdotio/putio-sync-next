//! Find, start, join and end the service of one profile. The service owns every decision.

use crate::failure::{Failure, reason};
use std::fs::{self, DirBuilder};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};
use sync_client::{
    Command, LOG, OWNED, REFUSED, Reply, SOCKET, STOPPED, Snapshot, UNUSED, call, call_or_end,
    check_profile, wire,
};

pub const STOPPED_TEXT: &str = "Sync is stopped. Run \"putio-sync start\".";
const THEN: &str = "Then run \"putio-sync start\".";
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

impl Service {
    /// Use this profile, or the one of the user.
    pub fn new(profile: Option<PathBuf>) -> Result<Self, Failure> {
        let own = profile.is_none();
        let profile = profile.map_or_else(home, Ok)?;
        let service = Self { profile };
        match fs::symlink_metadata(&service.profile) {
            Err(error) if own && error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(service.unusable(&reason(&error))),
            Ok(_) => check_profile(&service.profile)?,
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

    fn create(&self) -> Result<(), Failure> {
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        let created = builder.create(&self.profile);
        created.map_err(|error| self.unusable(&reason(&error)))?;
        Ok(check_profile(&self.profile)?)
    }

    /// Whether the service does not answer because none runs, or because it ends now.
    fn absent(&self, error: &io::Error) -> bool {
        let ended = [io::ErrorKind::ConnectionReset, io::ErrorKind::UnexpectedEof];
        (unreached(error) || ended.contains(&error.kind())) && !self.blocked()
    }

    /// Whether a file that is not a socket has its name. Linux reports that as a refusal.
    fn blocked(&self) -> bool {
        let meta = fs::symlink_metadata(self.profile.join(SOCKET));
        meta.is_ok_and(|meta| !meta.file_type().is_socket())
    }

    /// `None` when no service answers.
    fn ask(&self, command: Command) -> Result<Option<Snapshot>, Failure> {
        match call(&self.profile, command) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(error) if self.absent(&error) => Ok(None),
            Err(error) => Err(self.explain(error)),
        }
    }

    /// Like [`Self::ask`], but a service whose error `ends` accepts gets a signal to end.
    fn tell(
        &self,
        command: Command,
        ends: fn(&io::Error) -> bool,
    ) -> Result<Option<Snapshot>, Failure> {
        match call_or_end(&self.profile, command, ends) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(error) if ends(&error) || self.absent(&error) => Ok(None),
            Err(error) => Err(self.explain(error)),
        }
    }

    /// A file that is not one of Sync has the place of one.
    fn taken(&self, name: &str) -> Failure {
        self.unusable(&format!(
            "Another file has the name \"{name}\" there. Move it away."
        ))
    }

    fn explain(&self, error: io::Error) -> Failure {
        if self.blocked() {
            return self.taken(SOCKET);
        }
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

    /// The reason of a daemon that ended. Some name the folder already.
    fn told(&self, output: &[u8]) -> Failure {
        let line = last_line(output);
        let real = fs::canonicalize(&self.profile).unwrap_or_default();
        if line.contains(&*real.to_string_lossy()) {
            Failure::Failed(line)
        } else {
            self.unusable(&line)
        }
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
            _ => Err(self.told(&output.stderr)),
        }
    }

    fn launch(&self) -> Result<Child, Failure> {
        let mut command = self.command("--background")?;
        command.stderr(Stdio::null());
        command.spawn().map_err(|error| failed(&reason(&error)))
    }

    /// Which file the log is and where it ends, so that [`Self::log_says`] knows the later lines.
    fn log_end(&self) -> (u64, u64) {
        let meta = fs::symlink_metadata(self.profile.join(LOG));
        meta.map_or((0, 0), |meta| (meta.ino(), meta.len()))
    }

    /// `Ok` when another try can help.
    fn ended(&self, status: ExitStatus, log: (u64, u64)) -> Result<(), Failure> {
        if status.code() == Some(OWNED) {
            return Ok(());
        }
        if let Some(why) = self.refused(log) {
            return Err(Failure::Failed(format!("{REFUSED}{why}")));
        }
        if status.code() != Some(0) {
            return Err(self.log_says(log));
        }
        match self.saved("--is-stopped")? {
            Saved::Stopped => Err(Failure::Failed(STOPPED_TEXT.into())),
            _ => Ok(()),
        }
    }

    /// The last line of the log after this end.
    fn log_line(&self, (file, end): (u64, u64)) -> Result<String, Failure> {
        let path = self.profile.join(LOG);
        let meta = fs::symlink_metadata(&path);
        if meta.as_ref().is_ok_and(|meta| !meta.is_file()) {
            return Err(self.taken(LOG));
        }
        let path = path.display();
        let user = fs::metadata(&self.profile).map(|meta| meta.uid());
        let own = match (&meta, user) {
            (Ok(meta), Ok(user)) => meta.uid() == user,
            _ => true,
        };
        let closed = || {
            let text = if own {
                format!("Sync has no access to \"{path}\". Run: chmod 600 \"{path}\"")
            } else {
                format!(
                    "Sync has no access to \"{path}\", because it belongs to another user. Run: sudo chown \"$(id -un)\" \"{path}\""
                )
            };
            Failure::Failed(format!("{text}. {THEN}"))
        };
        if meta.as_ref().is_ok_and(|meta| meta.mode() & 0o600 != 0o600) {
            return Err(closed());
        }
        let start = if meta.is_ok_and(|meta| meta.ino() == file) {
            end
        } else {
            0
        };
        match tail(&self.profile.join(LOG), start) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Err(closed()),
            text => Ok(last_line(&text.unwrap_or_default())),
        }
    }

    /// Why the service that started after `log` ended.
    fn log_says(&self, log: (u64, u64)) -> Failure {
        let path = self.profile.join(LOG);
        self.log_line(log).map_or_else(
            |failure| failure,
            |line| failed(&format!("{line}\nMore: \"{}\"", path.display())),
        )
    }

    /// Why the last service could not use its profile.
    fn refused(&self, log: (u64, u64)) -> Option<String> {
        match self.log_line(log) {
            Ok(line) => line.strip_prefix(REFUSED).map(str::to_owned),
            Err(failure) => Some(failure.text().into()),
        }
    }

    /// Join the service, or start it. Of several that start together, one stays.
    pub fn join(&self) -> Result<Snapshot, Failure> {
        self.create()?;
        let deadline = Instant::now() + DEADLINE;
        let mut child: Option<Child> = None;
        let mut log = self.log_end();
        while Instant::now() < deadline {
            if let Some(snapshot) = self.ask(Command::Snapshot)? {
                return Ok(snapshot);
            }
            let status = match &mut child {
                Some(child) => child.try_wait().map_err(|error| failed(&reason(&error)))?,
                None => {
                    log = self.log_end();
                    child = Some(self.launch()?);
                    None
                }
            };
            if let Some(status) = status {
                self.ended(status, log)?;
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

    /// Reach the service. While the user keeps Sync stopped, reach a process that changes only the
    /// saved state and ends with the link. `None` when Sync never ran here, and that stays so.
    pub fn link(&self) -> Result<Option<Link<'_>>, Failure> {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            let mut link = Link {
                service: self,
                step: None,
            };
            if self.ask(Command::Snapshot)?.is_some() {
                return Ok(Some(link));
            }
            match self.saved("--is-stopped")? {
                Saved::Busy => (),
                Saved::Stopped => {
                    link.step = Some(self.step()?);
                    if link.opens()? {
                        return Ok(Some(link));
                    }
                }
                Saved::Allowed => return Ok(Some(link)),
                Saved::Unused => return Ok(None),
            }
            thread::sleep(POLL);
        }
        Err(slow())
    }

    fn step(&self) -> Result<Child, Failure> {
        let mut command = self.command("--step")?;
        let command = command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let child = command.stderr(Stdio::piped()).spawn();
        child.map_err(|error| failed(&reason(&error)))
    }

    pub fn start(&self) -> Result<(), Failure> {
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            let older = |error: &io::Error| {
                error.kind() == io::ErrorKind::Unsupported && !wire::newer(error)
            };
            if self.tell(Command::Start, older)?.is_some() {
                return Ok(());
            }
            let saved = self
                .saved("--clear-stopped")
                .map_err(|failure| Failure::Failed(then_start(failure.text())))?;
            match saved {
                Saved::Busy => thread::sleep(POLL),
                _ => return self.join().map(drop),
            }
        }
        Err(slow())
    }

    /// Whether Sync ever ran here. It is off after this, also when it was off before.
    pub fn stop(&self) -> Result<bool, Failure> {
        let useless = |error: &io::Error| {
            [io::ErrorKind::Unsupported, io::ErrorKind::TimedOut].contains(&error.kind())
        };
        let mut deadline = None;
        loop {
            if self.tell(Command::End, useless)?.is_some() {
                return Ok(true);
            }
            let deadline = *deadline.get_or_insert_with(|| Instant::now() + DEADLINE);
            match self.saved("--set-stopped")? {
                Saved::Busy if Instant::now() < deadline => thread::sleep(POLL),
                Saved::Busy => return Err(slow()),
                Saved::Unused => return Ok(false),
                _ => return Ok(true),
            }
        }
    }

    pub fn off(&self) -> Off {
        let why = match self.saved("--is-stopped") {
            Ok(Saved::Stopped) => return Off::Stopped,
            Ok(Saved::Busy) => return Off::Changing,
            Ok(_) => self.refused((0, 0)),
            Err(failure) => Some(failure.text().into()),
        };
        let Some(why) = why else {
            return Off::Ended;
        };
        Off::Because(format!("Sync is not running. {}", then_start(&why)))
    }

    pub fn status(&self) -> Result<Snapshot, Failure> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(snapshot) = self.ask(Command::Snapshot)? {
                return Ok(snapshot);
            }
            let text = match self.off() {
                Off::Stopped => STOPPED_TEXT.into(),
                Off::Because(text) => text,
                Off::Ended => "Sync is not running. Run \"putio-sync start\".".into(),
                Off::Changing if Instant::now() < deadline => {
                    thread::sleep(POLL);
                    continue;
                }
                Off::Changing => "Sync starts or ends now. Try again in a moment.".into(),
            };
            return Err(Failure::NotRunning(text));
        }
    }
}

/// Why no service runs.
pub enum Off {
    /// The user stopped it.
    Stopped,
    /// It cannot start.
    Because(String),
    /// It ended without a reason. A login service starts it again.
    Ended,
    /// One starts or ends now.
    Changing,
}

pub struct Link<'a> {
    service: &'a Service,
    step: Option<Child>,
}

impl Link<'_> {
    /// Whether the previews of this link end with it.
    pub fn is_step(&self) -> bool {
        self.step.is_some()
    }

    pub fn send(&mut self, command: Command) -> Result<Snapshot, Failure> {
        if self.step.is_none() {
            return self.service.send(command);
        }
        let reply = self.exchange(command)?;
        reply.unwrap_or_else(|| Err(slow()))
    }

    /// Whether the process got the profile. Another one can own it for a moment.
    fn opens(&mut self) -> Result<bool, Failure> {
        let reply = self.exchange(Command::Snapshot)?;
        reply.transpose().map(|reply| reply.is_some())
    }

    /// `None` when another process owns the profile.
    fn exchange(&mut self, command: Command) -> Result<Option<Result<Snapshot, Failure>>, Failure> {
        let mut child = self.step.take().ok_or_else(slow)?;
        let (Some(input), Some(output)) = (&mut child.stdin, &mut child.stdout) else {
            return Err(slow());
        };
        let reply = wire::send(input, command).and_then(|()| wire::receive::<Reply>(output));
        if let Ok(reply) = reply {
            self.step = Some(child);
            return Ok(Some(reply.map_err(|text| io::Error::other(text).into())));
        }
        let output = child.wait_with_output();
        let output = output.map_err(|error| failed(&reason(&error)))?;
        match output.status.code() {
            Some(OWNED) => Ok(None),
            _ => Err(self.service.told(&output.stderr)),
        }
    }
}

impl Drop for Link<'_> {
    fn drop(&mut self) {
        if let Some(child) = &mut self.step {
            drop(child.stdin.take());
            let _ = child.wait();
        }
    }
}

/// End a reason with the command that the user needs after the repair.
fn then_start(why: &str) -> String {
    if why.contains("\"putio-sync start\"") {
        why.to_owned()
    } else {
        format!("{why} {THEN}")
    }
}

fn failed(why: &str) -> Failure {
    Failure::Failed(format!("Sync could not start. {why}"))
}

fn slow() -> Failure {
    Failure::Failed("Sync takes longer than usual to start or end. Try again in a moment.".into())
}

fn tail(path: &Path, start: u64) -> io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let start = start.max(file.metadata()?.len().saturating_sub(4096));
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn last_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().rfind(|line| !line.trim().is_empty());
    let line = line.unwrap_or("It gave no reason.");
    line.split(" (os error").next().unwrap_or(line).to_owned()
}
