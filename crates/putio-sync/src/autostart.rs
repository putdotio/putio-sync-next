//! Start Sync when the user logs in: a launchd agent on macOS, a systemd user unit on Linux.
//!
//! The service stays registered while Sync is stopped. The saved stop decides alone, so the daemon
//! ends at once when a stopped user logs in.

use crate::failure::{Failure, reason};
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::{Once, OnceLock};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
use sync_client::{LaunchGuard, LaunchPin, guard_launch};

/// The lab sets another name, so that its test never changes the service of a user.
pub static LABEL: OnceLock<&str> = OnceLock::new();

fn label() -> &'static str {
    LABEL.get().copied().unwrap_or("io.put.sync")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Missing,
    Installed,
    /// The user turned it off with `systemctl --user disable`.
    Disabled,
    /// The system does not accept the path of the program.
    Refused,
    /// It names another program or profile. The next `start` repairs it.
    Outdated,
    /// The user forbade it with `systemctl --user mask`, so nothing here replaces the file.
    Masked,
}

pub const ON: &str = "The start at login is on.";
pub const OFF: &str = "The start at login is off.";

/// When the system runs a registered service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Runs {
    /// From the login or the start of the computer.
    Always,
    /// systemd ends it at the last logout, for example when an SSH connection closes.
    WhileLoggedIn,
    /// The system does not run it. The text says what helps.
    Refused(String),
}

impl Runs {
    /// What will happen, before the user agrees to it.
    pub fn plan(&self) -> &str {
        match self {
            Self::Always => {
                "Sync will start when this computer starts. After a restart, downloads may wait until you log in with your password."
            }
            Self::WhileLoggedIn => {
                "Sync will start when you log in and end when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger"
            }
            Self::Refused(why) => why,
        }
    }

    /// What the user can change, in one line.
    pub fn hint(&self) -> Option<&str> {
        match self {
            Self::Always => None,
            Self::WhileLoggedIn => Some(
                "Sync ends when you log out, even during a download. To keep it on after a logout, run: loginctl enable-linger",
            ),
            Self::Refused(why) => Some(why),
        }
    }
}

/// The registration of one daemon program and one profile. Only the profile of the user has one.
pub struct Autostart {
    file: PathBuf,
    #[cfg(target_os = "linux")]
    program: String,
    profile: PathBuf,
    text: String,
    user: u32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Permissions {
    pub mask: Option<libc::mode_t>,
    #[cfg(target_os = "linux")]
    running: Option<u32>,
    #[cfg(target_os = "linux")]
    upgrade: bool,
}

impl Permissions {
    pub fn upgrade(pid: i32) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                mask: Some(manager::terminal() | manager::daemon(pid)),
                running: None,
                upgrade: true,
            }
        }
        #[cfg(target_os = "macos")]
        {
            let _ = pid;
            Self::default()
        }
    }

    pub fn private(self) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                mask: Some(self.mask.unwrap_or_else(manager::terminal) | 0o077),
                ..self
            }
        }
        #[cfg(target_os = "macos")]
        self
    }
}

fn write(path: &Path, text: &str) -> io::Result<fs::File> {
    let folder = path.parent().ok_or(io::ErrorKind::NotFound)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(folder)?;
    let staged = path.with_extension("new");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o644)
        .open(&staged)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(staged, path)?;
    Ok(file)
}

/// Keep the actual file open so a later registration cannot reuse its inode.
pub(crate) struct Registration {
    file: fs::File,
    new: bool,
    #[cfg(target_os = "linux")]
    enabled: bool,
    #[cfg(target_os = "linux")]
    restore: Option<Permissions>,
}

impl Registration {
    fn current(&self, path: &Path) -> io::Result<bool> {
        let saved = self.file.metadata()?;
        let named = match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        Ok((saved.dev(), saved.ino()) == (named.dev(), named.ino()))
    }
}

/// A tool of the system, out of reach of a Ctrl-C in the terminal of the client.
fn tool(program: &str, args: &[&str]) -> Process {
    let mut command = Process::new(program);
    command.args(args).stdin(Stdio::null()).process_group(0);
    command
}

/// Whether a question to the system succeeds, and its text. `None` when the answer takes too long.
#[cfg(target_os = "linux")]
fn ask(program: &str, args: &[&str]) -> Option<(bool, String)> {
    let mut command = tool(program, args);
    let command = command.stdout(Stdio::piped()).stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return Some((false, String::new()));
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Some((output.status.success(), text))
}

fn quiet(program: &str, args: &[&str]) -> bool {
    let mut command = tool(program, args);
    let status = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
    status.is_ok_and(|status| status.success())
}

impl Autostart {
    pub(crate) fn new(
        config: &Path,
        user: u32,
        program: &Path,
        profile: &Path,
    ) -> Result<Self, Failure> {
        let text = |path: &Path| {
            let text = path
                .to_str()
                .filter(|text| !text.contains(char::is_control));
            text.map(str::to_owned).ok_or_else(|| {
                let path = path.to_string_lossy();
                Failure::Failed(format!(
                    "Sync cannot start at login from \"{path}\", because of the characters in this name."
                ))
            })
        };
        let program = text(program)?;
        Ok(Self {
            file: config.join(format!("{}{}", label(), manager::ENDING)),
            user,
            text: manager::text(&program, &text(profile)?),
            #[cfg(target_os = "linux")]
            program,
            profile: profile.to_owned(),
        })
    }

    pub fn state(&self) -> State {
        match fs::read(&self.file) {
            Ok(text) if text.is_empty() && cfg!(target_os = "linux") => State::Masked,
            Ok(text) if manager::same(&text, &self.text) => {
                if !manager::enabled(self) {
                    State::Disabled
                } else if manager::refuses(self) {
                    State::Refused
                } else {
                    State::Installed
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => State::Missing,
            _ => State::Outdated,
        }
    }

    pub(crate) fn exists(&self) -> bool {
        self.state() != State::Missing
    }

    /// Whether `autostart on` would change this. It asks files only, so it never waits.
    pub(crate) fn is_off(&self) -> bool {
        match fs::metadata(&self.file) {
            Ok(meta) => meta.is_file() && meta.len() > 0 && !manager::enabled(self),
            Err(_) => true,
        }
    }

    /// Whether the system of this user looks as if it can start Sync at login, without waiting.
    pub(crate) fn possible(&self) -> bool {
        manager::possible(self)
    }

    /// Whether Sync starts at login, for the user.
    pub fn text(&self) -> String {
        match self.state() {
            State::Masked => format!("The start at login is off. {}", manager::masked()),
            _ if self.is_off() => manager::OFF.into(),
            State::Outdated => "The start at login is on, but its settings are outdated. To repair it, run: putio-sync start".into(),
            State::Refused => format!("The start at login does not work, because {}", manager::odd(self)),
            _ => ON.into(),
        }
    }

    /// The error says what to do on a system without login services. Sync works without one.
    pub(crate) fn check(&self) -> Result<Runs, Failure> {
        if self.state() == State::Masked {
            return Err(Failure::Failed(manager::masked()));
        }
        manager::check(self).map(|()| self.runs())
    }

    /// When the system runs this service.
    pub fn runs(&self) -> Runs {
        if self.lingers() == Some(true) {
            Runs::Always
        } else {
            Runs::WhileLoggedIn
        }
    }

    /// Whether the service outlives a logout. `None` when the system does not answer soon.
    pub(crate) fn lingers(&self) -> Option<bool> {
        manager::lingers(self)
    }

    /// Like [`Self::running`], but `None` when the system does not answer soon.
    pub(crate) fn active(&self) -> Option<bool> {
        manager::active(self)
    }

    /// Register the service from the next login on. This never starts or ends a daemon.
    pub(crate) fn register_checked(
        &self,
        permissions: Permissions,
    ) -> Result<Registration, Failure> {
        let save = |value| self.save(value, false).map_err(|e| self.write_error(e));
        let new = !self.file.try_exists().map_err(|e| self.write_error(e))?;
        #[cfg(target_os = "linux")]
        let registration = {
            let enabled = manager::enabled(self);
            let stopped = !new && permissions.running.is_none();
            let protected = if stopped {
                manager::include_saved(self, permissions).map_err(|e| self.write_error(e))?
            } else {
                permissions
            };
            let failed = Failure::Failed(
                "Sync could not reload its service. Try again with \"putio-sync autostart on\"."
                    .into(),
            );
            let mut registration = Registration {
                file: save(protected)?,
                new,
                enabled,
                restore: None,
            };
            let current = |registration: &Registration| {
                registration
                    .current(&self.file)
                    .map_err(|e| self.write_error(e))
            };
            let loaded = manager::reload();
            if !current(&registration)? {
                return Err(failed);
            }
            if !loaded {
                if new {
                    fs::remove_file(&self.file).map_err(|e| self.write_error(e))?;
                }
                return Err(failed);
            }
            // Only an explicit registration while stopped can relax an existing unit.
            if protected.mask != permissions.mask {
                registration.file = save(permissions)?;
                registration.restore = Some(protected);
                if !manager::reload() {
                    self.restore_permissions(&registration)?;
                    return Err(failed);
                }
                if !current(&registration)? {
                    return Err(failed);
                }
            }
            registration
        };
        #[cfg(target_os = "macos")]
        let registration = Registration {
            file: save(permissions)?,
            new,
        };
        manager::register(self).map_err(|failure| self.rollback(&registration, failure))?;
        Ok(registration)
    }

    #[cfg(target_os = "linux")]
    fn restore_permissions(&self, registration: &Registration) -> Result<(), Failure> {
        if let Some(protected) = registration.restore
            && registration
                .current(&self.file)
                .map_err(|e| self.write_error(e))?
        {
            self.save(protected, false)
                .map_err(|e| self.write_error(e))?;
            if !manager::reload() {
                return Err(Failure::Failed(
                    "The previous permissions are saved, but systemd may still use the new permissions. Run \"systemctl --user daemon-reload\" before starting Sync.".into(),
                ));
            }
        }
        Ok(())
    }

    /// Undo only this installation. Never unload a launchd job: it may own a running daemon.
    pub(crate) fn rollback(&self, registration: &Registration, failure: Failure) -> Failure {
        let undo = || -> io::Result<bool> {
            #[cfg(target_os = "linux")]
            let unlinked = !registration.enabled
                && registration.current(&self.file)?
                && manager::undo_enable(self, registration)?;
            if registration.new && registration.current(&self.file)? {
                fs::remove_file(&self.file)?;
                return Ok(manager::reload());
            }
            #[cfg(target_os = "linux")]
            if unlinked && registration.restore.is_none() {
                return Ok(manager::reload());
            }
            Ok(true)
        };
        let mut message = failure;
        match undo() {
            Ok(false) => {
                message = Failure::Failed(format!(
                    "{} Sync could not reload the login settings. Run \"systemctl --user daemon-reload\".",
                    message.text()
                ))
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                message = Failure::Failed(format!(
                    "{} {}",
                    message.text(),
                    self.remove_error(error).text()
                ));
            }
            _ => (),
        }
        #[cfg(target_os = "linux")]
        if let Err(error) = self.restore_permissions(registration) {
            return Failure::Failed(format!("{} {}", message.text(), error.text()));
        }
        message
    }

    /// Whether the system runs the daemon of this service now.
    pub(crate) fn running(&self) -> bool {
        manager::running(self)
    }

    /// Why Sync does not start at login although it is registered.
    pub(crate) fn refused(&self) -> Runs {
        Runs::Refused(manager::refused(self))
    }

    pub(crate) fn permissions(&self, repair: bool) -> Result<Permissions, Failure> {
        #[cfg(target_os = "linux")]
        {
            manager::permissions(self, repair).map_err(|error| self.write_error(error))
        }
        #[cfg(target_os = "macos")]
        {
            let _ = repair;
            Ok(Permissions::default())
        }
    }

    fn for_launch(&self, handover: Option<Permissions>) -> Result<Permissions, Failure> {
        let Some(permissions) = handover else {
            return self.permissions(true);
        };
        #[cfg(target_os = "linux")]
        if permissions.upgrade {
            return manager::include_saved(self, permissions)
                .map_err(|error| self.write_error(error));
        }
        Ok(permissions)
    }

    fn save(&self, permissions: Permissions, repair: bool) -> io::Result<fs::File> {
        #[cfg(target_os = "linux")]
        {
            manager::save(self, permissions, repair)
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (permissions, repair);
            write(&self.file, &self.text)
        }
    }

    fn write_error(&self, error: io::Error) -> Failure {
        let path = self.file.display();
        Failure::Failed(format!(
            "Sync cannot start at login. It cannot write \"{path}\". {}",
            reason(&error)
        ))
    }

    /// Name the current program and profile. A missing service stays missing. A failure is only a
    /// warning, because Sync itself works without the start at login.
    pub(crate) fn repair(&self, permissions: Option<Permissions>) -> bool {
        let state = self.state();
        #[cfg(target_os = "linux")]
        let upgrade = permissions.is_some_and(|p| p.upgrade)
            && matches!(state, State::Installed | State::Disabled | State::Refused);
        #[cfg(target_os = "macos")]
        let upgrade = false;
        if state != State::Outdated && !upgrade {
            return true;
        }
        let launching = permissions.is_some();
        let permissions = match permissions.map_or_else(|| self.permissions(true), Ok) {
            Ok(permissions) => permissions,
            Err(failure) => {
                eprintln!("Warning: {}", failure.text());
                return false;
            }
        };
        let written = self.save(permissions, true);
        if let Err(error) = &written {
            static ONCE: Once = Once::new();
            let path = self.file.display();
            ONCE.call_once(|| {
                eprintln!(
                    "Warning: an earlier version of Sync can start at the next login, because Sync cannot change \"{path}\". {} Repair this, then run \"putio-sync start\".",
                    reason(error)
                );
            });
        }
        written.is_ok() && (launching || manager::reload())
    }

    fn remove_error(&self, error: io::Error) -> Failure {
        let path = self.file.display();
        Failure::Failed(format!(
            "Sync still starts at login. Delete \"{path}\". {}",
            reason(&error)
        ))
    }

    /// End the start at login. A running daemon goes on.
    pub fn remove(&self) -> Result<(), Failure> {
        manager::unregister(self);
        if self.state() == State::Masked {
            return Ok(());
        }
        match fs::remove_file(&self.file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(self.remove_error(error)),
            _ => {
                manager::reload();
                Ok(())
            }
        }
    }

    /// On failure the caller launches the daemon with the same permissions.
    /// A pinned launch keeps the profile tied until the caller sees the service.
    pub(crate) fn launch(
        &self,
        handover: Option<Permissions>,
        pin: Option<LaunchPin>,
    ) -> Result<Option<LaunchGuard>, Permissions> {
        let permissions = self.for_launch(handover).map_err(|failure| {
            eprintln!("Warning: {}", failure.text());
            handover.unwrap_or_default().private()
        })?;
        let guard = match pin {
            Some(pin) => match guard_launch(&self.profile, pin) {
                Ok(guard) => Some(guard),
                Err(error) => {
                    eprintln!(
                        "Warning: Sync cannot verify the profile while starting at login. {}",
                        reason(&error)
                    );
                    return Err(permissions);
                }
            },
            None => None,
        };
        #[cfg(target_os = "linux")]
        let registered = handover.is_some() && !permissions.upgrade;
        #[cfg(target_os = "macos")]
        let registered = false;
        // Even a current unit on disk can have an older copy in systemd.
        if !registered && (!self.repair(Some(permissions)) || !manager::reload()) {
            return Err(permissions);
        }
        if manager::start(self) {
            Ok(guard)
        } else {
            Err(permissions)
        }
    }
}

#[cfg(target_os = "macos")]
mod manager {
    use super::{Autostart, Failure, LABEL, label, quiet, tool};
    use std::time::Duration;

    pub const ENDING: &str = ".plist";
    const LAUNCHCTL: &str = "/bin/launchctl";

    fn domain(service: &Autostart) -> String {
        format!("gui/{}", service.user)
    }

    fn target(service: &Autostart) -> String {
        format!("{}/{}", domain(service), label())
    }

    /// What launchd knows about the loaded agent.
    fn loaded(service: &Autostart) -> Option<String> {
        let output = tool(LAUNCHCTL, &["print", &target(service)])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        output.status.success().then_some(text)
    }

    pub fn running(service: &Autostart) -> bool {
        loaded(service).is_some_and(|text| text.contains("state = running"))
    }

    /// Unload the agent, which also ends its daemon.
    pub fn halt(service: &Autostart) {
        quiet(LAUNCHCTL, &["bootout", &target(service)]);
    }

    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    pub fn text(program: &str, profile: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
		<string>{}</string>
		<string>--background</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
</dict>
</plist>
"#,
            label(),
            escape(program),
            escape(profile)
        )
    }

    pub fn same(file: &[u8], wanted: &str) -> bool {
        file == wanted.as_bytes()
    }

    pub const OFF: &str = NOT_YET;
    const NOT_YET: &str = "The start at login is not available on macOS yet.";

    /// The lab still follows a real login.
    pub fn check(_: &Autostart) -> Result<(), Failure> {
        match LABEL.get() {
            Some(_) => Ok(()),
            None => Err(Failure::Failed(NOT_YET.into())),
        }
    }

    pub fn possible(_: &Autostart) -> bool {
        false
    }

    pub fn masked() -> String {
        NOT_YET.into()
    }

    pub fn odd(_: &Autostart) -> String {
        NOT_YET.into()
    }

    pub fn enabled(_: &Autostart) -> bool {
        true
    }

    pub fn refuses(_: &Autostart) -> bool {
        false
    }

    /// launchctl does not give the cause.
    pub fn refused(_: &Autostart) -> String {
        "Sync runs now, but macOS did not start its service, so it may not start at login. Allow it in System Settings > General > Login Items, then run \"putio-sync stop\" and \"putio-sync start\".".into()
    }

    /// launchd reads the folder at the next login.
    pub fn register(_: &Autostart) -> Result<(), Failure> {
        Ok(())
    }

    /// The end of a terminal is no logout here.
    pub fn lingers(_: &Autostart) -> Option<bool> {
        Some(true)
    }

    pub fn active(service: &Autostart) -> Option<bool> {
        Some(running(service))
    }

    /// An unload ends the daemon, so an agent with a running one stays loaded until the logout.
    pub fn unregister(service: &Autostart) {
        if !running(service) {
            halt(service);
        }
    }

    pub fn reload() -> bool {
        true
    }

    pub fn start(service: &Autostart) -> bool {
        let target = target(service);
        if let Some(known) = loaded(service) {
            // launchd keeps what it read at login, also after the file changed.
            let wanted = service.text.split("<string>").skip(2).take(2);
            let wanted = wanted.filter_map(|text| text.split_once("</string>"));
            let mut wanted = wanted.map(|(text, _)| {
                text.replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&")
            });
            if wanted.all(|text| known.lines().any(|line| line.trim() == text)) {
                return quiet(LAUNCHCTL, &["kickstart", &target]);
            }
            halt(service);
        }
        let file = service.file.to_string_lossy();
        // launchd refuses a service while it still ends the earlier one.
        (0..20).any(|_| {
            let done = quiet(LAUNCHCTL, &["bootstrap", &domain(service), &file])
                || quiet(LAUNCHCTL, &["print", &target]);
            if !done {
                std::thread::sleep(Duration::from_millis(100));
            }
            done
        })
    }
}

#[cfg(target_os = "linux")]
mod manager {
    use super::{Autostart, Failure, Permissions, ask, label, quiet, tool};
    use crate::service::unreached;
    use std::fs;
    use std::path::{Path, PathBuf};

    pub const ENDING: &str = ".service";
    const SYSTEMCTL: &str = "systemctl";

    fn unit() -> String {
        format!("{}{ENDING}", label())
    }

    fn escape(text: &str) -> String {
        let text = text.replace('\\', r"\\").replace('"', "\\\"");
        text.replace('%', "%%")
    }

    /// systemd starts a service with a umask of its own, so the unit names the one of the user.
    const UMASK: &str = "UMask=";

    fn umask(status: &str) -> u32 {
        fs::read_to_string(status)
            .ok()
            .and_then(|text| {
                let mask = text.lines().find_map(|line| line.strip_prefix("Umask:"))?;
                u32::from_str_radix(mask.trim(), 8).ok()
            })
            .unwrap_or(0o077)
    }

    pub fn terminal() -> u32 {
        umask("/proc/self/status")
    }

    pub fn daemon(pid: i32) -> u32 {
        umask(&format!("/proc/{pid}/status"))
    }

    pub fn permissions(service: &Autostart, repair: bool) -> std::io::Result<Permissions> {
        let running = match sync_client::process(&service.profile) {
            Ok(pid) => Some(daemon(pid)),
            Err(error) if unreached(&error) => None,
            Err(_) => Some(0o077),
        };
        let permissions = Permissions {
            mask: Some(terminal() | running.unwrap_or_default()),
            running,
            upgrade: false,
        };
        if repair || running.is_some() {
            include_saved(service, permissions)
        } else {
            Ok(permissions)
        }
    }

    pub fn include_saved(
        service: &Autostart,
        mut permissions: Permissions,
    ) -> std::io::Result<Permissions> {
        let old = match fs::read_to_string(&service.file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(permissions),
            Err(error) => return Err(error),
        };
        let mask = permissions.mask.get_or_insert(0o077);
        for value in old.lines().filter_map(|line| line.strip_prefix(UMASK)) {
            *mask |= u32::from_str_radix(value, 8).unwrap_or(0o077) & 0o777;
        }
        Ok(permissions)
    }

    pub fn save(
        service: &Autostart,
        permissions: Permissions,
        repair: bool,
    ) -> std::io::Result<fs::File> {
        let mask = permissions.mask.unwrap_or(0o077);
        let text = unit_text(&service.program, &service.profile.to_string_lossy(), mask);
        let file = super::write(&service.file, &text)?;
        if permissions.running.is_some_and(|current| current != mask)
            && (repair || service.running())
        {
            eprintln!(
                "Sync is still running with the old file permissions. To use the new permissions, run \"putio-sync stop\" and then \"putio-sync start\"."
            );
        }
        Ok(file)
    }

    /// Another terminal can have another umask, which is no reason to repair the unit.
    pub fn same(file: &[u8], wanted: &str) -> bool {
        fn setting(line: &str) -> &str {
            if let Some(mask) = line.strip_prefix(UMASK).and_then(|s| s.strip_suffix('\n'))
                && mask.len() == 4
                && mask.bytes().all(|b| matches!(b, b'0'..=b'7'))
            {
                return UMASK;
            }
            line
        }
        std::str::from_utf8(file).is_ok_and(|file| {
            file.split_inclusive('\n')
                .map(setting)
                .eq(wanted.split_inclusive('\n').map(setting))
        })
    }

    /// systemd replaces variables in the arguments, but not in the path of the program. It ends with
    /// 203 when it cannot run the program, and would try a deleted one again without end.
    pub fn text(program: &str, profile: &str) -> String {
        unit_text(program, profile, 0)
    }

    fn unit_text(program: &str, profile: &str, mask: u32) -> String {
        let umask = format!("{UMASK}{mask:04o}\n");
        format!(
            "[Unit]\nDescription=put.io Sync\nStartLimitIntervalSec=0\n\n[Service]\nType=exec\nExecStart=\"{}\" \"{}\" --background\n{umask}Restart=on-failure\nRestartSec=5\nRestartPreventExitStatus=203\n\n[Install]\nWantedBy=default.target\n",
            escape(program),
            escape(profile).replace('$', "$$")
        )
    }

    pub fn check(service: &Autostart) -> Result<(), Failure> {
        let shown = tool(SYSTEMCTL, &["--user", "show-environment"]).output();
        let why = match shown {
            Ok(shown) if shown.status.success() => {
                match unreachable(service, &String::from_utf8_lossy(&shown.stdout)) {
                    None => return Ok(()),
                    Some(why) => why,
                }
            }
            _ => {
                "this system has no systemd for your user. Run \"putio-sync start\" after each login."
            }
        };
        Err(Failure::Failed(format!(
            "Sync cannot start at login by itself, because {why}"
        )))
    }

    pub const OFF: &str = "The start at login is off. To turn it on, run: putio-sync autostart on";

    pub fn possible(service: &Autostart) -> bool {
        let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
            return false;
        };
        let bus = format!("{BUS}unix:path={}", run.join("bus").display());
        !is_odd(service)
            && run.join("systemd/private").exists()
            && unreachable(service, &bus).is_none()
    }

    pub fn masked() -> String {
        let unit = unit();
        format!("You masked its service. To allow it again, run: systemctl --user unmask {unit}")
    }

    fn is_odd(service: &Autostart) -> bool {
        service.program.contains(['"', '\'', '\\'])
    }

    pub fn odd(service: &Autostart) -> String {
        let path = &service.program;
        format!(
            "systemd does not accept a quote or a backslash in \"{path}\". Move Sync to a folder without them, then run \"putio-sync stop\" and \"putio-sync start\"."
        )
    }

    const BUS: &str = "DBUS_SESSION_BUS_ADDRESS=";
    const UNKNOWN_SESSION: &str = "the D-Bus session of the running Sync is unknown. Run \"putio-sync start\" after each login, or restart Sync in a normal session and run \"putio-sync autostart on\".";

    /// Why a Sync that systemd starts cannot read the sign-in of the running one, and what helps.
    /// Without an answer Sync stays where it is, because there it has its sign-in.
    fn unreachable(service: &Autostart, systemd: &str) -> Option<&'static str> {
        let id = match sync_client::process(&service.profile) {
            Err(error) if unreached(&error) => return None,
            id => id,
        };
        let read = |id, what| fs::read(format!("/proc/{id}/{what}"));
        let Ok((args, own)) = id.and_then(|id| Ok((read(id, "cmdline")?, read(id, "environ")?)))
        else {
            return Some(UNKNOWN_SESSION);
        };
        handover_refusal(&args, &own, systemd)
    }

    fn handover_refusal(args: &[u8], own: &[u8], systemd: &str) -> Option<&'static str> {
        if args
            .split(|byte| *byte == 0)
            .any(|arg| arg == b"--token-stdin")
        {
            return Some(
                "its sign-in came from standard input and is not saved. Sync can save one only with a keyring, such as GNOME Keyring. If you have one, run \"putio-sync stop\", \"putio-sync start\" and \"putio-sync login\". Then run \"putio-sync autostart on\".",
            );
        }
        if own.is_empty() {
            return Some(UNKNOWN_SESSION);
        }
        let own = String::from_utf8_lossy(own);
        let own = own.split('\0').find_map(bus)?;
        let same = systemd.lines().find_map(bus) == Some(own);
        (!same).then_some(
            "it runs in its own D-Bus session, which systemd cannot reach. Run \"putio-sync start\" after each login, or restart Sync in a normal session and run \"putio-sync autostart on\".",
        )
    }

    #[test]
    fn an_empty_environment_leaves_the_session_unknown() {
        let systemd = "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/bus";
        let refusal = |args: &[u8], env: &[u8]| handover_refusal(args, env, systemd);
        assert_eq!(refusal(b"sync\0", b"HOME=/home/x\0"), None);
        assert_eq!(refusal(b"sync\0", b"DBUS_SESSION_BUS_ADDRESS=\0"), None);
        let token = refusal(b"sync\0--token-stdin\0", b"");
        assert!(token.is_some_and(|why| why.contains("standard input")));
        assert_eq!(refusal(b"sync\0", b""), Some(UNKNOWN_SESSION));
    }

    /// The address in one line of an environment. Its `guid` only names the running bus.
    fn bus(line: &str) -> Option<&str> {
        let address = line.strip_prefix(BUS)?;
        address.split(",guid=").next().filter(|bus| !bus.is_empty())
    }

    fn wants(service: &Autostart) -> PathBuf {
        service
            .file
            .with_file_name("default.target.wants")
            .join(unit())
    }

    pub fn enabled(service: &Autostart) -> bool {
        wants(service).symlink_metadata().is_ok()
    }

    pub fn undo_enable(
        service: &Autostart,
        registration: &super::Registration,
    ) -> std::io::Result<bool> {
        unregister(service);
        let link = wants(service);
        if !registration.current(&service.file)? {
            return Ok(false);
        }
        let target = match fs::read_link(&link) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        if target != service.file && target != Path::new("..").join(unit()) {
            return Ok(false);
        }
        fs::remove_file(link)?;
        Ok(true)
    }

    pub fn refuses(service: &Autostart) -> bool {
        is_odd(service) && {
            let mut command = tool(
                SYSTEMCTL,
                &["--user", "show", "--property=LoadState", &unit()],
            );
            let state = command.output().map(|output| output.stdout);
            state.is_ok_and(|state| state.trim_ascii() == b"LoadState=bad-setting")
        }
    }

    pub fn refused(service: &Autostart) -> String {
        if refuses(service) {
            let why = odd(service);
            format!("Sync runs now, but it will not start at login, because {why}")
        } else {
            format!(
                "Sync runs now, but systemd did not start its service, so it may not start at login. To see why, run: systemctl --user status {}",
                unit()
            )
        }
    }

    pub fn register(_: &Autostart) -> Result<(), Failure> {
        if !quiet(SYSTEMCTL, &["--user", "enable", &unit()]) {
            return Err(Failure::Failed("Sync cannot start at login by itself, because systemd did not accept its service. Run \"putio-sync start\" after each login, or try again with \"putio-sync autostart on\".".into()));
        }
        Ok(())
    }

    pub fn lingers(service: &Autostart) -> Option<bool> {
        let user = service.user.to_string();
        let (_, text) = ask("loginctl", &["show-user", &user, "--property=Linger"])?;
        Some(text == "Linger=yes")
    }

    pub fn active(service: &Autostart) -> Option<bool> {
        let (active, text) = ask(SYSTEMCTL, &["--user", "is-active", &unit()])?;
        // Without its variables, as after `sudo -u`, systemctl cannot reach a systemd that runs.
        let hidden =
            text.is_empty() && Path::new(&format!("/run/user/{}/systemd", service.user)).exists();
        (active || !hidden).then_some(active)
    }

    pub fn running(_: &Autostart) -> bool {
        quiet(SYSTEMCTL, &["--user", "is-active", &unit()])
    }

    pub fn unregister(_: &Autostart) {
        quiet(SYSTEMCTL, &["--user", "disable", &unit()]);
    }

    pub fn reload() -> bool {
        ask(SYSTEMCTL, &["--user", "daemon-reload"]).is_some_and(|(ok, _)| ok)
    }

    pub fn start(_: &Autostart) -> bool {
        quiet(SYSTEMCTL, &["--user", "start", &unit()])
    }
}

#[cfg(test)]
fn sample(folder: &Path) -> Autostart {
    let program = Path::new("/opt/a & <b> $HOME %h/sync-daemon");
    let profile = Path::new("/home/x/\"quoted\" \\ name");
    Autostart::new(folder, 0, program, profile).expect("a service")
}

#[test]
fn a_repair_follows_the_program_and_never_adds_a_service() -> io::Result<()> {
    let folder = std::env::temp_dir().join(format!("putio-sync-{}", std::process::id()));
    let service = sample(&folder);
    assert!(service.repair(None));
    assert_eq!(service.state(), State::Missing);
    write(&service.file, "an earlier program")?;
    assert_eq!(service.state(), State::Outdated);
    #[cfg(target_os = "macos")]
    {
        assert!(service.repair(None));
        assert_eq!(service.state(), State::Installed);
        assert!(quiet(
            "/usr/bin/plutil",
            &["-lint", &service.file.to_string_lossy()]
        ));
        let read = |index: u8| {
            let entry = format!("ProgramArguments.{index}");
            let file = service.file.as_os_str();
            let mut command = Process::new("/usr/bin/plutil");
            command
                .args(["-extract", &entry, "raw", "-o", "-"])
                .arg(file);
            command
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        assert_eq!(read(0)?.trim_end(), "/opt/a & <b> $HOME %h/sync-daemon");
        assert_eq!(read(1)?.trim_end(), r#"/home/x/"quoted" \ name"#);
    }
    fs::remove_dir_all(folder)
}

#[cfg(target_os = "macos")]
#[test]
fn macos_says_that_it_has_no_start_at_login_yet() {
    let service = sample(Path::new("/unused"));
    let failure = service.check().expect_err("no start at login");
    let text = "The start at login is not available on macOS yet.";
    assert_eq!((failure.code(), failure.text()), (1, text));
    assert_eq!(service.text(), text);
    assert!(!service.possible());
}

#[cfg(target_os = "linux")]
#[test]
fn a_unit_names_unusual_paths_literally() {
    let text = sample(Path::new("/unused")).text;
    let line = text.lines().find(|line| line.starts_with("ExecStart="));
    let wanted = r#"ExecStart="/opt/a & <b> $HOME %%h/sync-daemon" "/home/x/\"quoted\" \\ name" --background"#;
    assert_eq!(line, Some(wanted));
}

#[test]
fn a_name_with_control_characters_is_refused() {
    let folder = Path::new("/unused");
    let service = Autostart::new(folder, 0, Path::new("/a\nExecStart=/b"), folder);
    assert!(service.is_err());
}
