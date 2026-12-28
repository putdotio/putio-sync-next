//! Find, start, join and end the service of one profile. The service owns every decision.

use crate::autostart::{Autostart, Permissions, Runs, State};
use crate::failure::{Failure, reason};
use crate::hold::Hold;
use std::cell::RefCell;
use std::fs::{self, DirBuilder};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, thread};
use sync_client::{
    Command, Ending, LOG, LaunchGuard, LaunchPin, OWNED, Peer, REFUSED, Reply, SOCKET, STOPPED,
    Snapshot, UNUSED, call, call_or_end, check_profile, wire,
};
use sync_client::{LOGIN_OFF as TURNED_OFF, LOGIN_PROMISED as PROMISE};

const THEN: &str = "Then run \"putio-sync start\".";
const POLL: Duration = Duration::from_millis(20);
const DEADLINE: Duration = Duration::from_secs(30);

/// This name differs from the folders of the earlier `putio-sync` and of its desktop app.
const NAME: &str = "io.put.sync";

pub struct Service {
    profile: PathBuf,
    /// The profile of the user, not one from `--profile`.
    own: bool,
}

/// Why no service answers.
#[derive(Debug)]
pub enum Off {
    Stopped(Option<&'static str>),
    Idle,
    /// It ended with this reason.
    Because(String),
    /// A service starts or ends at this moment.
    Changing,
}

impl Off {
    pub fn text(&self) -> String {
        match self {
            Self::Stopped(notice) => {
                let text = "Sync is stopped. Run \"putio-sync start\".";
                notice.map_or_else(|| text.into(), |line| format!("{text} {line}"))
            }
            Self::Idle => "Sync is not running. Run \"putio-sync start\".".into(),
            Self::Because(why) => format!("Sync is not running. {}", then_start(why)),
            Self::Changing => "Sync starts or ends now. Try again in a moment.".into(),
        }
    }
}

enum Saved {
    Stopped(Option<&'static str>),
    Allowed,
    /// No service ever ran with this profile.
    Unused,
    /// A service starts or ends at this moment.
    Busy,
}

pub enum Stop {
    Unused,
    Saved(Option<&'static str>),
}

pub fn move_notice(snapshot: &Snapshot) -> Option<&'static str> {
    snapshot
        .notice
        .as_deref()
        .filter(|text| text.lines().any(|line| line == sync_client::MOVE_PENDING))
        .map(|_| sync_client::MOVE_PENDING)
}

enum Delivery {
    Answered(Option<&'static str>),
    Absent {
        permissions: Option<Permissions>,
        pin: Option<StopPin>,
    },
    WaitForExit {
        pin: Option<StopPin>,
    },
}

/// The profile folder and owner lock tied to a peer exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StopPin {
    profile_dev: u64,
    profile_ino: u64,
    lock_dev: u64,
    lock_ino: u64,
}

impl StopPin {
    fn launch_pin(self) -> LaunchPin {
        LaunchPin {
            profile_dev: self.profile_dev,
            profile_ino: self.profile_ino,
            lock_dev: self.lock_dev,
            lock_ino: self.lock_ino,
        }
    }
}

/// The profile and owner lock opened and tied to the peer before its exchange.
struct StopMark {
    _directory: fs::File,
    _lock: fs::File,
    profile: (u64, u64),
    lock: (u64, u64),
    peer_start: Option<u64>,
    #[cfg(target_os = "macos")]
    token: [u32; 8],
}

impl StopMark {
    fn pin(&self) -> StopPin {
        StopPin {
            profile_dev: self.profile.0,
            profile_ino: self.profile.1,
            lock_dev: self.lock.0,
            lock_ino: self.lock.1,
        }
    }
}

/// The daemon child that waits for the old owner to end and a signal
/// acknowledgment before it marks Stop.
struct PendingMark {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::process::ChildStdout,
    stderr: Option<std::process::ChildStderr>,
}

/// The directory that owns a handover promise, so cleanup never reaches another profile.
struct Promise {
    directory: fs::File,
}

impl Promise {
    fn open(&self, name: &std::ffi::CStr) -> io::Result<fs::File> {
        use std::os::fd::FromRawFd;

        // Login markers carry no data. Never truncate a file found at their names.
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        // SAFETY: the directory and the NUL-terminated name live through openat.
        let fd = unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new descriptor owned by this file.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::other("Expected a private regular login file."));
        }
        Ok(file)
    }

    fn exists(&self) -> bool {
        const NAME: &[u8] = b"login.promised\0";
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the descriptor is open and the name is a NUL-terminated literal.
        let found = unsafe {
            libc::fstatat(
                self.directory.as_raw_fd(),
                NAME.as_ptr().cast(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0;
        // SAFETY: fstatat initialized stat when it returned 0.
        found && (unsafe { stat.assume_init() }.st_mode & libc::S_IFMT) == libc::S_IFREG
    }

    fn remove(&self) {
        let _ = self.unlink(c"login.promised");
    }

    fn unlink(&self, name: &std::ffi::CStr) -> io::Result<()> {
        // SAFETY: the directory and the NUL-terminated name live through unlinkat.
        if unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A folder of the user: the one that Linux names in `variable`, or `mac` or `linux` below HOME.
fn home(variable: &str, mac: &str, linux: &str) -> Result<PathBuf, Failure> {
    let absolute = |name| {
        let path = env::var_os(name).map(PathBuf::from);
        path.filter(|path| path.is_absolute())
    };
    if cfg!(target_os = "linux")
        && let Some(path) = absolute(variable)
    {
        return Ok(path);
    }
    let home = absolute("HOME").ok_or_else(|| {
        Failure::Failed("HOME is not set, so Sync has no place for its settings. Set HOME, or use \"--profile DIR\".".into())
    })?;
    Ok(home.join(if cfg!(target_os = "macos") {
        mac
    } else {
        linux
    }))
}

fn own_profile() -> Result<PathBuf, Failure> {
    let parent = home(
        "XDG_STATE_HOME",
        "Library/Application Support",
        ".local/state",
    )?;
    Ok(parent.join(NAME))
}

fn login_folder() -> Result<PathBuf, Failure> {
    let folder = home("XDG_CONFIG_HOME", "Library", ".config")?;
    Ok(folder.join(if cfg!(target_os = "macos") {
        "LaunchAgents"
    } else {
        "systemd/user"
    }))
}

/// No service took the connection.
pub(crate) fn unreached(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

impl Service {
    /// Use this profile, or the one of the user.
    pub fn new(profile: Option<PathBuf>) -> Result<Self, Failure> {
        let own = profile.is_none();
        let profile = profile.map_or_else(own_profile, Ok)?;
        let service = Self { profile, own };
        match fs::symlink_metadata(&service.profile) {
            Err(error) if own && error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(service.unusable(&reason(&error))),
            Ok(_) => check_profile(&service.profile)?,
        }
        // The next login can complete a killed handover. After that, only the user decides.
        if service.own
            && !service.turned_off()
            && let Ok(promise) = service.promise_directory()
            && promise.exists()
            && let Ok(Some(login)) = service.login()
            && login.state() == State::Installed
            && login.active() == Some(true)
        {
            promise.remove();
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

    /// Like [`Self::ask`], but a service whose error `ends` accepts gets a cooperative
    /// version 24 End or a verified signal to end.
    fn tell(
        &self,
        command: Command,
        ends: fn(&io::Error) -> bool,
        held: &mut Option<StopMark>,
    ) -> Result<Delivery, Failure> {
        let starting = matches!(command, Command::Start);
        let mut replacement = None;
        let marker = RefCell::new(None::<Failure>);
        if let Some(previous) = held.as_ref() {
            self.pin_matches(&previous.pin())?;
        }
        let told = call_or_end(
            &self.profile,
            command,
            |pid, result| {
                // A false acknowledgement is not a saved Stop. Only retire that
                // peer if it still answers for the profile, never its replacement.
                let refused = !starting
                    && result.as_ref().is_ok_and(|snapshot| !snapshot.stopped)
                    && matches!(self.saved("--is-stopped"), Ok(Saved::Busy))
                    && sync_client::process(&self.profile).is_ok_and(|current| current == pid);
                refused || result.as_ref().is_err_and(ends)
            },
            |peer| {
                if starting {
                    replacement = Some(Permissions::upgrade(peer.pid));
                }
                let prepared = self.prepare_stop(peer);
                if let Some(previous) = held.as_ref()
                    && !prepared
                        .as_ref()
                        .is_ok_and(|new| previous.pin() == new.pin())
                {
                    let failure = prepared
                        .err()
                        .unwrap_or_else(|| self.unusable("The profile changed before the retry."));
                    *marker.borrow_mut() = Some(failure);
                    return Err(io::Error::other("Cannot retry on another profile."));
                }
                // Keep both inodes allocated until the caller finishes saving or launching.
                Ok(prepared.map(|new| &*held.insert(new)))
            },
            |peer, prepared| {
                let prepared = match prepared {
                    Ok(prepared) => prepared,
                    Err(failure) => {
                        *marker.borrow_mut() = Some(failure);
                        return Err(io::Error::other("Sync could not prepare Stop."));
                    }
                };
                // Verify the owner and wait to mark Stop only after it ends.
                match self.start_mark_stop(prepared, peer.pid) {
                    Ok(pending) => Ok(pending),
                    Err(failure) => {
                        *marker.borrow_mut() = Some(failure);
                        Err(io::Error::other("Sync could not prepare Stop."))
                    }
                }
            },
            |_peer, pending, sent| {
                if !sent {
                    let mut pending = pending;
                    let _ = pending.child.kill();
                    let _ = pending.child.wait();
                    return Ok(());
                }
                if let Err(failure) = self.finish_mark_stop(pending) {
                    *marker.borrow_mut() = Some(failure);
                    return Err(io::Error::other("Sync could not save Stop."));
                }
                Ok(())
            },
        );
        if let Some(failure) = marker.into_inner() {
            return Err(failure);
        }
        let pin = held.as_ref().map(StopMark::pin);
        let told = match told {
            Ok(told) => told,
            Err(error) => {
                if !starting && ends(&error) {
                    return Ok(Delivery::WaitForExit { pin });
                }
                if ends(&error) || self.absent(&error) {
                    return Ok(Delivery::Absent {
                        permissions: replacement,
                        pin,
                    });
                }
                return Err(self.explain(error));
            }
        };
        match told.ending {
            Ending::Cooperative => {
                let Some(known) = pin.as_ref() else {
                    return Err(Failure::Failed(
                        "The profile moved or changed while Sync was ending the service. Nothing was signaled. Try again.".into(),
                    ));
                };
                let notice = self.verify_cooperative_stop(known)?;
                if starting {
                    Ok(Delivery::Absent {
                        permissions: replacement,
                        pin,
                    })
                } else {
                    Ok(Delivery::Answered(notice))
                }
            }
            Ending::Signaled => {
                if starting {
                    Ok(Delivery::Absent {
                        permissions: replacement,
                        pin,
                    })
                } else {
                    Ok(Delivery::WaitForExit { pin })
                }
            }
            Ending::None => match told.reply {
                Ok(snapshot) if !starting && !snapshot.stopped => Err(Failure::Failed(
                    "Sync did not confirm Stop. Try again.".into(),
                )),
                Ok(snapshot) => Ok(Delivery::Answered(move_notice(&snapshot))),
                Err(error) if ends(&error) => {
                    if starting {
                        Ok(Delivery::Absent {
                            permissions: replacement,
                            pin,
                        })
                    } else {
                        Ok(Delivery::WaitForExit { pin })
                    }
                }
                Err(error) if self.absent(&error) => Ok(Delivery::Absent {
                    permissions: replacement,
                    pin,
                }),
                Err(error) => Err(self.explain(error)),
            },
        }
    }

    /// A cooperative version 24 End is only accepted after the old service saved
    /// Stop and exited. Never let the caller's own save hide a failed old save.
    fn verify_cooperative_stop(&self, pin: &StopPin) -> Result<Option<&'static str>, Failure> {
        let deadline = Instant::now() + DEADLINE;
        let recover = if cfg!(target_os = "macos") {
            "Find Sync in Activity Monitor and quit it, then run \"putio-sync stop\" again."
        } else {
            "Run \"putio-sync stop\" again after the service ends."
        };
        loop {
            match self.saved_pinned("--is-stopped", Some(pin))? {
                Saved::Stopped(notice) => return Ok(notice),
                Saved::Busy if Instant::now() < deadline => thread::sleep(POLL),
                Saved::Busy => {
                    return Err(Failure::Failed(format!(
                        "The earlier service did not end after saving Stop. Transfers may continue. {recover}"
                    )));
                }
                _ => {
                    return Err(Failure::Failed(format!(
                        "The earlier service did not save Stop. Transfers may continue. {recover}"
                    )));
                }
            }
        }
    }

    /// Tie the profile and its owner lock to the peer before the exchange, so
    /// a move or replacement during the exchange cannot reach another owner.
    fn prepare_stop(&self, peer: Peer) -> Result<StopMark, Failure> {
        let unchanged = |why: &str| {
            self.unusable(&format!(
                "The profile changed while Sync was ending the service. Nothing was signaled. {why}"
            ))
        };
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.profile)
            .map_err(|error| unchanged(&reason(&error)))?;
        let profile = directory
            .metadata()
            .map_err(|error| unchanged(&reason(&error)))?;
        if !profile.is_dir() {
            return Err(unchanged("It is not a folder."));
        }
        let named =
            fs::symlink_metadata(&self.profile).map_err(|error| unchanged(&reason(&error)))?;
        if (named.dev(), named.ino()) != (profile.dev(), profile.ino()) {
            return Err(unchanged("The folder was replaced."));
        }
        let path = self.profile.join("owner.lock");
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|error| unchanged(&reason(&error)))?;
        let lock_meta = lock
            .metadata()
            .map_err(|error| unchanged(&reason(&error)))?;
        if !lock_meta.is_file() {
            return Err(unchanged("The owner lock is not a file."));
        }
        let named = fs::symlink_metadata(&path).map_err(|error| unchanged(&reason(&error)))?;
        if (named.dev(), named.ino()) != (lock_meta.dev(), lock_meta.ino()) {
            return Err(unchanged("The owner lock was replaced."));
        }
        let peer_start = self.process_start(peer.pid)?;
        Ok(StopMark {
            _directory: directory,
            _lock: lock,
            profile: (profile.dev(), profile.ino()),
            lock: (lock_meta.dev(), lock_meta.ino()),
            peer_start,
            #[cfg(target_os = "macos")]
            token: peer.token,
        })
    }

    #[cfg(target_os = "linux")]
    fn process_start(&self, peer: i32) -> Result<Option<u64>, Failure> {
        let unverified = || {
            self.unusable(
                "Sync could not verify the running service, so it was not signaled. Run \"putio-sync status\", then try again.",
            )
        };
        if peer <= 1 {
            return Err(unverified());
        }
        let stat = fs::read_to_string(format!("/proc/{peer}/stat")).map_err(|_| unverified())?;
        let (_, fields) = stat.rsplit_once(')').ok_or_else(unverified)?;
        let start = fields
            .split_whitespace()
            .nth(19)
            .and_then(|value| value.parse().ok())
            .ok_or_else(unverified)?;
        Ok(Some(start))
    }

    #[cfg(not(target_os = "linux"))]
    fn process_start(&self, _peer: i32) -> Result<Option<u64>, Failure> {
        Ok(None)
    }

    /// Build the daemon command that verifies or marks the prepared owner.
    fn mark_command(&self, flag: &str, prepared: &StopMark, peer: i32) -> Result<Process, Failure> {
        let profile = fs::canonicalize(&self.profile).map_err(|error| {
            self.unusable(&format!(
                "The profile moved or changed while Sync was ending the service. Nothing was signaled. {}",
                reason(&error)
            ))
        })?;
        let mut command = self.command_at(profile, flag)?;
        command.env("SYNC_MARK_PEER_PID", peer.to_string());
        command.env("SYNC_MARK_PROFILE_DEV", prepared.profile.0.to_string());
        command.env("SYNC_MARK_PROFILE_INO", prepared.profile.1.to_string());
        command.env("SYNC_MARK_LOCK_DEV", prepared.lock.0.to_string());
        command.env("SYNC_MARK_LOCK_INO", prepared.lock.1.to_string());
        if let Some(start) = prepared.peer_start {
            command.env("SYNC_MARK_PEER_START", start.to_string());
        }
        #[cfg(target_os = "macos")]
        {
            let token: Vec<String> = prepared.token.iter().map(u32::to_string).collect();
            command.env("SYNC_MARK_PEER_TOKEN", token.join(","));
        }
        Ok(command)
    }

    /// Ask the daemon helper to verify the live owner before it is signaled.
    fn verify_stop_owner(&self, prepared: StopMark, peer: i32) -> Result<(), Failure> {
        let mut command = self.mark_command("--verify-owner", &prepared, peer)?;
        let output = command.process_group(0).stderr(Stdio::piped()).output();
        let output = output.map_err(|error| self.unusable(&reason(&error)))?;
        if output.status.code() == Some(0) {
            return Ok(());
        }
        Err(self.told(&output.stderr))
    }

    /// Start the daemon helper that verifies the owner, waits for it to end,
    /// and only then marks Stop while it owns the profile lock.
    fn start_mark_stop(&self, prepared: &StopMark, peer: i32) -> Result<PendingMark, Failure> {
        let mut command = self.mark_command("--mark-stopped", prepared, peer)?;
        let mut child = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| self.unusable(&reason(&error)))?;
        let stdin = child.stdin.take();
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| Failure::Failed("Sync could not prepare Stop.".into()))?;
        let stderr = child.stderr.take();
        let deadline = Instant::now() + DEADLINE;
        match read_protocol_line(&mut stdout, deadline) {
            Ok(line) if line == "ready" => Ok(PendingMark {
                child,
                stdin,
                stdout,
                stderr,
            }),
            Ok(_) | Err(_) => {
                let status = wait_child_until(&mut child, deadline);
                let mut bytes = Vec::new();
                if let Some(mut handle) = stderr {
                    let _ = handle.read_to_end(&mut bytes);
                }
                if status.is_some_and(|status| status.code() != Some(0)) && !bytes.is_empty() {
                    Err(self.told(&bytes))
                } else {
                    Err(Failure::Failed(
                        "Sync could not prepare Stop. Try again.".into(),
                    ))
                }
            }
        }
    }

    /// Acknowledge a delivered signal, then wait for the helper to mark Stop
    /// after the old owner ended. A failed write leaves no marker.
    fn finish_mark_stop(&self, mut pending: PendingMark) -> Result<(), Failure> {
        let deadline = Instant::now() + DEADLINE;
        if let Some(mut input) = pending.stdin.take()
            && input
                .write_all(b"go\n")
                .and_then(|_| input.flush())
                .is_err()
        {
            let _ = pending.child.kill();
            let _ = pending.child.wait();
            let mut bytes = Vec::new();
            if let Some(mut handle) = pending.stderr.take() {
                let _ = handle.read_to_end(&mut bytes);
            }
            if !bytes.is_empty() {
                return Err(self.told(&bytes));
            }
            return Err(Failure::Failed(
                "Sync could not finish saving Stop. Try again.".into(),
            ));
        }
        let line = read_protocol_line(&mut pending.stdout, deadline);
        let status = wait_child_until(&mut pending.child, deadline);
        let mut bytes = Vec::new();
        if let Some(mut handle) = pending.stderr.take() {
            let _ = handle.read_to_end(&mut bytes);
        }
        match (line, status) {
            (Ok(line), Some(status)) if line == "done" && status.code() == Some(0) => Ok(()),
            _ if !bytes.is_empty() => Err(self.told(&bytes)),
            _ => Err(Failure::Failed(
                "Sync could not finish saving Stop. Try again.".into(),
            )),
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
        let profile = fs::canonicalize(&self.profile);
        let profile = profile.map_err(|error| self.unusable(&reason(&error)))?;
        self.command_at(profile, flag)
    }

    fn command_at(&self, profile: PathBuf, flag: &str) -> Result<Process, Failure> {
        let program = self.program()?;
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
        self.saved_pinned(flag, None)
    }

    /// Check that the profile path still names the folder and lock tied before
    /// ending the previous owner, so final changes never reach another profile.
    fn pin_matches(&self, pin: &StopPin) -> Result<(), Failure> {
        let changed = || {
            Failure::Failed(
                "The profile moved or changed while Sync was finishing. The other profile was left alone. Run \"putio-sync status\", then try again.".into(),
            )
        };
        let directory = fs::symlink_metadata(&self.profile).map_err(|_| changed())?;
        if !directory.is_dir()
            || (directory.dev(), directory.ino()) != (pin.profile_dev, pin.profile_ino)
        {
            return Err(changed());
        }
        let lock = fs::symlink_metadata(self.profile.join("owner.lock")).map_err(|_| changed())?;
        if !lock.is_file() || (lock.dev(), lock.ino()) != (pin.lock_dev, pin.lock_ino) {
            return Err(changed());
        }
        Ok(())
    }

    fn pin_env(command: &mut Process, pin: &StopPin) {
        command.env("SYNC_MARK_PROFILE_DEV", pin.profile_dev.to_string());
        command.env("SYNC_MARK_PROFILE_INO", pin.profile_ino.to_string());
        command.env("SYNC_MARK_LOCK_DEV", pin.lock_dev.to_string());
        command.env("SYNC_MARK_LOCK_INO", pin.lock_ino.to_string());
    }

    fn saved_pinned(&self, flag: &str, pin: Option<&StopPin>) -> Result<Saved, Failure> {
        if let Some(pin) = pin {
            self.pin_matches(pin)?;
        } else if !self.profile.is_dir() {
            return Ok(Saved::Unused);
        }
        let mut command = self.command(flag)?;
        if let Some(pin) = pin {
            Self::pin_env(&mut command, pin);
        }
        // A Ctrl-C for the client must not look like an answer.
        let output = command
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        let output = output.map_err(|error| failed(&reason(&error)))?;
        match output.status.code() {
            Some(0) if flag != "--set-stopped" => Ok(Saved::Allowed),
            Some(0 | STOPPED) => {
                let notice = match output.stdout.trim_ascii() {
                    b"" => None,
                    line if line == sync_client::MOVE_PENDING.as_bytes() => {
                        Some(sync_client::MOVE_PENDING)
                    }
                    _ => Some(sync_client::MOVE_UNKNOWN),
                };
                Ok(Saved::Stopped(notice))
            }
            Some(UNUSED) => Ok(Saved::Unused),
            Some(OWNED) => Ok(Saved::Busy),
            _ => Err(self.told(&output.stderr)),
        }
    }

    fn launch(&self, permissions: Permissions, pin: Option<&StopPin>) -> Result<Child, Failure> {
        let mut command = self.command("--background")?;
        if let Some(pin) = pin {
            Self::pin_env(&mut command, pin);
        }
        command.stderr(Stdio::null());
        // SAFETY: these calls are safe between fork and exec, and the set lives through them. The
        // daemon leaves the terminal before a Ctrl-C for the client can reach it, and never
        // inherits the signals that a [`Hold`](crate::hold::Hold) blocks.
        unsafe {
            command.pre_exec(move || {
                if let Some(mask) = permissions.mask {
                    libc::umask(mask);
                }
                libc::setsid();
                let mut none = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
                Ok(())
            })
        };
        command.spawn().map_err(|error| failed(&reason(&error)))
    }

    /// Which file the log is and where it ends, so that [`Self::log_says`] knows the later lines.
    fn log_end(&self) -> (u64, u64) {
        let meta = fs::symlink_metadata(self.profile.join(LOG));
        meta.map_or((0, 0), |meta| (meta.ino(), meta.len()))
    }

    /// `Ok` when another try can help.
    fn ended(
        &self,
        status: ExitStatus,
        log: (u64, u64),
        pin: Option<&StopPin>,
    ) -> Result<(), Failure> {
        if let Some(pin) = pin {
            self.pin_matches(pin)?;
        }
        if status.code() == Some(OWNED) {
            return Ok(());
        }
        if let Some(why) = self.refused(log) {
            return Err(Failure::Failed(format!("{REFUSED}{why}")));
        }
        if status.code() != Some(0) {
            return Err(self.log_says(log));
        }
        match self.saved_pinned("--is-stopped", pin)? {
            Saved::Stopped(notice) => Err(Failure::Failed(Off::Stopped(notice).text())),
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

    /// The start at login. A profile from `--profile` has none.
    pub fn autostart(&self) -> Result<Option<Autostart>, Failure> {
        if !self.own {
            return Ok(None);
        }
        self.create()?;
        let folder = login_folder().map_err(|_| {
            Failure::Failed(
                "Sync cannot start at login by itself, because HOME is not set. Run \"putio-sync start\" after each login.".into(),
            )
        })?;
        let user = self.profile.metadata();
        let user = user.map_err(|error| self.unusable(&reason(&error)))?.uid();
        Autostart::new(&folder, user, &self.program()?, &self.profile).map(Some)
    }

    /// The registered start at login.
    fn login(&self) -> Result<Option<Autostart>, Failure> {
        // Without its folder, Sync cannot find a registered service and goes on as if none exists.
        if login_folder().is_err() {
            return Ok(None);
        }
        Ok(self.autostart()?.filter(Autostart::exists))
    }

    /// How Sync would run with the start at login, or why it cannot. `None` when there is nothing
    /// to register. macOS waits for a proof on a real login.
    pub fn offer(&self) -> Option<Result<Runs, Failure>> {
        if !cfg!(target_os = "linux") || self.turned_off() {
            return None;
        }
        match self.autostart() {
            Ok(login) => {
                let login = login.filter(|login| !login.exists())?;
                Some(login.check())
            }
            Err(failure) => Some(Err(failure)),
        }
    }

    pub fn registration(&self) -> Result<Autostart, Failure> {
        self.autostart()?.ok_or_else(|| {
            Failure::Usage("Sync starts at login only without \"--profile\".".into())
        })
    }

    fn turned_off(&self) -> bool {
        self.profile.join(TURNED_OFF).try_exists().unwrap_or(true)
    }

    /// Serialize changes to the login service independently of the daemon and Stop.
    fn login_change(&self, promise: &Promise) -> Result<fs::File, Failure> {
        let lock = promise
            .open(c"login.lock")
            .map_err(|error| self.unusable(&reason(&error)))?;
        let deadline = Instant::now() + DEADLINE;
        loop {
            match lock.try_lock() {
                Ok(()) => {
                    self.verify_login_file(&self.profile, &promise.directory)?;
                    self.verify_login_file(&self.profile.join("login.lock"), &lock)?;
                    return Ok(lock);
                }
                Err(fs::TryLockError::Error(error)) => return Err(self.unusable(&reason(&error))),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(POLL)
                }
                Err(_) => return Err(slow()),
            }
        }
    }

    /// Turn the start at login on because the user asks for it. This never starts Sync.
    pub fn turn_on(&self) -> Result<Runs, Failure> {
        let login = self.registration()?;
        let promise = self.promise_directory()?;
        let running = self.ask(Command::Snapshot)?.is_some();
        let runs = login.check()?;
        let _hold = Hold::new();
        let change = self.login_change(&promise)?;
        promise
            .open(c"login.promised")
            .map_err(|error| self.unusable(&reason(&error)))?;
        match promise.unlink(c"login.off") {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                promise.remove();
                return Err(self.unusable(&reason(&error)));
            }
            _ => (),
        }
        let result = if running {
            drop(change);
            self.hand_over_promise(&login, &promise)
        } else {
            login
                .permissions(false)
                .and_then(|permissions| login.register_checked(permissions))
                .and_then(|()| self.verify_login_file(&self.profile, &promise.directory))
                .map(|()| runs)
        };
        promise.remove();
        match result {
            Ok(Runs::Refused(why)) => Err(Failure::Failed(why)),
            result => result,
        }
    }

    /// Turn the start at login off until the user turns it on again. A running Sync goes on.
    pub fn turn_off(&self) -> Result<(), Failure> {
        let login = self.registration()?;
        let _hold = Hold::new();
        let promise = self.promise_directory()?;
        let _change = self.login_change(&promise)?;
        let saved = promise.open(c"login.off");
        saved.map_err(|error| self.unusable(&reason(&error)))?;
        promise.remove();
        login.remove()
    }

    /// Whether to tell the user of a running Sync about `autostart on`. This never asks systemd.
    pub fn lacks_autostart(&self) -> bool {
        self.own
            && !self.turned_off()
            && matches!(self.autostart(), Ok(Some(login)) if login.is_off() && login.possible())
    }

    /// Complete a handover that a kill interrupted.
    pub fn complete(&self) -> Option<Result<Runs, Failure>> {
        self.has_promise().then(|| {
            let _hold = Hold::new();
            self.hand_over()
        })
    }

    /// Move a running service to the login service. Verify the old owner and
    /// end it without saving or clearing Stop; a concurrent Stop stays saved.
    fn transfer(
        &self,
        login: &Autostart,
        permissions: Permissions,
        runs: Runs,
        expected: StopPin,
    ) -> Result<Runs, Failure> {
        let running = login.running();
        self.pin_matches(&expected)?;
        if running {
            return Ok(runs);
        }
        let marker = RefCell::new(None::<Failure>);
        let told = call_or_end(
            &self.profile,
            Command::Snapshot,
            |_, reply| reply.is_ok(),
            |peer| {
                let prepared = self.prepare_stop(peer).map_err(|failure| {
                    *marker.borrow_mut() = Some(failure);
                    io::Error::other("Sync could not prepare handover.")
                })?;
                if prepared.pin() != expected {
                    return Err(io::Error::other(
                        "The profile moved or changed during handover.",
                    ));
                }
                Ok(prepared)
            },
            |peer, prepared| {
                if let Err(failure) = self.verify_stop_owner(prepared, peer.pid) {
                    *marker.borrow_mut() = Some(failure);
                    return Err(io::Error::other(
                        "Sync could not verify the running service.",
                    ));
                }
                Ok(())
            },
            |_, (), _| Ok(()),
        );
        let pin = Some(expected);
        self.pin_matches(&expected)?;
        if let Some(failure) = marker.into_inner() {
            return Err(failure);
        }
        match told {
            Ok(told) => match told.reply {
                Ok(_) => (),
                Err(error) if self.absent(&error) => return Ok(runs),
                Err(error) => return Err(self.explain(error)),
            },
            Err(error) if self.absent(&error) => return Ok(runs),
            Err(error) => return Err(self.explain(error)),
        }
        let deadline = Instant::now() + DEADLINE;
        while matches!(
            self.saved_pinned("--is-stopped", pin.as_ref())?,
            Saved::Busy
        ) {
            if Instant::now() > deadline {
                return Err(slow());
            }
            thread::sleep(POLL);
        }
        if let Some(pin) = pin {
            self.pin_matches(&pin)?;
        }
        self.join_using(Some(permissions), pin)?;
        // Without the service, `join` starts the daemon itself.
        let handed = Instant::now() + Duration::from_secs(3);
        while !login.running() {
            if Instant::now() > handed {
                return Ok(login.refused());
            }
            thread::sleep(POLL);
        }
        Ok(runs)
    }

    fn promise_directory(&self) -> Result<Promise, Failure> {
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(
            libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        );
        let directory = options
            .open(&self.profile)
            .map_err(|error| self.unusable(&reason(&error)))?;
        self.verify_login_file(&self.profile, &directory)?;
        Ok(Promise { directory })
    }

    fn verify_login_file(&self, path: &Path, file: &fs::File) -> Result<(), Failure> {
        let meta = file
            .metadata()
            .map_err(|error| self.unusable(&reason(&error)))?;
        let named = fs::symlink_metadata(path).map_err(|error| self.unusable(&reason(&error)))?;
        if (named.dev(), named.ino()) != (meta.dev(), meta.ino()) {
            return Err(self.unusable("The profile changed."));
        }
        Ok(())
    }

    pub fn has_promise(&self) -> bool {
        self.own && !self.turned_off() && self.profile.join(PROMISE).is_file()
    }

    /// Install the start at login if the system can. Otherwise a service that does not start is
    /// removed again, and Sync runs without it.
    pub fn hand_over(&self) -> Result<Runs, Failure> {
        // Nothing changes then, and a later `start` can still keep the promise.
        let login = self.registration()?;
        let promise = match self.promise_directory() {
            Ok(promise) => promise,
            Err(failure) => return Ok(Runs::Refused(failure.text().into())),
        };
        self.hand_over_promise(&login, &promise)
    }

    fn hand_over_promise(&self, login: &Autostart, promise: &Promise) -> Result<Runs, Failure> {
        let runs = login.check()?;
        self.ask(Command::Snapshot)?;
        let change = match self.login_change(promise) {
            Ok(lock) => lock,
            Err(failure) => return Ok(Runs::Refused(failure.text().into())),
        };
        if !self.own || self.turned_off() || !promise.exists() {
            if !self.turned_off() && login.state() == State::Installed {
                return Ok(runs);
            }
            return Ok(Runs::Refused(crate::autostart::OFF.into()));
        }
        let folder = promise
            .directory
            .metadata()
            .map_err(|e| self.unusable(&reason(&e)))?;
        let owner = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.profile.join("owner.lock"))
            .map_err(|e| self.unusable(&reason(&e)))?;
        let lock = owner.metadata().map_err(|e| self.unusable(&reason(&e)))?;
        let expected = StopPin {
            profile_dev: folder.dev(),
            profile_ino: folder.ino(),
            lock_dev: lock.dev(),
            lock_ino: lock.ino(),
        };
        self.pin_matches(&expected)?;
        let permissions = login.permissions(true)?;
        let registered = login.register_checked(permissions);
        promise.remove();
        drop(change);
        self.pin_matches(&expected)?;
        registered.inspect_err(|_| {
            let _ = self.join_alone(permissions, Some(expected));
        })?;
        self.transfer(login, permissions, runs, expected)
            .or_else(|mut failure| {
                let pin = Some(expected);
                if let Some(pin) = pin.as_ref() {
                    self.pin_matches(pin)?;
                }
                if let Ok(Some(login)) = self.login() {
                    if let Some(pin) = pin.as_ref() {
                        self.pin_matches(pin)?;
                    }
                    let stopped = match pin.as_ref() {
                        Some(pin) => {
                            matches!(self.saved_pinned("--is-stopped", Some(pin))?, Saved::Stopped(_))
                        }
                        None => matches!(self.off(), Off::Stopped(_)),
                    };
                    // The user stopped Sync in the meantime. That does not end the start at login.
                    if stopped {
                        return Ok(login.runs());
                    }
                    if let Some(pin) = pin.as_ref() {
                        self.pin_matches(pin)?;
                    }
                    failure = login.remove().err().unwrap_or_else(|| Failure::Failed("Sync cannot start at login by itself, because systemd did not start its service. Run \"putio-sync start\" after each login, or try again with \"putio-sync autostart on\".".into()));
                }
                if let Some(pin) = pin.as_ref() {
                    self.pin_matches(pin)?;
                }
                // The caller asks whether Sync runs.
                let _ = self.join_alone(permissions, pin);
                if let Some(pin) = pin.as_ref() {
                    self.pin_matches(pin)?;
                }
                Err(failure)
            })
    }

    /// Whether the system ends Sync when the user logs out. The last logout can be the end of an
    /// SSH connection. `None` when the system does not answer soon.
    pub fn ends_at_logout(&self) -> Option<bool> {
        // The service can run on without its file.
        match self.autostart() {
            Ok(Some(login)) if !login.lingers()? => login.active(),
            _ => Some(false),
        }
    }

    /// Start the daemon through the login service, if the user has one.
    fn launch_login(
        &self,
        login: &Autostart,
        handover: Option<Permissions>,
        pin: Option<StopPin>,
    ) -> Result<Snapshot, Failure> {
        let log = self.log_end();
        let mut launched = false;
        let mut guard: Option<LaunchGuard> = None;
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            if let Some(pin) = pin.as_ref()
                && let Err(failure) = self.pin_matches(pin)
            {
                if let Some(guard) = guard.take() {
                    guard.wait_for_daemon(Duration::from_secs(2));
                }
                return Err(failure);
            }
            match self.saved_pinned("--is-stopped", pin.as_ref()) {
                Ok(Saved::Stopped(notice)) => {
                    if let Some(guard) = guard.take() {
                        guard.keep();
                    }
                    return Err(Failure::Failed(Off::Stopped(notice).text()));
                }
                Ok(_) => (),
                Err(failure) => {
                    if let Some(guard) = guard.take() {
                        guard.wait_for_daemon(Duration::from_secs(2));
                    }
                    return Err(failure);
                }
            }
            if !launched {
                match login.launch(handover, pin.map(StopPin::launch_pin)) {
                    Ok(held) => guard = held,
                    Err(permissions) => return self.join_alone(permissions, pin),
                }
            }
            launched = true;
            let next = Instant::now() + Duration::from_secs(2);
            while Instant::now() < next {
                if let Some(pin) = pin.as_ref()
                    && let Err(failure) = self.pin_matches(pin)
                {
                    if let Some(guard) = guard.take() {
                        guard.wait_for_daemon(Duration::from_secs(2));
                    }
                    return Err(failure);
                }
                match self.ask(Command::Snapshot) {
                    Ok(Some(snapshot)) => {
                        if let Some(pin) = pin.as_ref()
                            && let Err(failure) = self.pin_matches(pin)
                        {
                            if let Some(guard) = guard.take() {
                                guard.wait_for_daemon(Duration::from_secs(2));
                            }
                            return Err(failure);
                        }
                        return Ok(snapshot);
                    }
                    Err(failure) => {
                        if let Some(guard) = guard.take() {
                            guard.keep();
                        }
                        return Err(failure);
                    }
                    Ok(None) => (),
                }
                if let Some(why) = self.refused(log) {
                    if let Some(guard) = guard.take() {
                        if pin
                            .as_ref()
                            .is_some_and(|pin| self.pin_matches(pin).is_err())
                        {
                            guard.wait_for_daemon(Duration::from_secs(2));
                        } else {
                            guard.keep();
                        }
                    }
                    return Err(Failure::Failed(format!("{REFUSED}{why}")));
                }
                thread::sleep(POLL);
            }
        }
        if let Some(guard) = guard.take() {
            guard.keep();
        }
        Err(slow())
    }

    /// Join the service, or start it. Of several that start together, one stays.
    pub fn join(&self) -> Result<Snapshot, Failure> {
        self.join_using(None, None)
    }

    fn join_using(
        &self,
        handover: Option<Permissions>,
        pin: Option<StopPin>,
    ) -> Result<Snapshot, Failure> {
        if let Some(pin) = pin.as_ref() {
            self.pin_matches(pin)?;
        }
        self.create()?;
        if let Some(pin) = pin.as_ref() {
            self.pin_matches(pin)?;
        }
        if let Some(snapshot) = self.ask(Command::Snapshot)? {
            if let Some(pin) = pin.as_ref() {
                self.pin_matches(pin)?;
            }
            return Ok(snapshot);
        }
        if let Some(login) = self.login()? {
            return self.launch_login(&login, handover, pin);
        }
        self.join_alone(handover.unwrap_or_default(), pin)
    }

    /// Join the service, or start it without the login service.
    fn join_alone(
        &self,
        permissions: Permissions,
        pin: Option<StopPin>,
    ) -> Result<Snapshot, Failure> {
        let deadline = Instant::now() + DEADLINE;
        let mut child: Option<Child> = None;
        let mut log = self.log_end();
        while Instant::now() < deadline {
            if let Some(pin) = pin.as_ref() {
                self.pin_matches(pin)?;
            }
            if let Some(snapshot) = self.ask(Command::Snapshot)? {
                if let Some(pin) = pin.as_ref() {
                    self.pin_matches(pin)?;
                }
                return Ok(snapshot);
            }
            let status = match &mut child {
                Some(child) => child.try_wait().map_err(|error| failed(&reason(&error)))?,
                None => {
                    log = self.log_end();
                    child = Some(self.launch(permissions, pin.as_ref())?);
                    None
                }
            };
            if let Some(status) = status {
                self.ended(status, log, pin.as_ref())?;
                child = None;
            }
            thread::sleep(POLL);
        }
        Err(slow())
    }

    /// Send one command, and start the service if none runs. A command that may have arrived is
    /// never sent again.
    pub fn send(&self, command: Command) -> Result<Snapshot, Failure> {
        self.send_with_progress(command, |_| {})
    }

    pub fn send_with_progress(
        &self,
        command: Command,
        mut show: impl FnMut(usize),
    ) -> Result<Snapshot, Failure> {
        let mut send = |command| sync_client::call_with_progress(&self.profile, command, &mut show);
        match send(command.clone()) {
            Err(error) if unreached(&error) => {
                self.join()?;
                Ok(send(command)?)
            }
            Err(error) => Err(self.explain(error)),
            Ok(snapshot) => Ok(snapshot),
        }
    }

    /// Sign out. This never starts the service, because it would continue the downloads. The saved
    /// sign-in belongs to the path of the profile, so it can exist without a saved state.
    pub fn logout(&self) -> Result<(), Failure> {
        self.create()?;
        let deadline = Instant::now() + DEADLINE;
        while Instant::now() < deadline {
            if self.ask(Command::Logout)?.is_some() {
                return Ok(());
            }
            let mut link = Link {
                service: self,
                step: Some(self.step()?),
            };
            if let Some(reply) = link.exchange(Command::Logout)? {
                return reply.map(drop);
            }
            thread::sleep(POLL);
        }
        Err(slow())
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
                Saved::Stopped(_) => {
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
        let mut held = None;
        let mut replacement = None;
        let mut pin = None;
        while Instant::now() < deadline {
            let older = |error: &io::Error| {
                error.kind() == io::ErrorKind::Unsupported && !wire::newer(error)
            };
            if replacement.is_none() {
                match self.tell(Command::Start, older, &mut held)? {
                    Delivery::Answered(_) => {
                        if let Some(login) = self.login()? {
                            login.repair(None);
                        }
                        return Ok(());
                    }
                    Delivery::Absent {
                        permissions,
                        pin: found,
                    } => {
                        replacement = permissions;
                        if found.is_some() {
                            pin = found;
                        }
                    }
                    Delivery::WaitForExit { .. } => return Err(slow()),
                }
            }
            let saved = self
                .saved_pinned("--clear-stopped", pin.as_ref())
                .map_err(|failure| Failure::Failed(then_start(failure.text())))?;
            match saved {
                Saved::Busy => thread::sleep(POLL),
                _ => {
                    if let Some(pin) = pin.as_ref() {
                        self.pin_matches(pin)?;
                    }
                    return self.join_using(replacement, pin).map(drop);
                }
            }
        }
        Err(slow())
    }

    /// Whether Sync ever ran here. It is off after this, also when it was off before.
    pub fn stop(&self) -> Result<Stop, Failure> {
        let useless = |error: &io::Error| {
            [io::ErrorKind::Unsupported, io::ErrorKind::TimedOut].contains(&error.kind())
        };
        let mut waiting = false;
        let mut held = None;
        let mut deadline = None;
        let mut pin = None;
        loop {
            if !waiting {
                match self.tell(Command::End, useless, &mut held)? {
                    Delivery::Answered(notice) => return Ok(Stop::Saved(notice)),
                    Delivery::WaitForExit { pin: found } => {
                        waiting = true;
                        if found.is_some() {
                            pin = found;
                        }
                    }
                    Delivery::Absent { pin: found, .. } => {
                        if found.is_some() {
                            pin = found;
                        }
                    }
                }
            }
            let deadline = *deadline.get_or_insert_with(|| Instant::now() + DEADLINE);
            match self.saved_pinned("--set-stopped", pin.as_ref())? {
                Saved::Busy if Instant::now() < deadline => thread::sleep(POLL),
                Saved::Busy => return Err(slow()),
                Saved::Unused => return Ok(Stop::Unused),
                Saved::Stopped(notice) => return Ok(Stop::Saved(notice)),
                Saved::Allowed => return Err(Failure::Failed("Cannot confirm Stop.".into())),
            }
        }
    }

    pub fn off(&self) -> Off {
        match self.saved("--is-stopped") {
            Ok(Saved::Stopped(notice)) => Off::Stopped(notice),
            Ok(Saved::Busy) => Off::Changing,
            Ok(_) => self.refused((0, 0)).map_or(Off::Idle, Off::Because),
            Err(failure) => Off::Because(failure.text().into()),
        }
    }

    pub fn status(&self) -> Result<Result<Snapshot, Off>, Failure> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(snapshot) = self.ask(Command::Snapshot)? {
                return Ok(Ok(snapshot));
            }
            match self.off() {
                Off::Changing if Instant::now() < deadline => thread::sleep(POLL),
                off => return Ok(Err(off)),
            }
        }
    }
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

fn read_protocol_line(
    stream: &mut std::process::ChildStdout,
    deadline: Instant,
) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "The helper did not report.",
            ));
        }
        let mut fds = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: poll gets one valid descriptor for the duration of the call.
        let ready = unsafe { libc::poll(&mut fds, 1, ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        // Read one byte at a time so a second line stays in the pipe for `done`.
        let mut byte = [0_u8; 1];
        let count = stream.read(&mut byte)?;
        if count == 0 {
            return if line.is_empty() {
                Ok(String::new())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "The helper stopped before it reported.",
                ))
            };
        }
        if byte[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&line).trim().to_owned());
        }
        line.push(byte[0]);
    }
}

fn wait_child_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => (),
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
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
